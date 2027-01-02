// Written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/gtiff/, gcore/gdaldefaultoverviews.cpp
// No code is translated from these sources.

//! Lazy rasters: open a raster for its metadata only, then read pixel windows, at full resolution
//! or from an overview.
//!
//! GeoTIFFs (Cloud Optimized or not, local or remote) are read in place: opening reads the image
//! headers, and a window read decodes only the tiles or strips that intersect the window. Remote
//! files are read through HTTP range requests (see [`crate::http`]), fetching the tiles of a window
//! in as few requests as possible. Raw-layout rasters (SRTM tiles, EHdr, ENVI, SAGA, ERS, Idrisi and
//! Surfer 6 grids), non-interlaced PNG, baseline and progressive JPEG (with DCT-scaled 1/2, 1/4 and
//! 1/8 overviews), JPEG 2000, GRIB and Zarr are read in place by their own drivers too. Other
//! formats are read whole on open, then windows are cut from memory.
//!
//! ```no_run
//! use terrio::{Window, WindowOptions};
//!
//! let mut r = terrio::open_raster_lazy("https://example.com/cog.tif")?;
//! println!("{} x {}, overviews {:?}", r.width(), r.height(), r.overviews());
//! // A 512 x 512 window of band 1 of the first overview.
//! let opts = WindowOptions { bands: vec![1], overview: Some(0) };
//! let ds = r.read_window(Window::new(0, 0, 512, 512), &opts)?;
//! # Ok::<(), terrio::Error>(())
//! ```

use crate::crs::SpatialRef;
use crate::formats::RasterDriver;
use crate::geotiff::{ChunkTables, GeoTags, PatchedReader, try_read_geo_tags_from};
use crate::raster::DataType;
use crate::raster::Extent;
use crate::raster::RasterData;
use crate::vfs::{self, Location};
use crate::{Error, RasterDataset, Result};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};
use tiff::decoder::{Decoder, DecodingResult, Limits};
use tiff::tags::Tag;

/// The most images (IFDs) looked at for overviews.
const MAX_IMAGES: usize = 256;

/// The bytes buffered over a [`crate::sparse::SparseFile`].
///
/// The TIFF decoder issues many small reads (tag values, predictors and codec streams).
/// Buffering avoids a lock and lookup for every small decoder read. The buffer is at most one
/// sparse block (and at most 64 KiB); SparseBlockReader also clips refills at block boundaries,
/// so read-ahead cannot announce a following block that the decoder never requests.
const SPARSE_BUFFER_BYTES: usize = 64 * 1024;
/// Batching thresholds for amortizing global block-cache lock acquisitions on multi-chunk reads.
const CACHE_LOOKUP_BATCH_CHUNKS: usize = 256;
const CACHE_INSERT_BATCH_CHUNKS: usize = 64;
const CACHE_INSERT_BATCH_BYTES: usize = 2 << 20;

/// Buffers decoded chunks for batched insertion into [`crate::block_cache`] so reads flush at
/// most once per [`CACHE_INSERT_BATCH_CHUNKS`] chunks or [`CACHE_INSERT_BATCH_BYTES`] bytes.
struct CacheInsertBatch {
    handle: u64,
    ifd: usize,
    pending: Vec<(u32, tiff::decoder::DecodingResult, (usize, usize))>,
    pending_bytes: usize,
}

impl CacheInsertBatch {
    fn new(handle: u64, ifd: usize) -> Self {
        Self { handle, ifd, pending: Vec::new(), pending_bytes: 0 }
    }

    fn push(&mut self, idx: u32, samples: tiff::decoder::DecodingResult, dims: (usize, usize)) {
        self.pending_bytes += crate::block_cache::samples_bytes(&samples);
        self.pending.push((idx, samples, dims));
        if self.pending.len() >= CACHE_INSERT_BATCH_CHUNKS || self.pending_bytes >= CACHE_INSERT_BATCH_BYTES {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.pending.is_empty() {
            crate::block_cache::insert_many(self.handle, self.ifd, &mut self.pending);
            self.pending_bytes = 0;
        }
    }
}

/// The most chunks a single prefetch collects.
///
/// A whole-raster read of a file without overviews would otherwise list every strip at once (a
/// very large file has hundreds of thousands). Above this, the read falls back to the existing
/// progressive window reads and the caller's read-ahead.
pub(crate) const MAX_PREFETCH_CHUNKS: usize = 4096;

/// A rectangle of pixels: `width` columns and `height` rows from column `x`, row `y`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// The first column.
    pub x: usize,
    /// The first row.
    pub y: usize,
    /// The number of columns.
    pub width: usize,
    /// The number of rows.
    pub height: usize,
}

impl Window {
    /// A window of `width` x `height` pixels from column `x`, row `y`.
    pub fn new(x: usize, y: usize, width: usize, height: usize) -> Self {
        Self { x, y, width, height }
    }

    /// The window of a whole image.
    pub fn full(width: usize, height: usize) -> Self {
        Self::new(0, 0, width, height)
    }

    /// Whether the window is not empty and lies within an image of `width` x `height` pixels.
    pub fn fits(&self, width: usize, height: usize) -> bool {
        self.width > 0
            && self.height > 0
            && self.x.checked_add(self.width).is_some_and(|e| e <= width)
            && self.y.checked_add(self.height).is_some_and(|e| e <= height)
    }

    /// The error of a read of the window from an image of `width` x `height` pixels, unless it
    /// [`fits`](Self::fits).
    pub(crate) fn check(&self, width: usize, height: usize) -> Result<()> {
        if self.fits(width, height) {
            return Ok(());
        }
        Err(Error::InvalidArgument(format!(
            "window {}x{} at ({}, {}) is outside the {width}x{height} image",
            self.width, self.height, self.x, self.y
        )))
    }
}

/// The bands a read of `bands` (numbered from 1, all for none) reads of a raster of `count` bands,
/// or the error of a band it does not have.
pub(crate) fn read_bands(bands: &[usize], count: usize) -> Result<Vec<usize>> {
    let bands: Vec<usize> = if bands.is_empty() { (1..=count).collect() } else { bands.to_vec() };
    if let Some(b) = bands.iter().find(|b| **b == 0 || **b > count) {
        return Err(Error::InvalidArgument(format!("no band {b}: the raster has {count} band(s)")));
    }
    Ok(bands)
}

/// What [`LazyRaster::read_window`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowOptions {
    /// The bands, numbered from 1 as in GDAL. Empty means all bands.
    pub bands: Vec<usize>,
    /// The overview to read, numbered from 0 (the largest) as in GDAL; `None` for full resolution.
    /// The window is in the overview's pixels.
    pub overview: Option<usize>,
}

/// Bounds on what decoding a GeoTIFF's pixels may allocate, checked before the allocation: a
/// malformed header (a strip of 10^12 pixels in a file of a few bytes) is an error rather than an
/// allocation the process cannot survive.
///
/// The default is the `tiff` crate's: 256 MiB for a decoded chunk (tile or strip). Files with
/// larger chunks, such as a pixel-interleaved GeoTIFF of many bands whose tile holds every band,
/// need a larger limit: the `TERRIO_TIFF_MAX_CHUNK_BYTES` option sets it for the readers opened
/// without explicit limits (see [`TiffReadLimits::from_config`]); see also
/// [`LazyRaster::open_tiff_with_limits`],
/// [`LazyRaster::from_tiff_bytes_with_limits`], [`LazyRaster::from_sparse_with_limits`] and
/// [`crate::open_raster_with_tiff_limits`] for eager reads. The
/// window a read returns is not bounded by it: a window the process cannot hold is refused before
/// it is allocated (see [`crate::usable_memory`]); check the window's size before reading it.
///
/// Nor do the limits bound the chunk tables a reader keeps: after a level's first window read,
/// its chunk offsets and byte counts (about 16 bytes per chunk) are kept for the reader's
/// lifetime, so a file with very many small chunks keeps that memory in use while the reader is
/// open. A reader that decodes on several threads also keeps their decoders between window reads,
/// each with its own copy of those tables: the open readers of the process keep these copies
/// within 256 MiB together (`TERRIO_TIFF_SPARE_CACHEMAX` changes that process-wide budget,
/// or disables spare retention at 0), closing the least recently used decoders of the other readers first,
/// or keep those of one reader when they alone take more. A reader whose decoders were closed
/// opens them again on its next such read, which reads the tables once more for each thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TiffReadLimits {
    /// The most bytes one decoded chunk may take, whichever codec decodes it, and the most a
    /// LERC chunk's Deflate or Zstandard stream may inflate to. The `tiff` crate (0.11) bounds
    /// the size of tag values, such as the chunk offsets, by the same limit.
    pub chunk_bytes: usize,
}

impl Default for TiffReadLimits {
    fn default() -> Self {
        Self { chunk_bytes: Limits::default().decoding_buffer_size }
    }
}

/// The option that sets [`TiffReadLimits::chunk_bytes`] of readers opened without explicit limits.
pub(crate) const TIFF_MAX_CHUNK_BYTES_OPTION: &str = "TERRIO_TIFF_MAX_CHUNK_BYTES";

/// The resource of a GeoTIFF's [`Error::DecodedLimitExceeded`], whose message names
/// [`TIFF_MAX_CHUNK_BYTES_OPTION`].
pub(crate) const TIFF_CHUNK_RESOURCE: &str = "TIFF chunk or tag value";

impl TiffReadLimits {
    /// The limits of a reader opened without explicit ones: the defaults, with
    /// [`TiffReadLimits::chunk_bytes`] set by the `TERRIO_TIFF_MAX_CHUNK_BYTES` option (a positive
    /// number of bytes) when it is set, in the calling thread's scope or the environment
    /// ([`crate::config::get`]). Raise it only for trusted files: it bounds what a malformed
    /// header can make a read allocate.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the option is set to anything but a positive integer.
    pub fn from_config() -> Result<Self> {
        match crate::config::get(TIFF_MAX_CHUNK_BYTES_OPTION) {
            None => Ok(Self::default()),
            Some(v) => v.trim().parse::<usize>().ok().filter(|n| *n > 0).map(|chunk_bytes| Self { chunk_bytes }).ok_or_else(|| {
                Error::InvalidArgument(format!("{TIFF_MAX_CHUNK_BYTES_OPTION} must be a positive integer number of bytes, not '{v}'"))
            }),
        }
    }

    /// No configured chunk/tag limit. Decoded chunk buffers must still fit the process's
    /// usable memory, independently of this limit.
    pub fn unlimited() -> Self {
        Self { chunk_bytes: usize::MAX }
    }

    /// The `tiff` crate's limits. Stored chunks are read as far as the file goes, whatever byte
    /// count they declare (as GDAL reads them), so their size is not limited.
    pub(crate) fn tiff(self) -> Limits {
        let mut l = Limits::unlimited();
        // `tiff` 0.11 bounds tag values by `decoding_buffer_size` and reads `ifd_value_size`
        // nowhere; both are set, should a later version read it.
        l.decoding_buffer_size = self.chunk_bytes;
        l.ifd_value_size = self.chunk_bytes;
        l
    }

    /// [`TiffReadLimits::tiff`] within the bounds of a file of `len` bytes
    /// ([`crate::geotiff::file_limits`]): the tag values the crate allocates are read from the
    /// file, so a file holds at most so many of them, whatever these limits allow.
    pub(crate) fn tiff_within(self, len: u64) -> Limits {
        let file = crate::geotiff::file_limits(len);
        let mut l = self.tiff();
        l.decoding_buffer_size = l.decoding_buffer_size.min(file.decoding_buffer_size);
        l.ifd_value_size = l.ifd_value_size.min(file.ifd_value_size);
        l
    }

    /// The error of a TIFF decoder with these limits: [`Error::DecodedLimitExceeded`], with the
    /// limit, for a chunk or tag value over it.
    pub(crate) fn error(self) -> impl Fn(tiff::TiffError) -> Error + Sync + Copy {
        move |e| match e {
            tiff::TiffError::LimitsExceeded => Error::DecodedLimitExceeded { resource: TIFF_CHUNK_RESOURCE, limit: self.chunk_bytes },
            e => tiff_err(e),
        }
    }
}

/// A raster opened for its metadata, whose pixels are read on demand.
pub struct LazyRaster {
    inner: Inner,
    /// GDAL's external mask, the `.msk` sidecar of a local file without an internal mask: a TIFF
    /// whose first band is the per-dataset mask, with overviews of its own.
    sidecar_mask: Option<Box<LazyRaster>>,
    /// GDAL's external overviews, the `.ovr` TIFF sidecar of a local non-TIFF raster (VRT, PNG,
    /// JPEG, Imagine, AAIGrid, EHdr, JP2, etc.; GeoTIFF holds its `.ovr` inside `TiffRaster`).
    sidecar_ovr: Option<Arc<ExternalOverviews>>,
    asset_policy: Option<crate::stac::AssetReadPolicy>,
}

/// External TIFF overview pyramid (`.ovr` sidecar) attached to a local non-TIFF [`LazyRaster`].
/// Reference: GDAL 3.13.3 (`gcore/gdaldefaultoverviews.cpp`).
struct ExternalOverviews {
    /// The opened `.ovr` TIFF (`Inner::Tiff`). Its `sidecar_mask` holds `.ovr.msk` when attached
    /// (only when the base raster has no `.msk` sidecar, matching GDAL 3.13.3).
    reader: Mutex<LazyRaster>,
    /// Whether `.ovr.msk` is still to be looked for once the base raster's `.msk` check finishes.
    mask_pending: std::sync::atomic::AtomicBool,
    /// Overview levels sorted largest first, matching [`TiffRaster::attach_ovr`]:
    /// `(size, ovr_overview_index)` where `None` is IFD 0 of `.ovr` and `Some(k)` is overview `k`.
    levels: Vec<((usize, usize), Option<usize>)>,
    /// Indices into `levels` of the `.ovr`'s subsequent IFDs in their original file IFD order.
    /// Exposed as the nested overviews of the level whose `ovr_overview_index` is `None` (IFD 0),
    /// matching GDAL 3.13.3's `GDALDefaultOverviews::GetOverview(0)`.
    first_level_overviews: Vec<usize>,
    /// Whether the `.ovr` image at each level (parallel to `levels`) has an internal mask.
    internal_masks: Vec<bool>,
}

impl ExternalOverviews {
    fn from_tiff(reader: LazyRaster) -> Self {
        struct LevelEntry {
            size: (usize, usize),
            ovr_index: Option<usize>,
            ifd: usize,
            has_mask: bool,
        }
        let Inner::Tiff(t) = &reader.inner else { unreachable!("open_ovr always returns Inner::Tiff") };
        let mut entries: Vec<LevelEntry> = t
            .levels
            .iter()
            .enumerate()
            .map(|(i, l)| LevelEntry {
                size: (l.width, l.height),
                ovr_index: i.checked_sub(1),
                ifd: l.ifd,
                has_mask: mask_for_image(&t.masks, l).is_some(),
            })
            .collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.size));
        let mut nested: Vec<(usize, usize)> = entries.iter().enumerate().filter_map(|(j, e)| e.ovr_index.map(|_| (e.ifd, j))).collect();
        nested.sort_unstable();
        let first_level_overviews = nested.into_iter().map(|(_, j)| j).collect();
        let levels = entries.iter().map(|e| (e.size, e.ovr_index)).collect();
        let internal_masks = entries.iter().map(|e| e.has_mask).collect();
        Self {
            reader: Mutex::new(reader),
            mask_pending: std::sync::atomic::AtomicBool::new(true),
            levels,
            first_level_overviews,
            internal_masks,
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, LazyRaster>> {
        self.reader.lock().map_err(|_| Error::InvalidData("external overview reader lock poisoned".into()))
    }

    fn attach_ovr_mask(&self) -> Result<()> {
        if !self.mask_pending.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let mut reader = self.lock()?;
        let name = reader.file_list()?.into_iter().next().unwrap_or_default();
        if !name.is_empty() {
            reader.find_sidecar_mask(&name)?;
        }
        Ok(())
    }

    fn has_internal_mask(&self, overview: usize) -> bool {
        self.internal_masks.get(overview).copied().unwrap_or(false)
    }

    fn level_has_own_mask(&self, overview: usize, base_sidecar_mask: Option<&LazyRaster>) -> bool {
        let Some(&(size, idx)) = self.levels.get(overview) else { return false };
        if let Some(m) = base_sidecar_mask {
            return self.has_internal_mask(overview) || m.overviews().contains(&size);
        }
        let Ok(reader) = self.reader.lock() else { return false };
        if let Some(m) = &reader.sidecar_mask {
            return (m.width(), m.height()) == size || m.overviews().contains(&size);
        }
        match idx {
            None => reader.has_mask(),
            Some(k) => reader.level_has_own_mask(k),
        }
    }
}

impl std::fmt::Debug for LazyRaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyRaster")
            .field("width", &self.width())
            .field("height", &self.height())
            .field("bands", &self.band_count())
            .field("overviews", &self.overviews())
            .finish_non_exhaustive()
    }
}

enum Inner {
    Tiff(Box<TiffRaster>),
    Memory(Arc<RasterDataset>),
    /// A raster another driver reads by window: its header (without pixels) and reader.
    Source(Arc<RasterDataset>, Box<dyn WindowSource>),
}

/// A raster read by window, at full resolution or from an overview, by a driver other than the
/// GeoTIFF one (STAC mosaics, Zarr pyramids).
pub(crate) trait WindowSource: Send + Sync {
    /// Whether a window read gives exactly the window of the whole raster's samples
    /// ([`LazyRaster::windows_are_whole_slices`]).
    fn windows_are_whole_slices(&self) -> bool {
        false
    }

    /// Whether a block that a window takes a part of is kept for the next windows, so that reading
    /// a raster by windows shorter than its blocks decodes few of them again.
    fn keeps_blocks(&self) -> bool {
        false
    }

    /// Whether the source explicitly supplies an affine transform, when known.
    fn geotransform_present(&self) -> Option<bool> {
        None
    }

    /// The declared type of one band, for sources with heterogeneous band types.
    fn band_data_type(&self, _band: usize) -> Option<DataType> {
        None
    }
    /// Stored sample width of a selected level (GDAL 3.13.3 NBITS).
    fn level_sample_bits(&self, _overview: Option<usize>) -> Option<u16> {
        None
    }

    /// Whether already available metadata identifies a palette, without discovering sources.
    fn has_color_table_metadata(&self) -> bool {
        false
    }

    fn overview_has_color_table(&self, _overview: usize) -> bool {
        false
    }

    fn overview_color_table(&mut self, _overview: usize) -> Result<Arc<[[u8; 4]]>> {
        Ok(Arc::from([]))
    }
    /// Driver-specific metadata not represented by the shared raster header.
    fn metadata_item(&self, _key: &str, _domain: &str) -> Option<String> {
        None
    }
    /// Driver-specific band metadata, numbered from one including complex components.
    fn band_metadata_item(&self, _band: usize, _key: &str, _domain: &str) -> Option<String> {
        None
    }
    /// A selected overview dataset's nodata, when it carries its own band metadata.
    fn overview_band_nodata(&self, _overview: usize, _bands: &[usize], _base: &RasterDataset) -> Option<Vec<Option<f64>>> {
        None
    }
    /// The exact integer of a native 64-bit TIFF nodata tag (see [`LazyRaster::band_integer_nodata`]).
    fn band_integer_nodata(&self, _band: usize, _overview: Option<usize>) -> Option<i128> {
        None
    }
    /// Native TIFF overview identity: whether external, and the original IFD index (GDAL 3.13.3).
    fn tiff_overview_ifd(&self, _overview: usize) -> Option<(bool, usize)> {
        None
    }
    /// A second handle to an already shared source.
    fn shared_clone(&self) -> Option<Box<dyn WindowSource>> {
        None
    }
    /// The bytes of decoded data the source keeps between reads for later ones (a PNG's strip
    /// of scanlines, the sources a VRT keeps open), which [`WindowSource::release_retained`]
    /// gives back. Readers that keep sources open count them in their working set.
    fn retained_bytes(&self) -> usize {
        0
    }
    /// Gives back what [`WindowSource::retained_bytes`] counts; later reads of what was given back
    /// decode it again.
    fn release_retained(&mut self) {}
    /// The explicitly tagged source alpha band.
    fn alpha_band(&self) -> Option<usize> {
        None
    }
    /// Whether [`LazyRaster::read`] gives the dataset's metadata items, as the driver's eager
    /// read does, rather than a window's. A GeoTIFF written strip by strip from the source keeps
    /// them too (`gdal_translate` copies them); otherwise it keeps `AREA_OR_POINT` alone. Named
    /// metadata domains are not governed by this: [`LazyRaster::read`] copies those by driver
    /// (VRT, JPEG 2000), whose eager reads are known to carry them, since many sources keep the
    /// items without their eager reads giving the header's domains.
    fn whole_read_keeps_metadata(&self) -> bool {
        false
    }
    /// The sizes `(width, height)` of the overviews, largest first.
    fn overviews(&self) -> Vec<(usize, usize)>;
    /// The north-up geotransform of an overview (numbered from 0) that the format places itself,
    /// apart from the full resolution's scaled to the overview's size (a GeoZarr multiscales
    /// level's `spatial:transform`): by default, none, and the scaled one is used.
    fn overview_geo_transform(&self, _overview: usize) -> Option<[f64; 6]> {
        None
    }
    /// Whether this source carries an external `.ovr` sidecar (through a shared wrapper).
    fn has_sidecar_ovr(&self) -> bool {
        false
    }
    /// Whether the overviews this source reads are an external `.ovr`'s: a sidecar it carries, or
    /// one its driver attaches itself in place of overviews of its own (an Imagine file's).
    fn overviews_are_ovr(&self) -> bool {
        self.has_sidecar_ovr()
    }
    /// The rows strips of the full-resolution image are best made of (a multiple of), so that
    /// each block of the files the source reads is read once: by default, its block height.
    fn row_alignment(&mut self) -> Option<usize> {
        self.block_size().map(|(_, h)| h)
    }
    /// The `(width, height)` of the blocks the full-resolution image is read in, when a copy may be
    /// read a few blocks at a time rather than in strips ([`WindowSource::row_alignment`]'s rows).
    fn block_alignment(&mut self) -> Option<(usize, usize)> {
        None
    }
    /// The block size `(width, height)` reads are best aligned to, when the format has one.
    fn block_size(&self) -> Option<(usize, usize)> {
        None
    }
    /// The block size `(width, height)` of a level (full resolution, or an overview).
    fn level_block_size(&self, _overview: Option<usize>) -> Option<(usize, usize)> {
        self.block_size()
    }
    /// A TIFF block's file offset and byte count, without reading its pixels.
    fn tiff_block_range(&mut self, _band: usize, _x: usize, _y: usize, _overview: Option<usize>) -> Result<Option<(u64, u64)>> {
        Ok(None)
    }
    /// Whether the source exposes a dataset-level validity mask.
    fn has_mask(&self) -> bool {
        false
    }
    /// Reads a mask window: 255 for valid pixels, zero for invalid pixels.
    fn read_mask(&mut self, _level: usize, _window: Window) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    /// Whether a level (`i + 1` for overview `i`) has a mask of its own, which
    /// [`WindowSource::read_own_mask`] reads, rather than none: by default, every level of a
    /// source with a mask.
    fn level_has_own_mask(&self, _level: usize) -> bool {
        self.has_mask()
    }
    /// Whether GDAL's band of a level without a mask of its own reports the mask flags of full
    /// resolution, as an internal overview does: by default, every level.
    fn level_keeps_mask_flags(&self, _level: usize) -> bool {
        true
    }
    /// The overviews (numbered from 0) that GDAL's band of an overview level (`i + 1` for
    /// overview `i`) has of its own, which `RasterIO` chooses among again (see
    /// [`LazyRaster::level_overviews`]): by default, none.
    fn level_band_overviews(&self, _level: usize) -> Vec<usize> {
        Vec::new()
    }
    /// A candidate overview's GDAL `RESAMPLING` item (GDAL 3.13.3), if stored.
    fn level_resampling(&mut self, _overview: usize) -> Option<String> {
        None
    }
    /// The overviews of GDAL's per-dataset mask band (see [`LazyRaster::mask_band_overviews`]):
    /// by default, every overview of a source with a mask.
    fn mask_band_overviews(&self) -> Vec<(usize, usize)> {
        if self.has_mask() { self.overviews() } else { Vec::new() }
    }
    /// The overview indices of a mask overview whose band has its own overviews.
    fn mask_band_nested_overviews(&self, _overview: usize) -> Vec<usize> {
        Vec::new()
    }
    /// Reads an independent mask-band overview by its own index, when the source has one.
    fn read_mask_band_overview(&mut self, _window: Window, _overview: usize) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    /// The bits of a sample of the per-dataset mask band as stored (see
    /// [`LazyRaster::mask_band_bits`]): by default, unknown.
    fn mask_band_bits(&self) -> Option<u16> {
        None
    }
    /// Reads a window of a level's own mask (see [`LazyRaster::read_level_mask`]): `None` for a
    /// level without one. By default, [`WindowSource::read_mask`].
    fn read_own_mask(&mut self, level: usize, window: Window) -> Result<Option<Vec<u8>>> {
        self.read_mask(level, window)
    }
    /// Files a non-streamed source reads; unknown inventories must fail before an export.
    fn input_paths(&self) -> Result<Vec<String>> {
        Err(Error::Unsupported("source inventory unavailable".into()))
    }
    /// Primary source paths (without implicit `.msk`/`.ovr` sidecars). Used to avoid deleting
    /// `{output}.msk` when it is itself one of the inputs.
    fn primary_input_paths(&self) -> Result<Vec<String>> {
        match self.streamed() {
            Some(source) => source.checked_inputs(),
            None => self.input_paths(),
        }
    }
    /// The raster the handles of [`LazyRaster::shared`] read, whose overviews a COG copies.
    fn shared_reader(&self) -> Option<&Mutex<LazyRaster>> {
        None
    }
    /// The source as [`LazyRaster::write`] reads it a strip of rows at a time, several strips at
    /// once; `None` when it is read whole.
    fn streamed(&self) -> Option<&dyn StreamedSource> {
        None
    }
    /// Whether a window is read from the parts of the source it covers alone, so that
    /// [`LazyRaster::write`] reads the source a strip of rows at a time (on one thread) rather
    /// than whole. False for sources that decode the whole raster for any window.
    fn reads_by_window(&self) -> bool {
        false
    }
    /// Whether [`LazyRaster::write`] and [`LazyRaster::can_stream_tile_archive`] should keep
    /// whole-read routing instead of taking strip-read or streamed tile-archive branches (for lazy
    /// readers such as netCDF and HDF5 that intentionally opt out of strip writes).
    fn keeps_whole_write(&self) -> bool {
        false
    }
    /// Whether a [`WindowSource::shared_clone`] reads the file this source opened, safely in
    /// parallel with the source (netCDF and HDF5 readers), or the store it opened on a server or in an
    /// Icechunk repository (Zarr), so that language bindings give
    /// overlapping reads clones of it rather than readers reopened by name, which could open a
    /// file replaced since.
    fn clones_pin_open_file(&self) -> bool {
        false
    }
    /// Reads a window of some bands (numbered from 1) of a level (0 for full resolution, `i + 1`
    /// for overview `i`), band after band.
    fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData>;
    /// Reads a window of some bands with cooperative cancellation checked between blocks/chunks.
    fn read_with_cancel(
        &mut self,
        level: usize,
        window: Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        if let Some(c) = cancel {
            c.check()?;
        }
        self.read(level, window, bands)
    }
    /// Reads a window to be resampled by a non-nearest kernel.
    fn read_for_resampling(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        self.read(level, window, bands)
    }
    /// Reads a window to be resampled by a non-nearest kernel, checking `cancel` between blocks.
    fn read_for_resampling_with_cancel(
        &mut self,
        level: usize,
        window: Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        if let Some(c) = cancel {
            c.check()?;
        }
        self.read_for_resampling(level, window, bands)
    }
    /// Reads a window of some bands resampled to another size (from overviews `RasterIO`
    /// chooses), as GDAL reads a virtual dataset of several sources: each source read for its
    /// part of the output, from the overview it chooses itself. `None` for a source without such
    /// a read, whose levels [`LazyRaster::read_resampled`] resamples. Reference: GDAL 3.13.3.
    fn read_resampled(&mut self, _options: &crate::ResampledReadOptions) -> Result<Option<RasterData>> {
        Ok(None)
    }
    /// Forwards a read into a buffer of the caller's type when supported. Unsupported typed reads
    /// use the generic kernel path rather than rounding to the source's native type first.
    fn read_resampled_as(&mut self, options: &crate::ResampledReadOptions, buffer_type: Option<DataType>) -> Result<Option<RasterData>> {
        if buffer_type.is_some() { Ok(None) } else { self.read_resampled(options) }
    }
    /// Reads the pixels at columns `cols` of rows `rows` of a level (see
    /// [`LazyRaster::read_sampled`]), when the source reads them from the blocks that hold them
    /// alone; `None` for a source that would read the window spanning them.
    fn read_sampled(&mut self, _level: usize, _cols: &[usize], _rows: &[usize], _bands: &[usize]) -> Result<Option<RasterData>> {
        Ok(None)
    }
    /// Reads sampled pixels with cooperative cancellation checked between blocks/chunks.
    fn read_sampled_with_cancel(
        &mut self,
        level: usize,
        cols: &[usize],
        rows: &[usize],
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<Option<RasterData>> {
        if let Some(c) = cancel {
            c.check()?;
        }
        self.read_sampled(level, cols, rows, bands)
    }
}

/// A [`WindowSource`] whose full-resolution rows can be read from several threads at once.
pub(crate) trait StreamedSource: Sync {
    /// The local files the source reads: an output replacing one of them is written from the
    /// source read whole.
    fn inputs(&self) -> Vec<String>;
    /// Source inventory for the overwrite guard. Readers that can fail while
    /// enumerating inputs override this so no destination is opened on failure.
    fn checked_inputs(&self) -> Result<Vec<String>> {
        Ok(self.inputs())
    }
    /// Reads a full-resolution window of some bands (numbered from 1), band after band.
    fn read_rows(&self, window: Window, bands: &[usize]) -> Result<RasterData>;
}

#[derive(Clone)]
struct SharedRaster {
    referenced: bool,
    reader: Arc<Mutex<LazyRaster>>,
    block: Option<(usize, usize)>,
    alpha: Option<usize>,
    mask: bool,
    mask_bits: Option<u16>,
    /// The wrapped reader's [`WindowSource::whole_read_keeps_metadata`], so that both handles
    /// of [`LazyRaster::shared`] read whole as the reader did.
    keeps_metadata: bool,
}
impl SharedRaster {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, LazyRaster>> {
        self.reader.lock().map_err(|_| Error::InvalidData("shared raster lock poisoned".into()))
    }
}
impl WindowSource for SharedRaster {
    fn shared_reader(&self) -> Option<&Mutex<LazyRaster>> {
        Some(&self.reader)
    }
    fn primary_input_paths(&self) -> Result<Vec<String>> {
        self.lock()?.primary_input_paths()
    }
    fn tiff_block_range(&mut self, band: usize, x: usize, y: usize, overview: Option<usize>) -> Result<Option<(u64, u64)>> {
        self.lock()?.tiff_block_range(band, x, y, overview)
    }
    fn geotransform_present(&self) -> Option<bool> {
        Some(self.referenced)
    }
    fn whole_read_keeps_metadata(&self) -> bool {
        self.keeps_metadata
    }
    fn band_data_type(&self, band: usize) -> Option<DataType> {
        self.lock().ok().map(|reader| reader.band_data_type(band))
    }
    fn level_sample_bits(&self, overview: Option<usize>) -> Option<u16> {
        self.lock().ok()?.level_sample_bits(overview)
    }
    fn has_color_table_metadata(&self) -> bool {
        self.lock().is_ok_and(|reader| reader.has_color_table_metadata())
    }
    fn overview_has_color_table(&self, overview: usize) -> bool {
        self.lock().is_ok_and(|reader| reader.level_has_color_table(Some(overview)))
    }
    fn overview_color_table(&mut self, overview: usize) -> Result<Arc<[[u8; 4]]>> {
        self.lock()?.level_color_table(Some(overview))
    }
    fn metadata_item(&self, key: &str, domain: &str) -> Option<String> {
        self.lock().ok()?.metadata_item(key, domain)
    }
    fn band_metadata_item(&self, band: usize, key: &str, domain: &str) -> Option<String> {
        self.lock().ok()?.band_metadata_item(band, key, domain)
    }
    fn overview_band_nodata(&self, overview: usize, bands: &[usize], _base: &RasterDataset) -> Option<Vec<Option<f64>>> {
        Some(self.lock().ok()?.level_band_nodata(bands, Some(overview)))
    }
    fn band_integer_nodata(&self, band: usize, overview: Option<usize>) -> Option<i128> {
        self.lock().ok()?.band_integer_nodata(band, overview)
    }
    fn tiff_overview_ifd(&self, overview: usize) -> Option<(bool, usize)> {
        self.lock().ok()?.tiff_overview_ifd(overview)
    }
    fn shared_clone(&self) -> Option<Box<dyn WindowSource>> {
        Some(Box::new(self.clone()))
    }
    /// 0 while another handle reads the source, rather than waiting for that read.
    fn retained_bytes(&self) -> usize {
        self.reader.try_lock().map_or(0, |reader| reader.retained_bytes())
    }
    fn release_retained(&mut self) {
        if let Ok(mut reader) = self.reader.try_lock() {
            reader.release_retained();
        }
    }
    fn read_resampled(&mut self, options: &crate::ResampledReadOptions) -> Result<Option<RasterData>> {
        self.lock()?.source_read_resampled(options)
    }
    fn read_resampled_as(&mut self, options: &crate::ResampledReadOptions, buffer_type: Option<DataType>) -> Result<Option<RasterData>> {
        self.lock()?.source_read_resampled_as(options, buffer_type)
    }
    fn alpha_band(&self) -> Option<usize> {
        self.alpha
    }
    fn overviews(&self) -> Vec<(usize, usize)> {
        self.lock().map(|reader| reader.overviews()).unwrap_or_default()
    }
    // A poisoned lock gives `None` here (the scaled transform); the level's read itself then
    // fails on the same lock (`SharedRaster::lock`).
    fn overview_geo_transform(&self, overview: usize) -> Option<[f64; 6]> {
        self.lock().ok()?.source_overview_geo_transform(overview)
    }
    fn has_sidecar_ovr(&self) -> bool {
        self.lock().is_ok_and(|reader| reader.has_sidecar_ovr())
    }
    fn overviews_are_ovr(&self) -> bool {
        self.lock().is_ok_and(|reader| reader.overviews_are_ovr())
    }
    fn block_size(&self) -> Option<(usize, usize)> {
        self.block
    }
    fn level_block_size(&self, overview: Option<usize>) -> Option<(usize, usize)> {
        self.lock().ok()?.level_block_size(overview)
    }
    fn has_mask(&self) -> bool {
        self.mask
    }
    fn read_mask(&mut self, level: usize, window: Window) -> Result<Option<Vec<u8>>> {
        self.lock()?.read_mask(window, level.checked_sub(1))
    }
    fn level_has_own_mask(&self, level: usize) -> bool {
        level.checked_sub(1).map_or(self.mask, |i| self.lock().is_ok_and(|reader| reader.level_has_own_mask(i)))
    }
    fn level_keeps_mask_flags(&self, level: usize) -> bool {
        level.checked_sub(1).is_none_or(|i| self.lock().map_or(true, |reader| reader.level_keeps_mask_flags(i)))
    }
    fn level_band_overviews(&self, level: usize) -> Vec<usize> {
        level.checked_sub(1).and_then(|i| self.lock().ok().map(|reader| reader.level_overviews(Some(i)))).unwrap_or_default()
    }
    fn level_resampling(&mut self, overview: usize) -> Option<String> {
        self.lock().ok()?.level_resampling(overview)
    }
    fn mask_band_overviews(&self) -> Vec<(usize, usize)> {
        self.lock().map(|reader| reader.mask_band_overviews()).unwrap_or_default()
    }
    fn mask_band_nested_overviews(&self, overview: usize) -> Vec<usize> {
        self.lock().map(|reader| reader.mask_band_nested_overviews(overview)).unwrap_or_default()
    }
    fn read_mask_band_overview(&mut self, window: Window, overview: usize) -> Result<Option<Vec<u8>>> {
        self.lock()?.read_mask_band(window, Some(overview), crate::WindowSampling::Integer).map(Some)
    }
    fn mask_band_bits(&self) -> Option<u16> {
        self.mask_bits
    }
    fn read_own_mask(&mut self, level: usize, window: Window) -> Result<Option<Vec<u8>>> {
        self.lock()?.read_level_mask(window, level.checked_sub(1))
    }
    fn streamed(&self) -> Option<&dyn StreamedSource> {
        Some(self)
    }
    fn reads_by_window(&self) -> bool {
        self.lock().is_ok_and(|reader| reader.reads_by_window())
    }
    fn keeps_whole_write(&self) -> bool {
        self.lock().is_ok_and(|reader| match &reader.inner {
            Inner::Source(_, s) => s.keeps_whole_write(),
            _ => false,
        })
    }
    fn row_alignment(&mut self) -> Option<usize> {
        self.lock().ok().and_then(|mut reader| reader.row_alignment())
    }
    fn block_alignment(&mut self) -> Option<(usize, usize)> {
        self.lock().ok().and_then(|mut reader| reader.block_alignment())
    }
    fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        Ok(self.lock()?.read_window(window, &WindowOptions { bands: bands.into(), overview: level.checked_sub(1) })?.raster.data)
    }
    fn read_with_cancel(
        &mut self,
        level: usize,
        window: Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        Ok(self
            .lock()?
            .read_window_with_cancel(window, &WindowOptions { bands: bands.into(), overview: level.checked_sub(1) }, cancel)?
            .raster
            .data)
    }
    fn read_for_resampling(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        self.lock()?.read_window_for_resampling(window, &WindowOptions { bands: bands.to_vec(), overview: level.checked_sub(1) })
    }
    fn read_for_resampling_with_cancel(
        &mut self,
        level: usize,
        window: Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        self.lock()?.read_window_for_resampling_with_cancel(
            window,
            &WindowOptions { bands: bands.to_vec(), overview: level.checked_sub(1) },
            cancel,
        )
    }
    fn read_sampled(&mut self, level: usize, cols: &[usize], rows: &[usize], bands: &[usize]) -> Result<Option<RasterData>> {
        self.lock()?.read_sampled(cols, rows, &WindowOptions { bands: bands.into(), overview: level.checked_sub(1) })
    }
    fn read_sampled_with_cancel(
        &mut self,
        level: usize,
        cols: &[usize],
        rows: &[usize],
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<Option<RasterData>> {
        self.lock()?.read_sampled_with_cancel(cols, rows, &WindowOptions { bands: bands.into(), overview: level.checked_sub(1) }, cancel)
    }
}
impl StreamedSource for SharedRaster {
    fn inputs(&self) -> Vec<String> {
        self.checked_inputs().unwrap_or_default()
    }
    fn checked_inputs(&self) -> Result<Vec<String>> {
        self.lock()?.input_paths()
    }
    fn read_rows(&self, window: Window, bands: &[usize]) -> Result<RasterData> {
        Ok(self.lock()?.read_window(window, &WindowOptions { bands: bands.into(), overview: None })?.raster.data)
    }
}

/// Opens a raster lazily: see [`LazyRaster::open`].
pub fn open_raster_lazy(path: &str) -> Result<LazyRaster> {
    LazyRaster::open(path)
}

/// Opens `path` to be written through [`LazyRaster::write`] (a strip of rows at a time when its
/// reader reads by window), or `None` when it is left to the whole read: files of the formats
/// [`crate::formats::RasterDriver::reads_by_window`] names are opened, others (such as Esri ASCII
/// grids) are not; a Zarr store is known by any name the Zarr reader takes (`ZARR:"store"`, a
/// directory by its layout, a remote `.zarr` location). A `GDAL:` path, or a file the lazy reader
/// cannot open (one only GDAL's fallback reads), is left to the whole read, which reports any
/// error; so is a VRT it cannot read by window (its sources resampled, or read whole themselves),
/// and a Zarr group of more than one array named by the group. A file its lazy reader reads
/// whole at open (an interlaced PNG) is returned, read, and written whole.
pub fn open_raster_by_window(path: &str) -> Option<LazyRaster> {
    use crate::formats::RasterDriver;
    let driver = window_driver(path);
    if !driver.is_some_and(RasterDriver::reads_by_window) || path.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("GDAL:")) {
        return None;
    }
    LazyRaster::open(path).ok().filter(|r| !matches!(driver, Some(RasterDriver::VRT | RasterDriver::Zarr)) || r.reads_by_window())
}

/// The driver [`open_raster_by_window`] takes `path` for: its extension's (a file in a remote
/// store's tree, `s3://b/x.zarr/m.vrt`, is a VRT), else Zarr for a name the Zarr reader takes.
fn window_driver(path: &str) -> Option<crate::formats::RasterDriver> {
    let driver = crate::formats::RasterDriver::for_extension(path);
    #[cfg(feature = "zarr")]
    if driver.is_none() && crate::drivers::zarr::parse_name(path).is_some() {
        return Some(crate::formats::RasterDriver::Zarr);
    }
    driver
}

/// A raster a public constructor opened (callers may hand them untrusted files), unless it
/// declares more than `TERRIO_MAX_DECLARED_BYTES` or `TERRIO_MAX_BANDS` allow (see
/// [`crate::declared`]).
fn declared_allowed(opened: Result<Option<LazyRaster>>) -> Result<Option<LazyRaster>> {
    let opened = opened?;
    if let Some(r) = &opened {
        crate::declared::check_lazy(r)?;
    }
    Ok(opened)
}

/// Refuses an eager raster `r` opened from `path` that declares more than `budget` has left.
fn check_eager_budget(r: &LazyRaster, path: &str, budget: &crate::declared::EagerBudget) -> Result<()> {
    let bytes = crate::declared::lazy_declared_bytes(r);
    if bytes > u128::from(budget.available()) {
        let shown = if r.is_complex() { r.band_count() / 2 } else { r.band_count() };
        return Err(naming_eager_file(
            budget.refusal(Some(&format!("{} x {} pixels in {shown} band(s), {bytes} bytes", r.width(), r.height()))),
            path,
        ));
    }
    Ok(())
}

/// Names `path` in an eager budget's [`Error::ResourceLimit`], which [`crate::declared`] words
/// without the file it was checking.
fn naming_eager_file(err: Error, path: &str) -> Error {
    match err {
        Error::ResourceLimit(msg) => Error::ResourceLimit(format!("'{path}': {msg}")),
        other => other,
    }
}

impl LazyRaster {
    pub(crate) fn enter_asset_read(&self) -> Result<Option<crate::stac::AssetReadScope>> {
        self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()
    }

    /// A clone of an open window source that reads the file it opened (see
    /// `WindowSource::clones_pin_open_file`), for reads that overlap this raster's own; `None`
    /// for other rasters, which are reopened by name.
    pub fn try_clone_pinned(&mut self) -> Option<Self> {
        let Inner::Source(_, source) = &self.inner else { return None };
        if !source.clones_pin_open_file() {
            return None;
        }
        self.try_clone_open()
    }

    /// Clones an open window source directly when its backing reader can share the already-open
    /// file handle without reopening by path (for example netCDF and HDF5 window sources).
    pub fn try_clone_open(&mut self) -> Option<Self> {
        let Inner::Source(header, source) = &self.inner else { return None };
        let cloned = source.shared_clone()?;
        let inner = Inner::Source(header.clone(), cloned);
        let sidecar_mask = self.sidecar_mask.as_mut().map(|m| Box::new(m.shared()));
        Some(Self { inner, sidecar_mask, sidecar_ovr: self.sidecar_ovr.clone(), asset_policy: self.asset_policy.clone() })
    }

    /// Shares this raster without decoding pixels or copying loaded pixel buffers.
    /// Lazy handles serialize access to their existing reader and retain window/overview reads.
    /// Handles are read-only aliases: replacing one handle does not replace the others. Loaded
    /// pixels are immutable shared buffers; changes to backing files are not snapshotted.
    pub fn shared(&mut self) -> Self {
        if let Inner::Memory(ds) = &self.inner {
            let inner = Inner::Memory(ds.clone());
            let sidecar_mask = self.sidecar_mask.as_mut().map(|m| Box::new(m.shared()));
            return Self { inner, sidecar_mask, sidecar_ovr: self.sidecar_ovr.clone(), asset_policy: self.asset_policy.clone() };
        }
        if let Some(cloned) = self.try_clone_open() {
            return cloned;
        }
        let mut header = self.header();
        if let Inner::Tiff(t) = &self.inner {
            header.raster.metadata = t.tags.metadata.clone();
            header.band_metadata = t.tags.band_properties.clone();
            header.color_table = t.tags.color_table.clone();
            header.gcps = t.tags.gcps.clone();
            header.raster.crs = t.tags.crs_info();
        }
        let block = self.block_size();
        let alpha = self.alpha_band();
        let mask = self.has_mask();
        let mask_bits = self.mask_band_bits();
        let referenced = self.geotransform_present();
        let keeps_metadata = matches!(&self.inner, Inner::Source(_, source) if source.whole_read_keeps_metadata());
        let policy = self.asset_policy.clone();
        let replacement = Self::from(header.clone());
        let original = std::mem::replace(self, replacement);
        let shared = SharedRaster { referenced, reader: Arc::new(Mutex::new(original)), block, alpha, mask, mask_bits, keeps_metadata };
        *self = Self::from_source(header.clone(), Box::new(shared.clone()));
        self.asset_policy = policy.clone();
        let mut alias = Self::from_source(header, Box::new(shared));
        alias.asset_policy = policy;
        alias
    }

    /// Whether the raster explicitly carries a geotransform, rather than falling back to the
    /// unit-pixel grid [`geo_transform`](Self::geo_transform) gives: false for an unreferenced
    /// image (a PNG or JPEG without a world file, a TIFF without geo tags), true for a
    /// georeferenced one (a GeoTIFF with tie points, a PNG with a `.pgw` world file) or a source
    /// whose driver always supplies one. A source that does not say is taken as referenced.
    pub fn geotransform_present(&self) -> bool {
        match &self.inner {
            Inner::Tiff(t) => t.tags.geo_transform.is_some(),
            // A source that does not say (most windowed sources) falls back to its header's flag.
            Inner::Source(ds, source) => source.geotransform_present().or(ds.geotransform_present).unwrap_or(true),
            Inner::Memory(ds) => ds.geotransform_present.unwrap_or(true),
        }
    }

    pub(crate) fn primary_input_paths(&self) -> Result<Vec<String>> {
        let _scope = self.enter_asset_read()?;
        match &self.inner {
            Inner::Tiff(t) => {
                let mut paths = t.file.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>();
                if let Some(path) = &t.backing_file {
                    paths.push(path.to_string_lossy().into_owned());
                }
                if let Some(path) = t.zip.as_ref().and_then(|zip| zip.native_archive()) {
                    paths.push(path.to_string_lossy().into_owned());
                }
                Ok(paths)
            }
            Inner::Memory(_) => Ok(Vec::new()),
            Inner::Source(_, source) => source.primary_input_paths(),
        }
    }

    /// Sets [`crate::RasterWriteOptions::keep_mask_sidecar`] when `{path}.msk`, `{path}.ovr` or `{path}.msk.ovr` is
    /// one of this raster's primary inputs (including through a VRT, catalog, symlink or hard
    /// link), so writing to `path` does not delete its own source.
    pub fn keep_source_mask(&self, options: &mut crate::RasterWriteOptions, path: &str) {
        if options.keep_mask_sidecar {
            return;
        }
        let sidecars: Vec<_> =
            crate::dataset::STALE_SIDECARS.iter().map(|e| format!("{path}.{e}")).filter(|s| std::fs::symlink_metadata(s).is_ok()).collect();
        if sidecars.is_empty() {
            return;
        }
        if let Ok(paths) = self.primary_input_paths()
            && sidecars.iter().any(|s| crate::ops::strips::overwrites(s, &paths))
        {
            options.keep_mask_sidecar = true;
        }
    }

    pub(crate) fn input_paths(&self) -> Result<Vec<String>> {
        let _scope = self.enter_asset_read()?;
        let mut paths = match &self.inner {
            Inner::Tiff(t) => {
                let mut paths = t.file.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>();
                if let Some(path) = &t.backing_file {
                    paths.push(path.to_string_lossy().into_owned());
                }
                if let Some(path) = t.zip.as_ref().and_then(|zip| zip.native_archive()) {
                    paths.push(path.to_string_lossy().into_owned());
                }
                paths
            }
            Inner::Memory(_) => Vec::new(),
            Inner::Source(_, source) => match source.streamed() {
                Some(source) => source.checked_inputs()?,
                None => source.input_paths()?,
            },
        };
        if let Some(ovr) = &self.sidecar_ovr {
            paths.extend(ovr.lock()?.input_paths()?);
        }
        if let Some(mask) = &self.sidecar_mask {
            paths.extend(mask.input_paths()?);
        }
        Ok(paths)
    }

    /// The files the dataset is read from, as GDAL's `GetFileList` lists them: for a GeoTIFF, the
    /// file as it was named (a path, URL or archive member), the `.ovr` whose overviews it took,
    /// the `.msk` sidecar mask and the `.aux.xml` sidecar whose CRS or nodata it took; the files
    /// of a VRT or catalog's sources. Empty for rasters in memory or read from a
    /// [`crate::sparse::SparseFile`]. Unlike GDAL's, the list has no RPC sidecar.
    pub fn file_list(&self) -> Result<Vec<String>> {
        let mut files = match &self.inner {
            Inner::Tiff(t) => t.files.clone(),
            Inner::Memory(_) => Vec::new(),
            Inner::Source(_, source) => {
                let _scope = self.enter_asset_read()?;
                match source.streamed() {
                    Some(source) => source.checked_inputs()?,
                    None => source.input_paths()?,
                }
            }
        };
        if let Some(ovr) = &self.sidecar_ovr {
            let at = files.len().min(1);
            files.splice(at..at, ovr.lock()?.file_list()?);
        }
        // As GDAL lists them: the file, its `.ovr`, its `.msk`, then its `.aux.xml`. The `.msk`'s
        // own `.msk.ovr` follows the `.ovr`, as the mask of the `.ovr`'s images (GDAL 3.13.2).
        if let Some(mask) = &self.sidecar_mask {
            let mut own = mask.file_list()?;
            if let Some(ovr) = files.iter().position(|f| f.ends_with(".ovr"))
                && let Some(i) = own.iter().position(|f| f.ends_with(".msk.ovr"))
            {
                files.insert(ovr + 1, own.remove(i));
            }
            let at = files.iter().position(|f| f.ends_with(".aux.xml")).unwrap_or(files.len());
            files.splice(at..at, own);
        }
        Ok(files)
    }

    /// Opens a raster: a path, URL, `s3://`, `gs://` or `az://` object, or zip archive member.
    ///
    /// GeoTIFFs are read in place: only their headers are read now. So are raw-layout rasters (SRTM
    /// tiles, EHdr, ENVI, SAGA, ERS, Idrisi and Surfer 6 grids), JPEG 2000, GRIB and Zarr, and for
    /// local files, non-interlaced PNG and 1- and 3-component 8-bit Huffman baseline, extended
    /// sequential and progressive JPEG with integer component sampling ratios (exposing DCT-scaled
    /// 1/2, 1/4 and 1/8 overviews for each factor where
    /// `width / factor >= 128 || height / factor >= 128`, without EXIF thumbnail overview
    /// selection). Callers that already hold compressed PNG or JPEG bytes in memory can use
    /// [`crate::memory::open_raster_lazy_bytes`] for the same row-streaming reader. Other formats
    /// — including remote or zip-member PNG/JPEG, interlaced PNG, and 4-component (CMYK/YCCK),
    /// fractional-sampling, 12-bit, lossless or arithmetic-coded JPEG — are read whole.
    ///
    /// A raster that declares more than the options `TERRIO_MAX_DECLARED_BYTES` (width x height x
    /// bands x bytes per sample) or `TERRIO_MAX_BANDS` allow, when they are set, is refused with
    /// [`Error::ResourceLimit`] naming the option: from its headers, before any pixel is read,
    /// where its reader reads headers first.
    pub fn open(path: &str) -> Result<Self> {
        Self::open_budgeted(path, None)
    }

    /// [`LazyRaster::open`], an eager-only format bounded by `eager_budget` when one is given
    /// ([`LazyRaster::open_with_eager_budget`]).
    fn open_budgeted(path: &str, eager_budget: Option<&crate::declared::EagerBudget>) -> Result<Self> {
        let policy = crate::stac::AssetReadPolicy::nested(path)?;
        let _scope = policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        crate::formats::check_allowed(path, Some(crate::formats::Kind::Raster))?;
        // A missing file, or a directory, is named in the error.
        let mut r = Self::open_without_sidecars(path, eager_budget).map_err(|e| e.naming_local_file(path))?;
        // What it declares, from its header (a format read whole was checked when it was read).
        crate::declared::check_lazy(&r)?;
        // A raster read whole, whether by an eager-only reader or by a lazy opener that reads its
        // target whole (a `STAC:` asset): within what the budget has left.
        if let Some(budget) = eager_budget
            && !r.is_lazy()
        {
            check_eager_budget(&r, path, budget)?;
        }
        r.find_sidecar_ovr(path)?;
        r.find_sidecar_mask(path)?;
        if r.asset_policy.is_none() {
            r.asset_policy = policy;
        }
        Ok(r)
    }

    /// Attaches the external `.ovr` TIFF pyramid beside any local non-TIFF raster (VRT, PNG, JPEG,
    /// Imagine, AAIGrid, EHdr, JP2, etc.), matching GDAL 3.13.3 (`GDALDefaultOverviews`).
    ///
    /// Costs at most one `stat` (`is_file`) check when no `.ovr` exists, and zero when sidecar
    /// probing is disabled (`TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` /
    /// `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`) or `GTiff` is not in the driver allow-list.
    /// Tile-pyramid containers and directory stores (`GPKG`, `MBTiles`, `PMTiles`, `Zarr`,
    /// `STACTA`) do not use `.ovr` sidecars, and `HFA` prefers its own internal overviews when
    /// present; `VRT` and `JP2` let an explicit `.ovr` override implicit/native levels, as in
    /// GDAL 3.13.3. Looking for `.ovr.msk` is deferred to [`LazyRaster::find_sidecar_mask`], after
    /// checking whether the base raster has a `.msk` sidecar.
    ///
    /// Corrupt, unreadable, or band/type-mismatched `.ovr` files are ignored without failing the
    /// open; resource-limit refusals (`TERRIO_MAX_DECLARED_BYTES`, `TERRIO_MAX_BANDS`,
    /// `TiffReadLimits`) propagate as [`Error::ResourceLimit`], matching GeoTIFF `.tif.ovr` and
    /// `.msk` sidecars.
    pub(crate) fn find_sidecar_ovr(&mut self, path: &str) -> Result<()> {
        if crate::config::sidecars_disabled() {
            return Ok(());
        }
        self.attach_sidecar_ovr(path)
    }

    /// Attaches the `.ovr` as [`LazyRaster::find_sidecar_ovr`] does, without checking whether
    /// sidecar probing is enabled.
    fn attach_sidecar_ovr(&mut self, path: &str) -> Result<()> {
        if matches!(self.inner, Inner::Tiff(_)) {
            return Ok(());
        }
        let Location::Local(p) = Location::parse(path) else { return Ok(()) };
        match self.driver() {
            RasterDriver::GTiff
            | RasterDriver::Cog
            | RasterDriver::GPKG
            | RasterDriver::MBTiles
            | RasterDriver::PMTiles
            | RasterDriver::Zarr
            | RasterDriver::STACTA => return Ok(()),
            // HFA prefers its internal overviews over an external `.ovr` (GDAL 3.13.3).
            RasterDriver::HFA if !self.overviews().is_empty() => return Ok(()),
            _ => {}
        }
        // A TIFF `.ovr` stores one sample type across all bands.
        let data_type = self.data_type();
        let bands = self.band_count();
        if (1..=bands).any(|b| self.band_data_type(b) != data_type) {
            return Ok(());
        }
        let ovr = ovr_path(&p);
        if crate::formats::check_driver_allowed("GTiff", &ovr.to_string_lossy(), crate::formats::Kind::Raster).is_err() {
            return Ok(());
        }
        if let Some(reader) = open_ovr(&ovr, (bands, data_type, self.is_complex()), TiffReadLimits::from_config)? {
            self.sidecar_ovr = Some(Arc::new(ExternalOverviews::from_tiff(reader)));
        }
        Ok(())
    }

    /// Attaches the `.msk` sidecar of a local file (`dem.tif.msk`, as GDAL writes it when
    /// `GDAL_TIFF_INTERNAL_MASK=NO` or for formats without internal masks) when the raster has
    /// no internal mask and the sidecar is a per-dataset mask of its size. Then, only without
    /// that sidecar, the `.ovr.msk` of an `.ovr` whose mask was left to look for: GDAL never looks
    /// for it when the base has a `.msk` (GDAL 3.13.2, `GDALDefaultOverviews::HaveMaskFile`).
    pub(crate) fn find_sidecar_mask(&mut self, path: &str) -> Result<()> {
        self.find_base_sidecar_mask(path)?;
        if self.sidecar_mask.is_none() {
            if let Inner::Tiff(t) = &mut self.inner
                && t.ovr_mask_pending
            {
                t.attach_ovr_mask()?;
            }
            if let Some(ovr) = &self.sidecar_ovr {
                ovr.attach_ovr_mask()?;
            }
        }
        Ok(())
    }

    /// The base raster's own `.msk`, as [`LazyRaster::find_sidecar_mask`] attaches it.
    fn find_base_sidecar_mask(&mut self, path: &str) -> Result<()> {
        // Not under `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, where GDAL sees an empty directory
        // and reads no `.msk` (GDAL 3.12.1: the mask is then all valid), nor when the allow-list
        // refuses the sidecar, which GDAL cannot read with its GTiff driver de-registered.
        if self.has_mask() || !Location::parse(path).is_local() || crate::config::sidecars_disabled() {
            return Ok(());
        }
        let msk = format!("{path}.msk");
        if !std::path::Path::new(&msk).is_file() || crate::formats::check_allowed(&msk, Some(crate::formats::Kind::Raster)).is_err() {
            return Ok(());
        }
        // Per-dataset (INTERNAL_MASK_FLAGS_1=2, GMF_PER_DATASET): one mask for every band.
        let per_dataset = crate::geotiff::read_geo_tags(std::path::Path::new(&msk)).is_none_or(|t| {
            t.metadata
                .iter()
                .find(|(k, _)| k == "INTERNAL_MASK_FLAGS_1")
                .is_none_or(|(_, v)| v.trim().parse::<u32>().is_ok_and(|f| f & 2 != 0))
        });
        let limits = match &self.inner {
            Inner::Tiff(t) => t.limits,
            _ => TiffReadLimits::default(),
        };
        match Self::open_tiff_with_limits(&msk, limits) {
            Ok(Some(m)) if per_dataset && (m.width(), m.height()) == (self.width(), self.height()) => {
                self.sidecar_mask = Some(Box::new(m));
            }
            Err(error) if error.is_resource_refusal() => return Err(error),
            _ => (),
        }
        Ok(())
    }

    /// Attaches the `.ovr` beside a local raster, even under
    /// `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, which keeps an ordinary open from reading it:
    /// for an external refresh over an extent, which keeps that `.ovr`'s pixels outside it
    /// (`ops::overview`). A GeoTIFF's is attached without checking for internal overviews: the
    /// caller refuses a GeoTIFF that has them first. Another format's is attached as
    /// [`LazyRaster::find_sidecar_ovr`] attaches it (in place of a VRT's or JPEG 2000 file's own
    /// levels), unless already attached.
    pub(crate) fn attach_managed_ovr(&mut self, path: &str) -> Result<()> {
        match (&mut self.inner, Location::parse(path)) {
            (Inner::Tiff(t), Location::Local(p)) => {
                let mut ovr = p.into_os_string();
                ovr.push(".ovr");
                t.attach_ovr(std::path::Path::new(&ovr), true)?;
            }
            (Inner::Tiff(_), _) => (),
            _ if self.sidecar_ovr.is_some() => (),
            _ => self.attach_sidecar_ovr(path)?,
        }
        Ok(())
    }

    /// Opens a raster like [`LazyRaster::open`], bounding eager-only formats (formats decoded
    /// whole into memory rather than read lazily) to what `budget` has left. Lazy formats bypass
    /// the budget and continue to follow any caller-configured `TERRIO_MAX_DECLARED_BYTES`; a VRT
    /// carries `budget` into its sources. A budget with nothing left refuses eager-only formats
    /// without decoding.
    ///
    /// The budget bounds memory before pixel decoding for readers that check what their header
    /// declares on the calling thread ([`crate::declared::check`], under
    /// [`crate::declared::EagerBudget::scope`]): including JPEG, whose every frame type is checked
    /// from its header. A reader that decodes without such a check is refused by a size check once
    /// opened, after its decode.
    pub(crate) fn open_with_eager_budget(path: &str, budget: &crate::declared::EagerBudget) -> Result<Self> {
        Self::open_budgeted(path, Some(budget))
    }

    fn open_without_sidecars(path: &str, eager_budget: Option<&crate::declared::EagerBudget>) -> Result<Self> {
        if let Some(r) = Self::open_lazy_without_sidecars(path, eager_budget)? {
            return Ok(r);
        }
        let Some(budget) = eager_budget else { return Self::open_eager_without_sidecars(path) };
        if budget.available() == 0 {
            return Err(naming_eager_file(budget.refusal(None), path));
        }
        budget.scope(|| Self::open_eager_without_sidecars(path)).map_err(|e| naming_eager_file(e, path))
    }

    fn open_lazy_without_sidecars(path: &str, eager_budget: Option<&crate::declared::EagerBudget>) -> Result<Option<Self>> {
        if let Some(result) = crate::catalog::open_lazy(path) {
            return result.map(Some);
        }
        if let Some(result) = crate::stac::open_lazy_with_eager_budget(path, eager_budget) {
            return result.map(Some);
        }
        // Under an eager budget, a local VRT identified by its content (whatever its name) is read
        // by window too, so the budget reaches its sources.
        if crate::dataset::is_vrt_location(path) || (eager_budget.is_some() && is_local_vrt(path)) {
            return crate::ops::vrt::open_virtual_raster_with_eager_budget(path, eager_budget).map(Some);
        }
        if let Some(result) = crate::drivers::open_lazy(path) {
            return result.map(Some);
        }
        // netCDF variables and HDF5 datasets open here too, which `info` reads whole. Not under an
        // eager budget: the whole read, which it bounds, is how they are opened then.
        #[cfg(feature = "netcdf-hdf5")]
        if eager_budget.is_none()
            && let Some(result) = crate::drivers::open_lazy_netcdf_hdf5(path)
        {
            return result.map(Some);
        }
        // GeoPackage rasters open here rather than in `drivers::open_lazy`, which `info` uses for a
        // file's whole dataset: `info` lists a GeoPackage's vector layers and raster tables.
        #[cfg(feature = "sqlite")]
        if let Some(result) = crate::drivers::gpkg::open_lazy(path) {
            return result.map(Some);
        }
        #[cfg(feature = "tiles")]
        if let Some(t) = crate::tiles::raster::open_lazy(path)? {
            return Ok(Some(Self::from_tiles(t)));
        }
        // `LazyRaster::open` checks what it declares before looking for a sidecar mask, and looks
        // for the `.ovr`'s own mask once it knows whether the base has a `.msk`.
        Self::open_tiff_using(path, TiffReadLimits::from_config, true)
    }

    fn open_eager_without_sidecars(path: &str) -> Result<Self> {
        // A local VRT whatever its name, as GDAL's VRT driver identifies it by its content,
        // read as a `.vrt` is. An allow-list without VRT has refused it.
        if is_local_vrt(path) {
            crate::ops::vrt::read_vrt(path).map(|ds| Self {
                inner: Inner::Memory(Arc::new(ds)),
                sidecar_mask: None,
                sidecar_ovr: None,
                asset_policy: crate::stac::AssetReadPolicy::current(),
            })
        } else {
            crate::open_raster(path).map(|ds| Self {
                inner: Inner::Memory(Arc::new(ds)),
                sidecar_mask: None,
                sidecar_ovr: None,
                asset_policy: crate::stac::AssetReadPolicy::current(),
            })
        }
    }

    /// Opens a GeoTIFF in place, reading only its headers. Returns `None` when the file is not a
    /// TIFF (having read only its first bytes). Refused when it declares more than
    /// `TERRIO_MAX_DECLARED_BYTES` or `TERRIO_MAX_BANDS` allow, as [`LazyRaster::open`] refuses it.
    pub fn open_tiff(path: &str) -> Result<Option<Self>> {
        declared_allowed(Self::open_tiff_unchecked(path))
    }

    /// [`LazyRaster::open_tiff`] with other decoding limits than the defaults.
    pub fn open_tiff_with_limits(path: &str, limits: TiffReadLimits) -> Result<Option<Self>> {
        declared_allowed(Self::open_tiff_using(path, || Ok(limits), false))
    }

    /// [`LazyRaster::open_tiff`] whatever the GeoTIFF declares: for [`LazyRaster::open`], which
    /// checks it before looking for a sidecar mask, and for terrio's own files, the copy of a GeoTIFF
    /// an update wrote, read back to refresh its overviews (`ops::update`).
    pub(crate) fn open_tiff_unchecked(path: &str) -> Result<Option<Self>> {
        Self::open_tiff_using(path, TiffReadLimits::from_config, false)
    }

    /// Opens a GeoTIFF with its `.ovr`, and the `.ovr`'s `.ovr.msk` unless `defer_ovr_mask` (for
    /// [`LazyRaster::open`], which looks for it after the base's `.msk`).
    fn open_tiff_using(path: &str, limits: impl FnOnce() -> Result<TiffReadLimits>, defer_ovr_mask: bool) -> Result<Option<Self>> {
        let loc = Location::parse(path);
        let resolve_file = || {
            let local = vfs::resolve(path)?;
            let file = local.path().to_path_buf();
            Ok::<_, Error>((
                Source::File(crate::vfs::NearSeek::with_capacity(
                    crate::geotiff::LOCAL_READ_BUFFER_BYTES,
                    crate::geotiff::FileCursor::new(std::fs::File::open(&file)?),
                )),
                Some(local),
                Some(file),
            ))
        };
        #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut backing_file = None;
        let (mut source, local, file) = match &loc {
            #[cfg(remote)]
            Location::Url(_) | Location::S3 { .. } => {
                let remote = loc.remote().ok_or_else(|| Error::InvalidArgument(format!("'{path}' is not remote")))?;
                (Source::Http(crate::http::RangeReader::open(&remote)?), None, None)
            }
            Location::Local(p) if !p.is_file() => return Ok(None),
            Location::Local(p) => (
                Source::File(crate::vfs::NearSeek::with_capacity(
                    crate::geotiff::LOCAL_READ_BUFFER_BYTES,
                    crate::geotiff::FileCursor::new(std::fs::File::open(p)?),
                )),
                None,
                Some(p.clone()),
            ),
            // A member of a zip archive, stored or seek-optimized: read in place, without
            // extracting the archive (remote archives by range requests).
            #[cfg(not(target_family = "wasm"))]
            Location::Zip { archive, inner: Some(inner) } => {
                if let Some(member) = crate::vsi::sozip::open_member(archive, inner.trim_start_matches('/'))? {
                    (Source::Zip(Box::new(member)), None, None)
                } else {
                    resolve_file()?
                }
            }
            // A `/vsisubfile/` byte range: read in place within `[offset, offset + length)`
            // without reading outside the slice or probing sidecars.
            #[cfg(not(target_family = "wasm"))]
            Location::Subfile { .. } => {
                let (base, offset, length) = loc.flatten_subfile()?;
                match base {
                    #[cfg(remote)]
                    Location::Url(_) | Location::S3 { .. } => {
                        let remote = base.remote().ok_or_else(|| Error::InvalidArgument(format!("'{path}' is not remote")))?;
                        (
                            Source::Http(crate::http::RangeReader::open_subfile(
                                &remote,
                                offset,
                                length,
                                crate::http::HttpOptions::from_env(),
                            )?),
                            None,
                            None,
                        )
                    }
                    #[cfg(not(target_family = "wasm"))]
                    Location::Local(p) => {
                        crate::vfs::check_local_not_invalid_vsi(p)?;
                        if !p.is_file() {
                            return Ok(None);
                        }
                        backing_file = Some(p.clone());
                        let cursor = crate::geotiff::FileCursor::new_subfile(std::fs::File::open(p)?, offset, length)?;
                        (Source::File(crate::vfs::NearSeek::with_capacity(crate::geotiff::LOCAL_READ_BUFFER_BYTES, cursor)), None, None)
                    }
                    _ => resolve_file()?,
                }
            }
            _ => resolve_file()?,
        };
        if !is_tiff(&mut source) {
            return Ok(None);
        }
        let limits = limits()?;
        // A TIFF is read by the GeoTIFF reader whatever its name: only if the GTiff driver is
        // allowed. `LazyRaster::open` judges a local file's content before; a remote one's, and a
        // TIFF opened here directly, are judged here, after the first request.
        crate::formats::check_driver_allowed("GTiff", path, crate::formats::Kind::Raster)?;
        let mut t = TiffRaster::new::<true>(source, local, limits)?;
        t.files.push(path.to_string());
        if let Location::Local(p) = &loc
            && Arc::make_mut(&mut t.tags).apply_sidecar_crs(p)
        {
            t.levels[0].has_color_table = !t.tags.color_table.is_empty();
            t.files.push(format!("{path}.aux.xml"));
        }
        t.tags.warn_unreadable(path);
        t.file = file;
        t.backing_file = backing_file;
        // `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` asks that nothing next to the file be read:
        // no `.ovr` either (see `LazyRaster::attach_managed_ovr`).
        if let Location::Local(p) = &loc
            && !crate::config::sidecars_disabled()
        {
            let mut ovr = p.as_os_str().to_owned();
            ovr.push(".ovr");
            t.attach_ovr(std::path::Path::new(&ovr), !defer_ovr_mask)?;
        }
        Ok(Some(Self {
            inner: Inner::Tiff(Box::new(t)),
            sidecar_mask: None,
            sidecar_ovr: None,
            asset_policy: crate::stac::AssetReadPolicy::current(),
        }))
    }

    /// Opens a GeoTIFF held in memory, reading only its headers now. Returns `None` when the bytes
    /// are not a TIFF. Refused when it declares more than `TERRIO_MAX_DECLARED_BYTES` or
    /// `TERRIO_MAX_BANDS` allow, as [`LazyRaster::open`] refuses it.
    pub fn from_tiff_bytes(bytes: Vec<u8>) -> Result<Option<Self>> {
        Self::from_tiff_shared_bytes(std::sync::Arc::new(bytes))
    }

    /// [`LazyRaster::from_tiff_bytes`] with other decoding limits than the defaults.
    pub fn from_tiff_bytes_with_limits(bytes: Vec<u8>, limits: TiffReadLimits) -> Result<Option<Self>> {
        declared_allowed(Self::from_tiff_shared_bytes_with_limits(std::sync::Arc::new(bytes), limits))
    }

    /// Opens GeoTIFF bytes shared by immutable readers without copying the file buffer, refused as
    /// [`LazyRaster::from_tiff_bytes`] is.
    pub fn from_tiff_shared_bytes(bytes: std::sync::Arc<Vec<u8>>) -> Result<Option<Self>> {
        declared_allowed(Self::from_tiff_shared_bytes_using(bytes, TiffReadLimits::from_config))
    }

    /// [`LazyRaster::from_tiff_bytes`] whatever the GeoTIFF declares, for terrio's own bytes: the
    /// GeoTIFF an update of bytes wrote, read back to refresh its overviews (`ops::update`).
    pub(crate) fn from_tiff_bytes_unchecked(bytes: Vec<u8>) -> Result<Option<Self>> {
        Self::from_tiff_shared_bytes_using(std::sync::Arc::new(bytes), TiffReadLimits::from_config)
    }

    fn from_tiff_shared_bytes_with_limits(bytes: std::sync::Arc<Vec<u8>>, limits: TiffReadLimits) -> Result<Option<Self>> {
        Self::from_tiff_shared_bytes_using(bytes, || Ok(limits))
    }

    fn from_tiff_shared_bytes_using(
        bytes: std::sync::Arc<Vec<u8>>,
        limits: impl FnOnce() -> Result<TiffReadLimits>,
    ) -> Result<Option<Self>> {
        let mut source = Source::Memory(std::io::Cursor::new(SharedBytes(bytes)));
        if !is_tiff(&mut source) {
            return Ok(None);
        }
        let limits = limits()?;
        // Opened as a GeoTIFF by its caller: only if the GTiff driver is allowed.
        crate::formats::check_driver_allowed("GTiff", "a GeoTIFF in memory", crate::formats::Kind::Raster)?;
        let t = TiffRaster::new::<true>(source, None, limits)?;
        t.tags.warn_unreadable("a GeoTIFF in memory");
        Ok(Some(Self {
            inner: Inner::Tiff(Box::new(t)),
            sidecar_mask: None,
            sidecar_ovr: None,
            asset_policy: crate::stac::AssetReadPolicy::current(),
        }))
    }

    /// Opens a remote GeoTIFF whose bytes the caller fetches (see [`crate::sparse`]), reading
    /// only its headers. Reads fail until the bytes they need are fetched, and are then run
    /// again. Returns `None` when the file is not a TIFF. Refused when it declares more than
    /// `TERRIO_MAX_DECLARED_BYTES` or `TERRIO_MAX_BANDS` allow, as [`LazyRaster::open`] refuses it.
    pub fn from_sparse(file: crate::sparse::SparseFile) -> Result<Option<Self>> {
        declared_allowed(Self::from_sparse_using::<true>(file, TiffReadLimits::from_config))
    }

    /// [`LazyRaster::from_sparse`] with the CRS reduced to the EPSG code the GeoKeys name: opening
    /// does not run the CRS engine. [`LazyRaster::crs`] still builds a spatial reference from that
    /// code through the engine, so only a build that opens GeoTIFFs this way, reads them with
    /// [`LazyRaster::read_geotiff_samples`] and asks for the CRS with [`LazyRaster::geotiff_epsg`]
    /// alone leaves the engine out (terrio-js/cog). A user-defined or vertical CRS is not read;
    /// [`LazyRaster::crs`] then has no CRS, or only the horizontal one.
    ///
    /// ```no_run
    /// use terrio::sparse::{SparseFile, read_with};
    /// use terrio::{LazyRaster, Window, WindowOptions};
    ///
    /// let bytes = std::fs::read("dem.tif")?; // the remote file, fetched by range in practice
    /// let file = SparseFile::new(bytes.len() as u64);
    /// let fetch = |offset: u64, len: u64| Ok(bytes[offset as usize..(offset + len) as usize].to_vec());
    /// let mut dem = read_with(&file, 64, fetch, || LazyRaster::from_sparse_epsg_only(file.clone()))?.expect("a TIFF");
    /// let epsg = dem.geotiff_epsg();
    /// let options = WindowOptions { bands: vec![1], overview: None };
    /// let pixels = read_with(&file, 64, fetch, || dem.read_geotiff_samples(Window::new(0, 0, 256, 256), &options))?;
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn from_sparse_epsg_only(file: crate::sparse::SparseFile) -> Result<Option<Self>> {
        declared_allowed(Self::from_sparse_using::<false>(file, TiffReadLimits::from_config))
    }

    /// Opens the array at `key` (`""` for the store's root: a group's single array) of a Zarr
    /// store whose objects the caller fetches (see [`crate::sparse::SparseObjects`]), named
    /// `name` in messages, read by window as a remote store is. A group requires consolidated
    /// metadata to discover its arrays; otherwise pass the array's key explicitly. Opening and
    /// reads fail until the objects they need are fetched, and are then run again. Refused when
    /// the array declares more than `TERRIO_MAX_DECLARED_BYTES` or `TERRIO_MAX_BANDS` allow.
    #[cfg(feature = "zarr")]
    pub fn from_zarr_objects(objects: std::sync::Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<Self> {
        crate::formats::check_driver_allowed("Zarr", "a Zarr store", crate::formats::Kind::Raster)?;
        let r = crate::drivers::zarr::open_objects(objects, name, key)?;
        crate::declared::check_lazy(&r)?;
        Ok(r)
    }

    /// [`LazyRaster::from_sparse`] with other decoding limits than the defaults.
    pub fn from_sparse_with_limits(file: crate::sparse::SparseFile, limits: TiffReadLimits) -> Result<Option<Self>> {
        declared_allowed(Self::from_sparse_using::<true>(file, || Ok(limits)))
    }

    fn from_sparse_using<const ENGINE: bool>(
        file: crate::sparse::SparseFile,
        limits: impl FnOnce() -> Result<TiffReadLimits>,
    ) -> Result<Option<Self>> {
        let mut source = Source::sparse(file);
        source.seek(SeekFrom::Start(0))?;
        let mut magic = [0u8; 4];
        source.read_exact(&mut magic)?;
        if !matches!(&magic, b"II*\0" | b"MM\0*" | b"II+\0" | b"MM\0+") {
            return Ok(None);
        }
        let limits = limits()?;
        // Opened as a GeoTIFF by its caller: only if the GTiff driver is allowed.
        crate::formats::check_driver_allowed("GTiff", "a remote GeoTIFF", crate::formats::Kind::Raster)?;
        source.seek(SeekFrom::Start(0))?;
        let t = TiffRaster::new::<ENGINE>(source, None, limits)?;
        t.tags.warn_unreadable("a remote GeoTIFF");
        Ok(Some(Self {
            inner: Inner::Tiff(Box::new(t)),
            sidecar_mask: None,
            sidecar_ovr: None,
            asset_policy: crate::stac::AssetReadPolicy::current(),
        }))
    }

    /// Opens an archive of image tiles (PMTiles or MBTiles) for reading by window, zoom levels
    /// as overviews. Refused when its full resolution declares more than
    /// `TERRIO_MAX_DECLARED_BYTES` or `TERRIO_MAX_BANDS` allow.
    #[cfg(feature = "tiles")]
    #[cfg_attr(docsrs, doc(cfg(feature = "tiles")))]
    pub fn from_tile_archive(archive: crate::tiles::TileArchive) -> Result<Self> {
        let r = Self::from_tiles(crate::tiles::raster::TileRaster::new(archive, None)?);
        crate::declared::check_lazy(&r)?;
        Ok(r)
    }

    /// The raster in memory, when it is not read on demand.
    pub fn dataset(&self) -> Option<&RasterDataset> {
        match &self.inner {
            Inner::Tiff(_) | Inner::Source(..) => None,
            Inner::Memory(ds) => Some(ds),
        }
    }

    /// The raster in memory, shared rather than copied, when it is not read on demand.
    pub fn shared_dataset(&self) -> Option<Arc<RasterDataset>> {
        if let Inner::Memory(ds) = &self.inner { Some(Arc::clone(ds)) } else { None }
    }

    /// The description and metadata of each band, including a GeoTIFF's `GDAL_METADATA` band
    /// items and color interpretations, as its driver's eager read reports them. Complex
    /// rasters have one entry per stored complex sample, shared by its real/imaginary components.
    pub fn band_metadata(&self) -> &[crate::BandMetadata] {
        match &self.inner {
            Inner::Memory(ds) | Inner::Source(ds, _) => &ds.band_metadata,
            Inner::Tiff(t) => &t.tags.band_properties,
        }
    }

    /// The nodata value of each band, when the bands declare different ones (GRIB); empty when
    /// every band has [`LazyRaster::nodata`]. [`LazyRaster::band_nodata`] gives one band's.
    pub fn band_nodata_values(&self) -> &[Option<f64>] {
        match &self.inner {
            Inner::Memory(ds) | Inner::Source(ds, _) => &ds.band_nodata,
            Inner::Tiff(_) => &[],
        }
    }

    /// Metadata domains other than the default one (see [`RasterDataset::metadata_domains`]).
    pub fn metadata_domains(&self) -> &[crate::dataset::MetadataDomain] {
        match &self.inner {
            Inner::Memory(ds) | Inner::Source(ds, _) => &ds.metadata_domains,
            Inner::Tiff(t) => &t.tags.metadata_domains,
        }
    }

    /// The color table of the first band (see [`RasterDataset::color_table`]): the same entries
    /// as [`LazyRaster::header`]'s `color_table`.
    pub fn color_table(&self) -> &[[u8; 4]] {
        match &self.inner {
            Inner::Memory(ds) | Inner::Source(ds, _) => &ds.color_table,
            Inner::Tiff(t) => &t.tags.color_table,
        }
    }

    /// Ground control points of the dataset (see [`RasterDataset::gcps`]).
    pub fn gcps(&self) -> &[crate::Gcp] {
        match &self.inner {
            Inner::Memory(ds) | Inner::Source(ds, _) => &ds.gcps,
            Inner::Tiff(t) => &t.tags.gcps,
        }
    }

    /// The color table of a one-based band, `(red, green, blue, alpha)` entries from index 0
    /// (see [`RasterDataset::band_color_table`]).
    pub fn band_color_table(&self, band: usize) -> &[[u8; 4]] {
        let count = if self.is_complex() { self.band_count() / 2 } else { self.band_count() };
        if band == 0 || band > count {
            return &[];
        }
        if band == 1 {
            return self.color_table();
        }
        self.band_metadata().get(band - 1).map_or(&[], |b| b.color_table.as_slice())
    }

    /// Category names of a one-based band, indexed from 0 (see
    /// [`RasterDataset::band_categories`]).
    pub fn band_categories(&self, band: usize) -> &[String] {
        let count = if self.is_complex() { self.band_count() / 2 } else { self.band_count() };
        if band == 0 || band > count {
            return &[];
        }
        self.band_metadata().get(band - 1).map_or(&[], |b| b.categories.as_slice())
    }

    /// The raster attribute table of a one-based band (see [`RasterDataset::band_rat`]).
    pub fn band_rat(&self, band: usize) -> Option<&crate::RasterAttributeTable> {
        let count = if self.is_complex() { self.band_count() / 2 } else { self.band_count() };
        if band == 0 || band > count {
            return None;
        }
        self.band_metadata().get(band - 1)?.rat.as_ref()
    }

    /// The RPCs of a GeoTIFF, as GDAL reads them: its `RPCCoefficientTag`, else (for a local
    /// file) a `_RPC.TXT` or `.RPB` sidecar. Also for GeoTIFFs in memory and sparse ones, which
    /// have the tag alone. `None` without RPCs, and for other formats.
    pub fn rpc(&self) -> Result<Option<crate::ops::rpc::Rpc>> {
        let Inner::Tiff(t) = &self.inner else { return Ok(None) };
        if let Some(tag) = &t.tags.rpc {
            return crate::ops::rpc::Rpc::from_tiff_tag(tag).map(Some);
        }
        t.sidecar_rpc()
    }

    /// The bytes its reader keeps between reads for later ones ([`WindowSource::retained_bytes`]).
    pub(crate) fn retained_bytes(&self) -> usize {
        match &self.inner {
            Inner::Source(_, source) => source.retained_bytes(),
            Inner::Tiff(_) | Inner::Memory(_) => 0,
        }
    }

    /// Gives back what [`LazyRaster::retained_bytes`] counts ([`WindowSource::release_retained`]).
    pub(crate) fn release_retained(&mut self) {
        if let Inner::Source(_, source) = &mut self.inner {
            source.release_retained();
        }
    }

    /// Whether a window read gives exactly the window of the whole raster's samples: a GeoTIFF's,
    /// one in memory, or a driver's that says so. Other drivers may compute each window on its own (a VRT that resamples
    /// pads each window by a fixed margin, as GDAL does), so a window can differ from the whole.
    pub(crate) fn windows_are_whole_slices(&self) -> bool {
        match &self.inner {
            Inner::Tiff(_) | Inner::Memory(_) => true,
            Inner::Source(_, source) => source.windows_are_whole_slices(),
        }
    }

    /// Whether it keeps the blocks it decodes for a part of ([`WindowSource::keeps_blocks`]).
    pub(crate) fn keeps_blocks(&self) -> bool {
        matches!(&self.inner, Inner::Source(_, source) if source.keeps_blocks())
    }

    /// Whether the pixels are read on demand (a GeoTIFF), rather than already in memory.
    pub fn is_lazy(&self) -> bool {
        matches!(self.inner, Inner::Tiff(_) | Inner::Source(..))
    }

    /// The width in pixels.
    pub fn width(&self) -> usize {
        match &self.inner {
            Inner::Tiff(t) => t.levels[0].width,
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.raster.cols,
        }
    }

    /// The height in pixels.
    pub fn height(&self) -> usize {
        match &self.inner {
            Inner::Tiff(t) => t.levels[0].height,
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.raster.rows,
        }
    }

    /// The number of bands.
    pub fn band_count(&self) -> usize {
        match &self.inner {
            Inner::Tiff(t) => t.bands,
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.raster.bands,
        }
    }

    /// The band (numbered from 1) that is the explicitly tagged alpha sample — the last band of a
    /// TIFF with an alpha extra sample, or of a two- or four-band PNG (GDAL's `GMF_ALPHA` band) —
    /// when the raster has one. Uses the already open reader, including remote and sparse TIFFs.
    pub fn alpha_band(&self) -> Option<usize> {
        match &self.inner {
            Inner::Tiff(t) => t.alpha,
            Inner::Memory(ds) | Inner::Source(ds, _) if ds.driver == RasterDriver::PNG && matches!(ds.raster.bands, 2 | 4) => {
                Some(ds.raster.bands)
            }
            Inner::Source(_, s) => s.alpha_band(),
            _ => None,
        }
    }

    /// The pixel data type: for complex bands, the type of their real and imaginary parts (see
    /// [`LazyRaster::is_complex`]).
    pub fn data_type(&self) -> DataType {
        match &self.inner {
            Inner::Tiff(t) => t.data_type,
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.raster.data_type,
        }
    }

    /// Whether the bands hold complex numbers, as GDAL's `CInt16`, `CInt32`, `CFloat32` and
    /// `CFloat64` bands (see [`RasterDataset::complex`]): each is two of the
    /// [`LazyRaster::band_count`] bands, its real parts then its imaginary parts.
    pub fn is_complex(&self) -> bool {
        match &self.inner {
            Inner::Tiff(t) => t.complex,
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.complex,
        }
    }

    /// Exact 64-bit integer nodata from native TIFF tags or PAM `<NoDataValue>` overrides.
    pub(crate) fn band_integer_nodata(&self, band: usize, overview: Option<usize>) -> Option<i128> {
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, overview)
            && let Some(&(_, idx)) = ovr.levels.get(i)
        {
            return ovr.reader.lock().ok()?.band_integer_nodata(band, idx);
        }
        let tiff = match &self.inner {
            Inner::Tiff(tiff) => tiff,
            // A shared handle asks the raster it shares.
            Inner::Source(ds, source) => {
                return source
                    .band_integer_nodata(band, overview)
                    .or_else(|| overview.is_none().then(|| ds.band_integer_nodata(band)).flatten());
            }
            Inner::Memory(ds) => return overview.is_none().then(|| ds.band_integer_nodata(band)).flatten(),
        };
        let tags = tiff.tags_at_level(overview.map_or(0, |i| i + 1));
        let raw = if tags.band_nodata.iter().any(|(b, _)| *b == band) {
            tags.band_integer_nodata.iter().find(|(b, _)| *b == band).map(|(_, v)| *v)
        } else {
            tags.integer_nodata
        };
        crate::dataset::exact_nodata_for_type(raw, self.level_band_nodata(&[band], overview)[0], self.band_data_type(band))
    }

    /// The declared type of one band (numbered from 1), when the source declares per-band types
    /// (heterogeneous bands); else the raster's [`LazyRaster::data_type`].
    pub fn band_data_type(&self, band: usize) -> DataType {
        match &self.inner {
            Inner::Source(_, source) => source.band_data_type(band).unwrap_or_else(|| self.data_type()),
            _ => self.data_type(),
        }
    }

    /// The bits of a sample as stored (a TIFF's `BitsPerSample`; for an in-memory raster its
    /// `IMAGE_STRUCTURE` `NBITS`, when narrower than the type); `None` when unknown.
    /// In-memory bands with different widths have no single stored width; their metadata
    /// remains available through [`LazyRaster::band_metadata_item`]. Samples may
    /// be read as a wider [`LazyRaster::data_type`], as GDAL reads them: Float16 (16 bits, read
    /// as Float32; GDAL's Float16) and unsigned samples of 1 to 7 or 9 to 31 bits (GDAL's
    /// `NBITS`).
    pub fn sample_bits(&self) -> Option<u16> {
        match &self.inner {
            Inner::Tiff(t) => Some(t.bits),
            Inner::Source(_, source) => source.level_sample_bits(None),
            Inner::Memory(ds) => {
                let bits = ds.band_sample_bits(0)?;
                (1..ds.raster.bands).all(|band| ds.band_sample_bits(band) == Some(bits)).then_some(bits)
            }
        }
    }

    /// The bits of a sample of a level (full resolution, or an overview) as stored: an external
    /// or internal overview's own BitsPerSample, rather than the base image's width.
    pub fn level_sample_bits(&self, overview: Option<usize>) -> Option<u16> {
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, overview) {
            return ovr.levels.get(i).and_then(|&(_, idx)| ovr.reader.lock().ok()?.level_sample_bits(idx));
        }
        match &self.inner {
            Inner::Tiff(t) => t.levels.get(overview.map_or(0, |i| i + 1)).map(|l| l.bits),
            Inner::Source(_, source) => source.level_sample_bits(overview),
            _ => self.sample_bits(),
        }
    }

    /// Native TIFF overview identity, including equal-sized levels (GDAL 3.13.3).
    /// Returns whether its IFD belongs to the external overview file and its original index.
    pub fn tiff_overview_ifd(&self, overview: usize) -> Option<(bool, usize)> {
        if let Some(ovr) = &self.sidecar_ovr {
            return ovr_level_ifd(&ovr.reader, ovr.levels.get(overview)?.1);
        }
        match &self.inner {
            Inner::Tiff(t) => t.levels.get(overview.checked_add(1)?).map(|level| (level.external.is_some(), level.ifd)),
            Inner::Source(_, source) => source.tiff_overview_ifd(overview),
            Inner::Memory(_) => None,
        }
    }

    /// A width preserving a copied level and all its descendants (GDAL 3.13.3).
    /// An unknown candidate width leaves inheritance disabled.
    pub fn copy_sample_bits(&self, overview: Option<usize>) -> Option<u16> {
        // A VRT derives overview dimensions from a source header. An unknown sample width
        // already disables inheritance, so there is no need to discover its overviews.
        let bits = self.level_sample_bits(overview)?;
        let count = self.overviews().len();
        let first = match overview {
            Some(index) if index < count => index + 1,
            Some(_) => return None,
            None => 0,
        };
        (first..count).try_fold(bits, |widest, level| self.level_sample_bits(Some(level)).map(|bits| widest.max(bits)))
    }

    /// Selects an inherited copy width for a selected level and its descendants (GDAL 3.13.3).
    /// Unknown stored widths or widths reaching the output container capacity omit NBITS.
    pub fn copy_sample_bits_for_output(&self, overview: Option<usize>, data_type: DataType, inherited: u16) -> Option<u16> {
        let capacity = match data_type {
            DataType::U8 => 8,
            DataType::U16 => 16,
            DataType::U32 => 32,
            _ => return None,
        };
        let width = inherited.max(self.copy_sample_bits(overview).unwrap_or(capacity));
        (width < capacity).then_some(width)
    }

    /// A width that can retain samples from every stored level an AUTO read can select.
    pub(crate) fn widest_sample_bits(&self) -> Option<u16> {
        self.copy_sample_bits(None)
    }

    /// The driver.
    pub fn driver(&self) -> RasterDriver {
        match &self.inner {
            Inner::Tiff(_) => RasterDriver::GTiff,
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.driver,
        }
    }

    /// The extent of the full-resolution image, from all four geotransform corners.
    pub fn extent(&self) -> Extent {
        Extent::from_geo_transform(&self.geo_transform(), self.width(), self.height())
    }

    /// The GDAL-style geotransform of the full-resolution image.
    pub fn geo_transform(&self) -> [f64; 6] {
        match &self.inner {
            Inner::Tiff(t) => t.geo_transform,
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.geo_transform(),
        }
    }

    /// Whether the file gives a geotransform, for a GeoTIFF: one without (no transformation
    /// matrix, or no tie point with a pixel scale) has [`LazyRaster::geo_transform`] `(0, 1, 0,
    /// height, 0, -1)`, which a georeferenced file can also have. `None` for other formats; use
    /// [`LazyRaster::has_geo_transform`] to ask across every format.
    pub fn geotiff_has_geo_transform(&self) -> Option<bool> {
        match &self.inner {
            Inner::Tiff(t) => Some(t.tags.corner_geo_transform().is_some()),
            Inner::Memory(_) | Inner::Source(..) => None,
        }
    }

    /// The EPSG code a GeoTIFF's CRS has, without resolving the CRS: after
    /// [`LazyRaster::from_sparse_epsg_only`], the code of ProjectedCSTypeGeoKey, or of
    /// GeographicTypeGeoKey in a geographic model; after other opens, the code the CRS was
    /// identified with, which a compound CRS does not have. `None` without one, and for other
    /// formats.
    pub fn geotiff_epsg(&self) -> Option<u32> {
        match &self.inner {
            Inner::Tiff(t) => t.tags.epsg,
            Inner::Memory(_) | Inner::Source(..) => None,
        }
    }

    /// Whether the file has a geotransform of its own: false for an unreferenced image (a GeoTIFF,
    /// PNG or JPEG without geo tags or a world file) or a GCP-only one, whose
    /// [`geo_transform`](Self::geo_transform) is the unit-pixel fallback. An in-memory or windowed
    /// dataset without an explicit [`geotransform_present`](Self::geotransform_present) flag always
    /// carries a pixel grid, so only a GCP-only one without an affine reports false.
    pub fn has_geo_transform(&self) -> bool {
        match &self.inner {
            Inner::Tiff(t) => t.tags.corner_geo_transform().is_some(),
            // The flag comes from `geotransform_present`, which asks a source rather than its header:
            // a pipeline view's header always holds its grid, referenced or not.
            Inner::Memory(ds) | Inner::Source(ds, _) => self.geotransform_present() && (ds.gcps.is_empty() || ds.affine.is_some()),
        }
    }

    /// Marks `options` for writing this raster to `path` without a geotransform when it has none
    /// (an unreferenced GeoTIFF or JPEG 2000 file): `GEOREFERENCED=NO` for a GeoTIFF, COG, JPEG
    /// 2000, PNG, JPEG or WebP output, unless the options give a geotransform or a
    /// `GEOREFERENCED` of their own. Written without a CRS either, such an output has no
    /// georeferencing at all: no tie point, GeoJP2 box or world file declaring the unit-pixel grid
    /// [`geo_transform`](Self::geo_transform) gives it.
    pub fn keep_unreferenced(&self, options: &mut crate::RasterWriteOptions, path: &str) {
        crate::drivers::common::keep_unreferenced(options, path, self.geotransform_present());
    }

    /// Assigns `srs` as the raster's CRS without reprojecting, as `gdal_translate -of VRT -a_srs`
    /// does (reference: GDAL 3.13.3). An unknown CRS removes it. Pixels are not read. Windows,
    /// overviews, [`LazyRaster::header`], [`LazyRaster::shared`] handles and writes report the
    /// assigned CRS; the source file is unchanged. Items that hold the text of a source's `.prj`
    /// (`pcraster_prj_text`, `grass_ascii_prj_text` and the like) are dropped: it is no longer the CRS.
    pub fn assign_crs(&mut self, srs: &SpatialRef) {
        let known = !srs.is_unknown();
        let info = if known { srs.to_crs_info() } else { crate::raster::CrsInfo::default() };
        let drop_text = |items: &mut Vec<(String, String)>| items.retain(|(k, _)| !k.ends_with("_prj_text"));
        match &mut self.inner {
            Inner::Tiff(t) => {
                let tags = Arc::make_mut(&mut t.tags);
                tags.epsg = info.epsg;
                tags.crs = known.then_some(info);
                drop_text(&mut tags.metadata);
            }
            Inner::Memory(ds) | Inner::Source(ds, _) => {
                let raster = &mut Arc::make_mut(ds).raster;
                raster.crs = info;
                drop_text(&mut raster.metadata);
            }
        }
    }

    /// Assigns band descriptions without reading pixels, as a VRT's `<Description>` does
    /// (`gdal raster edit --band-description` applied to a virtual copy; reference: GDAL 3.13.3).
    /// An empty name removes the band's description. Reads and writes report them; the source
    /// file is unchanged.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `descriptions` does not have one entry per band (per complex
    /// band for a complex raster).
    pub fn assign_band_descriptions(&mut self, descriptions: &[String]) -> Result<()> {
        // A complex band's real and imaginary parts share one description, as one GDAL band.
        let n = if self.is_complex() { self.band_count() / 2 } else { self.band_count() };
        if descriptions.len() != n {
            return Err(Error::InvalidArgument(format!("{} band descriptions for {n} bands", descriptions.len())));
        }
        let metadata = match &mut self.inner {
            Inner::Tiff(t) => &mut Arc::make_mut(&mut t.tags).band_properties,
            Inner::Memory(ds) | Inner::Source(ds, _) => &mut Arc::make_mut(ds).band_metadata,
        };
        // Clearing names on a raster without band metadata leaves it without any.
        if metadata.len() < n && descriptions.iter().any(|name| !name.is_empty()) {
            metadata.resize_with(n, Default::default);
        }
        for (band, name) in metadata.iter_mut().zip(descriptions) {
            band.description = (!name.is_empty()).then(|| name.clone());
        }
        Ok(())
    }

    /// The CRS.
    pub fn crs(&self) -> SpatialRef {
        match &self.inner {
            Inner::Tiff(t) => SpatialRef::from_raster_crs(&t.tags.crs_info()),
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.crs(),
        }
    }

    /// The nodata value, when the file declares one.
    pub fn nodata(&self) -> Option<f64> {
        match &self.inner {
            Inner::Tiff(t) => t.tags.band_nodata.iter().find(|(b, _)| *b == 1).map(|(_, v)| *v).or(t.tags.nodata),
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.nodata(),
        }
    }

    /// A band's nodata value (one-based), including per-band VRT/PAM metadata.
    pub fn band_nodata(&self, band: usize) -> Option<f64> {
        if band == 0 || band > self.band_count() {
            return None;
        }
        match &self.inner {
            Inner::Tiff(t) => t.tags.band_nodata.iter().find(|(b, _)| *b == band).map(|(_, v)| *v).or(t.tags.nodata),
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.band_nodata(band),
        }
    }

    /// The dataset's metadata items (for tile archives: the zoom level read and the archive's
    /// metadata).
    pub fn metadata(&self) -> Vec<(String, String)> {
        match &self.inner {
            Inner::Tiff(t) => t.tags.metadata.clone(),
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.raster.metadata.clone(),
        }
    }

    /// One dataset metadata item of a domain, as GDAL's `GetMetadataItem(key, domain)` returns it
    /// (GDAL 3.13.3): the default domain (`""`) holds the file's metadata items (for a GeoTIFF
    /// its `GDAL_METADATA` and `TIFFTAG_*` tags, so `STATISTICS_*` and `SOFTWARE` among them),
    /// `IMAGE_STRUCTURE` the storage ones (`COMPRESSION`, `INTERLEAVE`), `RPC` the rational
    /// polynomial coefficients (`HEIGHT_OFF`, `LINE_NUM_COEFF`, ...), and any other domain the
    /// driver reports. Keys and domains match case-insensitively; `None` when absent.
    pub fn metadata_item(&self, key: &str, domain: &str) -> Option<String> {
        if let Inner::Source(_, source) = &self.inner
            && let Some(value) = source.metadata_item(key, domain)
        {
            return Some(value);
        }
        match &self.inner {
            Inner::Tiff(t) => t.metadata_item(key, domain),
            Inner::Memory(ds) | Inner::Source(ds, _) => {
                if domain.is_empty() {
                    ds.raster.metadata.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.clone())
                } else {
                    ds.metadata_domains
                        .iter()
                        .find(|(band, d, _)| band.is_none() && d.eq_ignore_ascii_case(domain))
                        .and_then(|(_, _, items)| items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.clone()))
                }
            }
        }
    }

    /// One band metadata item of a domain, as GDAL's band `GetMetadataItem(key, domain)` returns
    /// it (GDAL 3.13.3; band numbered from 1): the default domain holds the band's items (for a
    /// GeoTIFF its `GDAL_METADATA` tag's band items), `IMAGE_STRUCTURE` the stored width `NBITS`
    /// when the samples are narrower than their unsigned type. `None` for an out-of-range band or
    /// an absent item.
    pub fn band_metadata_item(&self, band: usize, key: &str, domain: &str) -> Option<String> {
        if band == 0 || band > self.band_count() {
            return None;
        }
        if let Inner::Source(_, source) = &self.inner
            && let Some(value) = source.band_metadata_item(band, key, domain)
        {
            return Some(value);
        }
        let index = if self.is_complex() { (band - 1) / 2 } else { band - 1 };
        match &self.inner {
            Inner::Tiff(t) => t.band_metadata_item(band, key, domain),
            Inner::Memory(ds) | Inner::Source(ds, _) => {
                if domain.is_empty() {
                    ds.band_metadata
                        .get(index)
                        .and_then(|b| b.items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.clone()))
                } else {
                    ds.metadata_domains
                        .iter()
                        .find(|(b, d, _)| *b == Some(index) && d.eq_ignore_ascii_case(domain))
                        .and_then(|(_, _, items)| items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.clone()))
                }
            }
        }
    }

    /// The subdatasets declared in this raster's metadata, without opening the source again.
    /// Uses the same listing rules as `info` (reference GDAL 3.13.3). Driver-specific
    /// container listings such as GeoPackage tables still require `info_path`.
    pub fn subdatasets(&self) -> Vec<crate::info::Subdataset> {
        crate::info::subdatasets_from_metadata(&self.metadata())
    }

    /// The sizes `(width, height)` of the overviews, largest first.
    /// Returns an empty list when the retained asset-read policy refuses access.
    pub fn overviews(&self) -> Vec<(usize, usize)> {
        let Ok(_scope) = self.enter_asset_read() else { return Vec::new() };
        if let Some(ovr) = &self.sidecar_ovr {
            return ovr.levels.iter().map(|&(size, _)| size).collect();
        }
        match &self.inner {
            Inner::Tiff(t) => t.levels[1..].iter().map(|l| (l.width, l.height)).collect(),
            Inner::Memory(_) => Vec::new(),
            Inner::Source(_, s) => s.overviews(),
        }
    }

    /// Whether a non-TIFF raster has an external `.ovr` sidecar attached.
    pub(crate) fn has_sidecar_ovr(&self) -> bool {
        self.sidecar_ovr.is_some() || matches!(&self.inner, Inner::Source(_, s) if s.has_sidecar_ovr())
    }

    /// Whether a non-TIFF raster's overviews are an external `.ovr`'s: one attached as a sidecar,
    /// or one its driver attaches itself (an Imagine file's `.ovr`, which reads otherwise take as
    /// the file's own overviews).
    pub(crate) fn overviews_are_ovr(&self) -> bool {
        self.sidecar_ovr.is_some() || matches!(&self.inner, Inner::Source(_, s) if s.overviews_are_ovr())
    }

    /// The tile (or strip) size `(width, height)` of the full-resolution image, when it is read on
    /// demand (for JPEG 2000, the block size GDAL gives it).
    pub fn block_size(&self) -> Option<(usize, usize)> {
        match &self.inner {
            Inner::Tiff(t) => Some(t.levels[0].block),
            Inner::Memory(_) => None,
            Inner::Source(_, s) => s.block_size(),
        }
    }

    /// A conservative decoded-byte estimate of the chunks at one native block position for a
    /// group of at most `group_bands` bands. Planar storage scales with the group's planes;
    /// pixel-interleaved storage decodes every sample of the position whatever bands are read.
    /// Zero means the source has no native TIFF chunks.
    pub(crate) fn decoded_block_bytes(&self, block: (usize, usize), group_bands: usize) -> u64 {
        let Inner::Tiff(t) = &self.inner else { return 0 };
        let parts = if t.complex { 2 } else { 1 };
        let planes = if t.planar { if t.cmyk { 4 } else { group_bands.max(1) } } else { t.samples };
        (block.0 as u64)
            .saturating_mul(block.1 as u64)
            .saturating_mul(planes.saturating_mul(parts) as u64)
            .saturating_mul(t.data_type.size_bytes() as u64)
    }

    /// Whether one native block of the bands a group reads stays within the TIFF chunk limit.
    /// Non-TIFF sources have no TIFF chunk limit and answer true.
    pub(crate) fn native_blocks_within_read_limit(&self, group_bands: usize) -> bool {
        let Inner::Tiff(t) = &self.inner else { return true };
        self.decoded_block_bytes(t.levels[0].block, group_bands) <= t.limits.chunk_bytes as u64
    }

    /// The approximate minimum and maximum of a band's valid pixels, as GDAL's
    /// `ComputeRasterMinMax(bApproxOK=TRUE)` computes them: first the range stored with the
    /// dataset, which it reads with `GetMinimum()`/`GetMaximum()` (PAM or format metadata, no
    /// pixels read), else the pixels of the overview GDAL samples (`GetRasterSampleOverview(2500)`),
    /// else one block in every `nSampleRate`. Only that metadata, that overview or those blocks
    /// are read: a large raster is never in memory whole. Valid pixels are those that are not
    /// nodata or NaN and, where GDAL reads the band's `GetMaskBand()` (a per-dataset mask of the
    /// level read; see `gdal_min_max_reads_mask` for which bands), those the mask marks valid. `band`
    /// is numbered from 1, over components, two per complex band, as in `band_count()`. `None`
    /// when the band has no valid pixel. Reference: GDAL 3.13.3; the mask fixtures were compared
    /// with GDAL 3.12.1, whose mask rule matches the 3.13.3 source.
    pub fn approx_min_max(&mut self, band: usize) -> Result<Option<(f64, f64)>> {
        let (w, h, bands) = (self.width(), self.height(), self.band_count());
        if band == 0 || band > bands {
            return Err(Error::InvalidArgument(format!("unable to fetch band #{band}")));
        }
        // The range stored with a GeoTIFF, which `ComputeRasterMinMax` finds through
        // `GetMinimum()`/`GetMaximum()` (`STATISTICS_MINIMUM`/`MAXIMUM` metadata): the `.aux.xml`
        // sidecar of a local file, then the `GDAL_METADATA` of the open reader (local or remote).
        // Only a GeoTIFF owns its sidecars: a VRT's or catalog's file list names its sources,
        // whose stored statistics are not this raster's. A complex raster's statistics are stored
        // per complex band, not per component, so they are not looked up for a component.
        let stored = match &self.inner {
            Inner::Tiff(t) if !t.complex => t
                .files
                .first()
                .filter(|p| !crate::config::sidecars_disabled() && std::path::Path::new(p).is_file())
                .and_then(|p| crate::ops::dem::pam_statistics(p, band))
                .or_else(|| crate::histogram::tag_range(&t.tags, band)),
            _ => None,
        };
        if let Some(range) = stored {
            return Ok(Some(range));
        }
        let t = self.data_type();
        // Windows are read at most `SAMPLE_TILE` square and their ranges folded, so a large
        // overview or a source without a block size is never read in one window.
        const SAMPLE_TILE: usize = 512;
        let fold = |acc: Option<(f64, f64)>, m: Option<(f64, f64)>| match (acc, m) {
            (Some((lo, hi)), Some((lo2, hi2))) => Some((lo.min(lo2), hi.max(hi2))),
            (a, b) => a.or(b),
        };
        // GDAL picks the mask rule from the band's own type, which a source may declare per band.
        let band_type = self.band_data_type(band);
        let reads_mask = |nodata: Option<f64>| gdal_min_max_reads_mask(nodata, band_type);
        let masked_min_max = |values: Vec<f64>, mask: Option<Vec<u8>>, nodata: Option<f64>| -> Result<Option<(f64, f64)>> {
            Ok(match mask {
                Some(mask) if mask.len() != values.len() => {
                    return Err(Error::InvalidData(format!("mask window of {} pixels for {} pixel values", mask.len(), values.len())));
                }
                Some(mask) => crate::histogram::min_max(values.into_iter().zip(mask).filter(|(_, m)| *m != 0).map(|(v, _)| v), nodata, t),
                None => crate::histogram::min_max(values.into_iter(), nodata, t),
            })
        };
        // The smallest overview of more than 2500 pixels, when there is one: all of its pixels,
        // filtered with the overview level's own nodata.
        let overviews = self.overviews();
        if let Some(i) = crate::histogram::sample_overview(w, h, &overviews) {
            let (ow, oh) = overviews[i];
            let options = WindowOptions { bands: vec![band], overview: Some(i) };
            let level_masked = self.level_has_own_mask(i);
            let mut acc = None;
            for y in (0..oh).step_by(SAMPLE_TILE) {
                for x in (0..ow).step_by(SAMPLE_TILE) {
                    let window = Window::new(x, y, SAMPLE_TILE.min(ow - x), SAMPLE_TILE.min(oh - y));
                    let read = self.read_window(window, &options)?;
                    let nodata = read.band_nodata(1);
                    // The overview band's own mask (`GetMaskBand()` of GDAL's overview band), not
                    // the full-resolution one: an overview without a mask is all valid.
                    let mask = if level_masked && reads_mask(nodata) { self.read_level_mask(window, Some(i))? } else { None };
                    acc = fold(acc, masked_min_max(crate::ops::band_f64(&read.raster, 0), mask, nodata)?);
                }
            }
            return Ok(acc);
        }
        // One block in every `nSampleRate`: only those blocks are read. The block size is the
        // raster's own when it is read on demand, else the driver's. A source without a block
        // size is sampled in `SAMPLE_TILE` tiles, so a large remote raster is never read whole;
        // a raster held in memory is one block of the whole image.
        let block = match self.block_size() {
            Some(block) => block,
            None => match &self.inner {
                Inner::Memory(ds) => crate::histogram::driver_block(ds).unwrap_or((w, h)),
                Inner::Source(ds, _) => crate::histogram::driver_block(ds).unwrap_or((w.min(SAMPLE_TILE), h.min(SAMPLE_TILE))),
                Inner::Tiff(_) => (w, h),
            },
        };
        let nodata = self.band_nodata(band);
        let masked = self.has_mask() && reads_mask(nodata);
        let mut acc: Option<(f64, f64)> = None;
        for (x, y, bw, bh) in crate::histogram::sampled_blocks(w, h, block) {
            let options = WindowOptions { bands: vec![band], overview: None };
            let window = Window::new(x, y, bw, bh);
            let read = self.read_window(window, &options)?;
            let mask = if masked { self.read_mask(window, None)? } else { None };
            acc = fold(acc, masked_min_max(crate::ops::band_f64(&read.raster, 0), mask, nodata)?);
        }
        Ok(acc)
    }

    /// A TIFF tile or strip's `(file offset, byte count)` from its cached chunk tables.
    /// Bands are numbered from 1 over components, two per complex band, as in
    /// `band_count()`. Block coordinates and overview indices are numbered from 0.
    /// Returns `None` for other formats or an absent band, block or overview.
    /// External overview offsets refer to the overview file. No pixels are decoded.
    /// Reference: GDAL 3.12.1's TIFF `BLOCK_OFFSET_x_y` / `BLOCK_SIZE_x_y` items.
    pub fn tiff_block_range(&mut self, band: usize, x: usize, y: usize, overview: Option<usize>) -> Result<Option<(u64, u64)>> {
        let _scope = self.enter_asset_read()?;
        if band == 0 || band > self.band_count() {
            return Ok(None);
        }
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, overview) {
            return match ovr.levels.get(i).copied() {
                Some((_, idx)) => ovr.lock()?.tiff_block_range(band, x, y, idx),
                None => Ok(None),
            };
        }
        match &mut self.inner {
            Inner::Tiff(t) => match overview.map_or(Some(0), |i| i.checked_add(1)) {
                Some(level) => t.block_range(band, x, y, level),
                None => Ok(None),
            },
            Inner::Source(_, source) => source.tiff_block_range(band, x, y, overview),
            Inner::Memory(_) => Ok(None),
        }
    }

    /// The rows strips of the full-resolution image are best made of (a multiple of), so that each
    /// block of the files it reads is read once: a GeoTIFF's block height, or a VRT's sources'.
    pub(crate) fn row_alignment(&mut self) -> Option<usize> {
        let _scope = self.enter_asset_read().ok()?;
        match &mut self.inner {
            Inner::Tiff(t) => Some(t.levels[0].block.1),
            Inner::Memory(_) => None,
            Inner::Source(_, s) => s.row_alignment(),
        }
    }

    /// [`WindowSource::block_alignment`], or the size of a GeoTIFF's tiles: not of its strips, which
    /// are as wide as the image and may be read by rows when they are over the decoder's limit.
    pub(crate) fn block_alignment(&mut self) -> Option<(usize, usize)> {
        let _scope = self.enter_asset_read().ok()?;
        match &mut self.inner {
            Inner::Tiff(t) => t.levels[0].tiled.then_some(t.levels[0].block),
            Inner::Memory(_) => None,
            Inner::Source(_, s) => s.block_alignment(),
        }
    }

    /// The geotransform of an overview (or of the full-resolution image for `None`).
    pub fn level_geo_transform(&self, overview: Option<usize>) -> Result<[f64; 6]> {
        let (w, h) = self.level_size(overview)?;
        if let Some(gt) = overview.and_then(|i| self.source_overview_geo_transform(i)) {
            return Ok(gt);
        }
        let gt = self.geo_transform();
        let (sx, sy) = (self.width() as f64 / w as f64, self.height() as f64 / h as f64);
        Ok([gt[0], gt[1] * sx, gt[2] * sy, gt[3], gt[4] * sx, gt[5] * sy])
    }

    /// The geotransform the source places an overview at itself
    /// ([`WindowSource::overview_geo_transform`]): none for GeoTIFFs, rasters in memory and
    /// overviews of an external `.ovr`.
    pub(crate) fn source_overview_geo_transform(&self, overview: usize) -> Option<[f64; 6]> {
        match (&self.inner, &self.sidecar_ovr) {
            (Inner::Source(_, s), None) => s.overview_geo_transform(overview),
            _ => None,
        }
    }

    /// The geotransform of a window's top-left pixel at an overview (or at full resolution for
    /// `None`): the level's geotransform with its origin moved to the window's `(x, y)`, which is
    /// in that level's pixels. Errors when the window is empty or outside the level.
    pub fn window_geo_transform(&self, window: Window, overview: Option<usize>) -> Result<[f64; 6]> {
        let gt = self.level_geo_transform(overview)?;
        let (lw, lh) = self.level_size(overview)?;
        window.check(lw, lh)?;
        let (x, y) = (window.x as f64, window.y as f64);
        Ok([gt[0] + x * gt[1] + y * gt[2], gt[1], gt[2], gt[3] + x * gt[4] + y * gt[5], gt[4], gt[5]])
    }

    /// Where overview `to` is, in its pixels, of a pixel position of level `from` (`None` for full
    /// resolution), when the source places `to` or `from` apart from the full resolution's
    /// transform scaled to its size (a GeoZarr multiscales level's own `spatial:transform`, see
    /// [`placed_apart`]): `[ax, bx, ay, by]`, a column `c` of `from` being column `ax * c + bx` of
    /// `to` and a row `r` row `ay * r + by`, through ground coordinates. `None` when the scaled
    /// transform places both, whose pixels are mapped by the ratio of the levels' sizes, and for
    /// rotated grids, whose axes are not mapped one by one.
    pub(crate) fn placed_level_pixel_map(&self, from: Option<usize>, to: usize) -> Option<[f64; 4]> {
        let apart = |level: Option<usize>| level.is_some_and(|i| self.placed_overview_geo_transform(i).is_some());
        if !apart(Some(to)) && !apart(from) {
            return None;
        }
        let placed = self.level_geo_transform(Some(to)).ok()?;
        let f = self.level_geo_transform(from).ok()?;
        if [f[2], f[4], placed[2], placed[4]].iter().any(|r| *r != 0.0) {
            return None;
        }
        Some([f[1] / placed[1], (f[0] - placed[0]) / placed[1], f[5] / placed[5], (f[3] - placed[3]) / placed[5]])
    }

    /// The geotransform of an overview the source places apart from the full resolution's
    /// transform scaled to its size ([`placed_apart`]); `None` for a level the scaled transform
    /// places, to within rounding, and for rotated grids.
    pub(crate) fn placed_overview_geo_transform(&self, overview: usize) -> Option<[f64; 6]> {
        let placed = self.source_overview_geo_transform(overview)?;
        let (w, h) = self.level_size(Some(overview)).ok()?;
        let gt = self.geo_transform();
        let (sx, sy) = (self.width() as f64 / w as f64, self.height() as f64 / h as f64);
        let scaled = [gt[0], gt[1] * sx, gt[2] * sy, gt[3], gt[4] * sx, gt[5] * sy];
        placed_apart(&placed, &scaled).then_some(placed)
    }

    pub(crate) fn level_size(&self, overview: Option<usize>) -> Result<(usize, usize)> {
        match overview {
            None => Ok((self.width(), self.height())),
            Some(i) => {
                self.overviews().get(i).copied().ok_or_else(|| {
                    Error::InvalidArgument(format!("no overview {i}: the raster has {} overview(s)", self.overviews().len()))
                })
            }
        }
    }

    /// The raster's metadata (size, bands, data type, georeferencing, CRS, nodata) as a dataset
    /// without pixels: its data buffer is empty. For operations that only need the metadata, such
    /// as building a VRT. Dataset items describe the complete source and remain valid here.
    pub fn header(&self) -> RasterDataset {
        if let Inner::Memory(ds) | Inner::Source(ds, _) = &self.inner {
            let r = &ds.raster;
            let raster = crate::raster::Raster {
                cols: r.cols,
                rows: r.rows,
                bands: r.bands,
                x_min: r.x_min,
                y_min: r.y_min,
                cell_size_x: r.cell_size_x,
                cell_size_y: r.cell_size_y,
                nodata: r.nodata,
                data_type: r.data_type,
                crs: r.crs.clone(),
                metadata: r.metadata.clone(),
                data: crate::raster::RasterData::new_filled(r.data_type, 0, 0.0),
            };
            // Spell out dataset fields too: additions to Raster or RasterDataset
            // must be handled here, and cannot silently disappear from headers.
            return RasterDataset {
                raster,
                driver: ds.driver,
                has_nodata: ds.has_nodata,
                band_nodata: ds.band_nodata.clone(),
                integer_nodata: ds.integer_nodata,
                band_integer_nodata: ds.band_integer_nodata.clone(),
                band_metadata: ds.band_metadata.clone(),
                gcps: ds.gcps.clone(),
                affine: ds.affine,
                geotransform_present: Some(self.geotransform_present()),
                complex: ds.complex,
                geolocation: ds.geolocation.clone(),
                metadata_domains: ds.metadata_domains.clone(),
                color_table: ds.color_table.clone(),
            };
        }
        let raster = crate::raster::Raster {
            cols: self.width(),
            rows: self.height(),
            bands: self.band_count(),
            x_min: 0.0,
            y_min: 0.0,
            cell_size_x: 1.0,
            cell_size_y: 1.0,
            nodata: self.nodata().unwrap_or(-9999.0),
            data_type: self.data_type(),
            crs: self.crs().to_crs_info(),
            metadata: self.metadata(),
            data: crate::raster::RasterData::new_filled(self.data_type(), 0, 0.0),
        };
        let mut ds = RasterDataset::with_driver(raster, self.driver(), self.nodata().is_some());
        ds.complex = self.is_complex();
        if let Some(bits) = self.sample_bits() {
            ds.set_sample_bits(bits);
        }
        ds.band_nodata = (1..=self.band_count()).map(|b| self.band_nodata(b)).collect();
        let first_nodata = ds.band_nodata.first().copied().flatten();
        ds.has_nodata = first_nodata.is_some();
        ds.raster.nodata = first_nodata.unwrap_or(-9999.);
        self.apply_integer_nodata(&mut ds, &(1..=self.band_count()).collect::<Vec<_>>(), None);
        ds.set_geo_transform(self.geo_transform());
        ds.geotransform_present = Some(self.geotransform_present());
        if let Inner::Tiff(t) = &self.inner {
            ds.band_metadata = t.tags.band_properties.clone();
            ds.metadata_domains.extend(t.tags.metadata_domains.iter().cloned());
            ds.color_table = t.tags.color_table.clone();
            ds.gcps = t.tags.gcps.clone();
        }
        ds
    }

    /// Header metadata matching [`Self::read`] without allocating pixel buffers.
    pub(crate) fn whole_read_header(&self) -> RasterDataset {
        let mut ds = self.header();
        let all_bands: Vec<usize> = (1..=self.band_count()).collect();
        match &self.inner {
            Inner::Tiff(t) => {
                ds.raster.crs = t.tags.crs_info();
                ds.metadata_domains = crate::dataset::selected_nbits(self.metadata_domains(), &all_bands);
            }
            Inner::Source(header, source) => {
                if !source.whole_read_keeps_metadata() && !matches!(header.driver, RasterDriver::GTiff | RasterDriver::Cog) {
                    ds.raster.metadata.retain(|(k, _)| k == "AREA_OR_POINT");
                }
                ds.metadata_domains = if header.driver == RasterDriver::VRT {
                    header.metadata_domains.clone()
                } else {
                    let mut domains = crate::dataset::selected_nbits(self.metadata_domains(), &all_bands);
                    if header.driver == RasterDriver::JP2 {
                        let named = header.metadata_domains.iter().filter(|(_, name, _)| !name.eq_ignore_ascii_case("IMAGE_STRUCTURE"));
                        domains.extend(named.cloned());
                    }
                    domains
                };
                ds.geolocation = None;
            }
            Inner::Memory(_) => {
                ds.metadata_domains = crate::dataset::selected_nbits(self.metadata_domains(), &all_bands);
                ds.geolocation = None;
            }
        }
        if let Some(bits) = self.level_sample_bits(None) {
            ds.set_sample_bits(bits);
        }
        ds
    }

    /// Reads the whole full-resolution image. An image that the process cannot hold (more than
    /// [`crate::usable_memory`]) is refused with [`Error::ResourceLimit`] before it is allocated,
    /// as any of its windows is.
    pub fn read(&mut self) -> Result<RasterDataset> {
        let window = Window::full(self.width(), self.height());
        let mut ds = self.read_window(window, &WindowOptions::default())?;
        // The whole image of a GeoTIFF, of a raster in memory or of a source read whole, with its
        // dataset's metadata items (which a window leaves out), as its driver reads it eagerly.
        // The metadata domains a VRT declares describe the whole image too, as GDAL reports them,
        // as do the named domains of a JPEG 2000 file and of its bands, from its GDAL metadata
        // box and its `.aux.xml` sidecar, as its eager read gives them (but `IMAGE_STRUCTURE`, which describes
        // how the image read is stored). Domains go by driver rather than by
        // `whole_read_keeps_metadata`, which most sources set without their eager reads giving the
        // header's domains.
        if let Inner::Tiff(_) | Inner::Memory(_) = &self.inner {
            ds.raster.metadata = self.metadata();
        }
        if let Inner::Source(header, source) = &self.inner {
            if source.whole_read_keeps_metadata() || matches!(header.driver, RasterDriver::GTiff | RasterDriver::Cog) {
                ds.raster.metadata = header.raster.metadata.clone();
            }
            if header.driver == RasterDriver::VRT {
                ds.metadata_domains = header.metadata_domains.clone();
            } else if header.driver == RasterDriver::JP2 {
                // The header's `IMAGE_STRUCTURE` is the codestream's (reversibility, NBITS), which
                // the decoded image read does not carry; the box's own is already dropped on read.
                let named = header.metadata_domains.iter().filter(|(_, name, _)| !name.eq_ignore_ascii_case("IMAGE_STRUCTURE"));
                ds.metadata_domains.extend(named.cloned());
            }
        }
        Ok(ds)
    }

    fn keeps_whole_write(&self) -> bool {
        matches!(&self.inner, Inner::Source(_, s) if s.keeps_whole_write())
    }

    /// Whether [`LazyRaster::write`] can stream `self` to a tile archive (`PMTiles` or `MBTiles`)
    /// at `path` without reading the whole raster into memory first.
    pub fn can_stream_tile_archive(&self, path: &str, options: &crate::RasterWriteOptions) -> bool {
        let driver = options.driver.or_else(|| RasterDriver::for_extension(path));
        self.dataset().is_none()
            && !self.keeps_whole_write()
            && matches!(driver, Some(RasterDriver::PMTiles | RasterDriver::MBTiles))
            && self.input_paths().is_ok_and(|inputs| !crate::ops::strips::overwrites(path, &inputs))
    }

    /// Writes the full-resolution image to `path`, as [`crate::write_raster_dataset`] writes the
    /// raster [`LazyRaster::read`] reads. A GeoTIFF or JPEG 2000 file read in place, or a VRT of
    /// such files copied or picked by nearest neighbour, written as a GeoTIFF or a COG (in a
    /// compression terrio's own writer encodes) is read and written a strip of rows at a time,
    /// so that it is never held whole; a Zarr store of a raster without a mask is written as
    /// [`crate::ops::translate::translate_lazy_to_file`] writes a copy (by strips when the raster
    /// reads by window, its `OVERVIEW_LEVELS` each from the level above); a PMTiles or MBTiles
    /// archive is built a tile row at a time (and a raster already on its zoom level's Web
    /// Mercator pixel grid read a strip at a time); other rasters are read whole, then written.
    ///
    /// ```no_run
    /// use terrio::RasterWriteOptions;
    ///
    /// let mut r = terrio::open_raster_lazy("big.tif")?;
    /// let options = RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::Cog), ..Default::default() };
    /// r.write("big_cog.tif", &options)?;
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn write(&mut self, path: &str, options: &crate::RasterWriteOptions) -> Result<()> {
        // A COG's writer compresses with a thread's buffers each: under a memory limit, with as
        // many threads as the limit holds (the file is the same, written more slowly).
        let cog = options.driver.or_else(|| RasterDriver::for_extension(path)) == Some(RasterDriver::Cog);
        if cog { crate::ops::strips::with_memory_threads(|| self.write_to(path, options)) } else { self.write_to(path, options) }
    }

    fn write_to(&mut self, path: &str, options: &crate::RasterWriteOptions) -> Result<()> {
        let context = crate::stac::AssetReadContext::capture(self.asset_policy.clone());
        context.check()?;
        let driver = options.driver.or_else(|| RasterDriver::for_extension(path));
        self.refuse_masked_tile_archive(driver, options)?;
        if let Some(d) = driver.filter(|d| !matches!(d, RasterDriver::GTiff | RasterDriver::Cog)) {
            options.check_written_by_tiff_writer(d)?;
        }
        let source_mask = options.mask.is_none() && self.has_mask() && matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog));
        // A Zarr store is written as `translate` writes a copy: a strip of rows at a time, then
        // each of its `OVERVIEW_LEVELS` from the level above, when the source is read by window
        // (else, and for a masked source, the copy is written whole, as here). A 64-bit integer source is
        // written whole too: its samples are stored as they are, where `translate` passes them through f64.
        #[cfg(feature = "zarr")]
        if driver == Some(RasterDriver::Zarr)
            && self.reads_by_window()
            && options.mask.is_none()
            && !self.has_mask()
            && !matches!(self.data_type(), crate::raster::DataType::U64 | crate::raster::DataType::I64)
        {
            let copy = crate::ops::translate::TranslateOptions::default();
            return crate::ops::translate::translate_lazy_to_file(
                self,
                &copy,
                crate::ops::overview::OverviewSelection::None,
                path,
                options,
            );
        }
        // Tile archives are built a tile row at a time (see `crate::tiles`). A source that cannot
        // list the files it reads, or an output replacing one of them, is read whole, as before.
        #[cfg(all(feature = "tiles", not(target_family = "wasm")))]
        if let Some(driver @ (RasterDriver::PMTiles | RasterDriver::MBTiles)) = options.driver.or_else(|| RasterDriver::for_extension(path))
            && self.input_paths().is_ok_and(|inputs| !crate::ops::strips::overwrites(path, &inputs))
        {
            if self.keeps_whole_write() {
                // Materialize opted-out sources (netCDF/HDF5) once so the decoder is never read by
                // strip, then feed the in-memory raster into the archive writer so aligned Web
                // Mercator grids still copy tile rows instead of allocating a whole-image f64 warp.
                let mut materialized = Self::from(self.read()?);
                return crate::tiles::write_raster_lazy(&mut materialized, path, driver, options);
            }
            return crate::tiles::write_raster_lazy(self, path, driver, options);
        }
        let mut with_block;
        let options = if options.source_block_size.is_none() && self.block_size().is_some() {
            with_block = options.clone();
            with_block.source_block_size = self.block_size();
            &with_block
        } else {
            options
        };
        let mut keep_mask;
        let options = {
            keep_mask = options.clone();
            self.keep_source_mask(&mut keep_mask, path);
            if keep_mask.keep_mask_sidecar != options.keep_mask_sidecar { &keep_mask } else { options }
        };
        // A COG written from a GeoTIFF with overviews copies them, as GDAL's COG driver does.
        let copy = self.overviews_to_copy(path, options)?;
        let with_auto;
        let options = match &copy {
            Some(copy) => {
                with_auto = copy.options(options);
                &with_auto
            }
            None => options,
        };
        let (width, height, bands) = (self.width(), self.height(), self.band_count());
        // Overviews copied by a write of the raster read whole, from the file (which the output does
        // not replace: see `copy_decision`).
        if let Some(source) = copy.as_ref().and_then(|c| c.whole_source.clone()) {
            let mut options = options.clone();
            options.creation_options.push(("@COPY_SRC_OVERVIEWS".into(), source));
            self.prepare_output_mask(path, &mut options, Window::full(width, height), None)?;
            let whole = self.read()?;
            let mut whole = self.copy_header(whole);
            // The dataset's metadata items, which a window read leaves out (the rows written
            // below carry them in the header).
            if let Inner::Tiff(t) = &self.inner {
                whole.raster.metadata = t.tags.metadata.clone();
            }
            return crate::write_raster_dataset(&whole, path, &options);
        }
        let value_size = self.data_type().size_bytes();
        let block = crate::ops::strips::bounded_alignment(width, bands, value_size, self.row_alignment());
        if let Inner::Source(ds, s) = &self.inner
            && !s.keeps_whole_write()
            && let Some(s) = s.streamed()
            && !source_mask
            && !crate::ops::strips::overwrites(path, &s.checked_inputs()?)
        {
            // Strips of a row of blocks, several read at once: blocks slow to decode overlap the
            // next strips' blocks rather than keep the other threads waiting.
            let rows = crate::ops::strips::small_strip_rows(width, bands, value_size, block);
            let all: Vec<usize> = (1..=bands).collect();
            let mut out = crate::ops::strips::StripWriter::create(ds, path, options)?;
            crate::ops::strips::read_ahead(
                height.div_ceil(rows),
                |i| {
                    let y = i * rows;
                    let h = rows.min(height - y);
                    let _scope = context.enter()?;
                    Ok((s.read_rows(Window::new(0, y, width, h), &all)?, h))
                },
                |_, (data, h)| out.write(data, h),
            )?;
            return out.finish();
        }
        // An output that replaces the input is written from the input read whole.
        let requires_inventory = matches!(&self.inner, Inner::Tiff(_))
            || matches!(&self.inner, Inner::Source(_, source) if !source.keeps_whole_write() && source.streamed().is_some());
        let can_stream = if requires_inventory {
            !crate::ops::strips::overwrites(path, &self.input_paths()?)
        } else {
            self.input_paths().is_ok_and(|inputs| !crate::ops::strips::overwrites(path, &inputs))
        };
        let can_stream = can_stream
            && match &self.inner {
                Inner::Tiff(t) => t.file.is_some() || t.backing_file.is_some() || t.zip.is_some(),
                Inner::Source(_, s) => (source_mask && !s.keeps_whole_write()) || s.reads_by_window(),
                _ => false,
            };
        if !can_stream {
            let mut options = match &copy {
                Some(copy) => self.options_with_overview_data(copy, options)?,
                None => options.clone(),
            };
            self.prepare_output_mask(path, &mut options, Window::full(width, height), None)?;
            let header = self.read()?;
            return crate::write_raster_dataset(&header, path, &options);
        }
        // The header the whole raster is read with.
        let mut header = self.header();
        if copy.is_some() {
            header = self.copy_header(header);
        }
        if let Inner::Tiff(t) = &self.inner {
            header.raster.crs = t.tags.crs_info();
            header.raster.metadata = t.tags.metadata.clone();
            header.band_metadata = t.tags.band_properties.clone();
            header.color_table = t.tags.color_table.clone();
            header.gcps = t.tags.gcps.clone();
        }
        // A source read by window keeps its dataset's metadata items as its whole read does
        // (see `LazyRaster::read`): `AREA_OR_POINT` alone, unless its driver reads them whole.
        // A masked source has long been written with all of them, and still is.
        if let Inner::Source(_, source) = &self.inner
            && !source_mask
            && !source.whole_read_keeps_metadata()
        {
            header.raster.metadata.retain(|(k, _)| k == "AREA_OR_POINT");
        }
        // Strips of about 32 MB, or a row of blocks when that is larger. Only a GeoTIFF in strips
        // copied to a GeoTIFF takes larger ones: its blocks may be as wide as the image. A COG holds
        // a slab and overview copies besides.
        let block_width = match &self.inner {
            Inner::Tiff(t) if driver != Some(RasterDriver::Cog) && !t.levels[0].tiled => Some(t.levels[0].block.0),
            _ => None,
        };
        let rows = crate::ops::strips::strip_rows_of_blocks(width, bands, value_size, block, block_width);
        // Read on this thread, the next strip while the writer's thread compresses the last, and
        // handed to it once it is done (none queued): two strips at a time. Strips of whole rows of
        // a GeoTIFF's blocks read each block once, which the cache would keep for nothing (a VRT's
        // sources' blocks may straddle its strips).
        let mut out = crate::ops::strips::StripWriter::create_copying(&header, path, options, source_mask, copy.as_ref(), 0)?;
        let read = WindowOptions::default();
        let once = block.is_some() && matches!(self.inner, Inner::Tiff(_));
        for y in (0..height).step_by(rows) {
            let h = rows.min(height - y);
            let window = Window::new(0, y, width, h);
            // A mask's blocks need not line up with the strips: its chunks stay cacheable.
            let mask = if source_mask { self.read_mask(window, None)? } else { None };
            let mut pixels = || self.read_window(window, &read);
            let data = if once { crate::block_cache::read_once(pixels) } else { pixels() }?.raster.data;
            out.write_masked(data, h, mask)?;
        }
        if let Some(copy) = &copy {
            self.write_overviews(copy, &mut out, source_mask)?;
        }
        out.finish()
    }

    /// The source overviews a COG written to `path` with `options` copies instead of computing its
    /// own, as GDAL 3.13.3's COG driver does with `OVERVIEWS=AUTO` (the default) or
    /// `FORCE_USE_EXISTING`: every overview the raster has, or the first `OVERVIEW_COUNT` of them,
    /// at the sizes it stores them (not the sizes the COG would compute). The overview resampling
    /// options do not apply to them, as in GDAL. `None` when the output is not a COG, `OVERVIEWS`
    /// is `IGNORE_EXISTING` or `NONE`, the raster has no overviews, or when they cannot be copied
    /// in rows:
    ///
    /// - the raster is not a GeoTIFF or COG;
    /// - the COG's overviews are terrio's `area_matched` ones, which are computed (an error with
    ///   `FORCE_USE_EXISTING`);
    /// - the COG is compressed in a way this writer does not encode, or has a mask given with the
    ///   options, or overviews given as arrays or factors;
    /// - the raster has a mask, and the overviews do not all have a mask of their own: GDAL then
    ///   generates the mask pyramid from the whole mask, so [`crate::ops::strips::OverviewCopy::whole_source`]
    ///   names the file to copy the overviews from when it is written with the raster read whole
    ///   (a local file that fits in memory); else they cannot be copied;
    /// - the write cannot stream in rows (over the source file, from memory, from a remote source,
    ///   or via [`LazyRaster::with_copied_overviews`]) and either the overviews have masks of their
    ///   own or the raster and its copied overviews do not fit in [`crate::usable_memory`].
    ///
    /// A raster whose overviews cannot be copied gets computed ones, with a warning, or an error
    /// with `FORCE_USE_EXISTING`, which never computes them.
    pub(crate) fn overviews_to_copy(
        &mut self,
        path: &str,
        options: &crate::RasterWriteOptions,
    ) -> Result<Option<crate::ops::strips::OverviewCopy>> {
        self.copy_decision(path, options, true, true, true)
    }

    /// [`LazyRaster::overviews_to_copy`], reporting the overviews it declines to copy when
    /// `warn_declined` and the overview resampling that does not apply to those it copies when
    /// `warn_resampling`. When `allow_streaming` is `false` (for callers that always write the
    /// raster read whole, such as [`LazyRaster::with_copied_overviews`]), copying is restricted
    /// to unmasked levels that fit in [`crate::usable_memory`].
    fn copy_decision(
        &mut self,
        path: &str,
        options: &crate::RasterWriteOptions,
        warn_declined: bool,
        warn_resampling: bool,
        allow_streaming: bool,
    ) -> Result<Option<crate::ops::strips::OverviewCopy>> {
        use crate::drivers::gtiff_write::{OverviewsMode, TiffOptions};
        if options.driver.or_else(|| RasterDriver::for_extension(path)) != Some(RasterDriver::Cog) {
            return Ok(None);
        }
        let mode = OverviewsMode::from_options(options)?;
        if !mode.uses_existing()
            || !matches!(self.inner, Inner::Tiff(_))
            || !options.overview_data.is_empty()
            || !options.overviews.is_empty()
            || options.creation_options.iter().any(|(k, _)| k.eq_ignore_ascii_case("@COPY_SRC_OVERVIEWS"))
        {
            return Ok(None);
        }
        let all = self.overviews();
        if all.is_empty() {
            return Ok(None);
        }
        // The options as the COG writer reads them, without `FORCE_USE_EXISTING`'s warning that
        // there is nothing to copy.
        let mut probe = options.clone();
        probe.creation_options.push(("OVERVIEWS".into(), "AUTO".into()));
        let declined = |reason: &str| -> Result<Option<crate::ops::strips::OverviewCopy>> {
            if mode == OverviewsMode::ForceUseExisting {
                return Err(Error::Unsupported(format!("OVERVIEWS=FORCE_USE_EXISTING cannot write the source's overviews: {reason}")));
            }
            if warn_declined {
                crate::warnings::warn(format!("the source's overviews are not copied but computed, as {reason}"));
            }
            Ok(None)
        };
        if options.mask.is_some() {
            // GDAL generates the mask pyramid of a mask given to the destination from its values.
            return declined("a mask given with the options gets a mask pyramid generated from it");
        }
        let Some(parsed) = TiffOptions::from_write_options(&probe, true, None)? else {
            // A compression this writer does not encode: the usual write reports what it makes of it.
            return if mode == OverviewsMode::ForceUseExisting {
                declined("the compression is not one the COG writer encodes")
            } else {
                Ok(None)
            };
        };
        if parsed.cog_area_matched.is_some() {
            // Asked for, so no warning that they are computed.
            return if mode == OverviewsMode::ForceUseExisting {
                declined("area-matched overviews are computed from the full resolution")
            } else {
                Ok(None)
            };
        }
        // With no overview left to copy (`OVERVIEW_COUNT=0`), the COG still records the resampling.
        let count = parsed.overview_count.map_or(all.len(), |n| n.min(all.len()));
        let own_mask_flags: Vec<bool> = (0..count).map(|i| self.level_has_own_mask(i)).collect();
        let own_masks = own_mask_flags.iter().filter(|&&m| m).count();
        let resampling = self.copied_overview_resampling();
        let sizes = all[..count].to_vec();
        // An output replacing the source is read again while it is written, or the source is read
        // whole first (remote, in-memory, or `with_copied_overviews`): the masks of the overviews
        // cannot be copied with them then, and unmasked levels are held whole with the image.
        let in_place = self.input_paths().is_ok_and(|inputs| crate::ops::strips::overwrites(path, &inputs));
        let by_rows = allow_streaming
            && !in_place
            && matches!(&self.inner, Inner::Tiff(t) if t.file.is_some() || t.backing_file.is_some() || t.zip.is_some());
        let expected_own_masks = if self.has_mask() { count } else { 0 };
        if own_masks != expected_own_masks {
            // GDAL generates the mask pyramid from the whole mask: a local file small enough to be
            // held (with its copied overview levels and masks) is read whole and written with the
            // overviews copied from the file.
            let file = match &self.inner {
                Inner::Tiff(t) if allow_streaming && !in_place && self.sidecar_ovr.is_none() && !self.has_sidecar_mask() => t.file.as_ref(),
                _ => None,
            };
            let tile = parsed.tile_size.unwrap_or(512) as usize;
            let has_base_mask = self.has_mask();
            let preserve_level_masks = own_masks > 0 || (has_base_mask && self.width() <= tile && self.height() <= tile);
            let bytes = whole_copy_bytes(
                (self.width(), self.height()),
                self.band_count(),
                self.data_type().size_bytes(),
                has_base_mask,
                &sizes,
                |i| if preserve_level_masks { own_mask_flags[i] } else { has_base_mask },
            );
            let fits = crate::dataset::fallible::check_usable(bytes, || {
                "the raster and its copied overviews are too large to hold in memory".into()
            })
            .is_ok();
            return match file {
                Some(file) if fits => {
                    if warn_resampling && parsed.cog_resampling_name.is_some() {
                        crate::warnings::warn(
                            "OVERVIEW_RESAMPLING does not apply: the source's overviews are copied, as GDAL's COG driver copies them; \
                             OVERVIEWS=IGNORE_EXISTING computes new ones"
                                .into(),
                        );
                    }
                    Ok(Some(crate::ops::strips::OverviewCopy {
                        sizes,
                        resampling,
                        whole_source: Some(file.to_string_lossy().into_owned()),
                    }))
                }
                _ => declined("a mask pyramid that does not come from the source's overviews is written whole"),
            };
        }
        if own_masks > 0 && !by_rows {
            return declined(
                "the masks of the overviews are copied in rows, which a write over the source, from memory or from a remote source cannot do",
            );
        }
        if !by_rows && !sizes.is_empty() {
            let bytes =
                whole_copy_bytes((self.width(), self.height()), self.band_count(), self.data_type().size_bytes(), false, &sizes, |_| false);
            let fits = crate::dataset::fallible::check_usable(bytes, || {
                "the raster and its copied overviews are too large to hold in memory".into()
            })
            .is_ok();
            if !fits {
                return declined("the raster and its copied overviews are too large to hold in memory");
            }
        }
        if warn_resampling && parsed.cog_resampling_name.is_some() {
            crate::warnings::warn(
                "OVERVIEW_RESAMPLING does not apply: the source's overviews are copied, as GDAL's COG driver copies them; \
                 OVERVIEWS=IGNORE_EXISTING computes new ones"
                    .into(),
            );
        }
        Ok(Some(crate::ops::strips::OverviewCopy { sizes, resampling, whole_source: None }))
    }

    /// `options` for a writer of the raster read whole, with the overviews `copy` describes read
    /// whole as [`crate::RasterWriteOptions::overview_data`], which a COG writes as they are: held
    /// with the image, as the overviews supplied to a write are. Without a mask, which the supplied
    /// overviews would give a pyramid generated from the image's rather than the source's own.
    /// Each level is read whole: the writes that need this (over the source file, from a remote or
    /// in-memory source, or via [`LazyRaster::with_copied_overviews`]) hold the whole raster
    /// already, and are gated against [`crate::usable_memory`] in `copy_decision` before reading
    /// any level.
    fn options_with_overview_data(
        &mut self,
        copy: &crate::ops::strips::OverviewCopy,
        options: &crate::RasterWriteOptions,
    ) -> Result<crate::RasterWriteOptions> {
        // The COG records the resampling of the overviews it copies, as when it copies them in rows.
        let mut options = copy.options(options);
        if let Some(resampling) = &copy.resampling {
            options.creation_options.push(("@COPY_OVERVIEW_RESAMPLING".into(), resampling.clone()));
        }
        if copy.sizes.is_empty() {
            return Ok(options);
        }
        // `copy_decision` copies the overviews of a masked source only where they are written in rows.
        if self.has_mask() {
            return Err(Error::Unsupported("the overviews of a masked source are copied in rows, not with the raster read whole".into()));
        }
        // Written as the levels copied in rows are, at the sizes the source has and clipped to an
        // explicit `NBITS`, not checked as overviews a caller supplies.
        options.creation_options.push(("@COPIED_OVERVIEW_DATA".into(), "YES".into()));
        options.overview_data = copy
            .sizes
            .iter()
            .enumerate()
            .map(|(i, &(w, h))| {
                let level = self.read_window(Window::full(w, h), &WindowOptions { bands: Vec::new(), overview: Some(i) })?;
                Ok(Arc::new(level.raster))
            })
            .collect::<Result<_>>()?;
        // As `copy_header` for the copy in rows: an overview wider than the image keeps its values,
        // so the output is as wide as the widest level (an explicit `NBITS` is the caller's).
        // The width goes through the inheritance policy, which keeps native samples where the
        // options refuse packed ones (a predictor, JXL).
        let capacity = (self.data_type().size_bytes() * 8) as u16;
        let nodatas: Vec<Option<f64>> = (1..=self.band_count()).map(|b| self.band_nodata(b)).collect();
        if let (Some(base), Some(widest)) = (self.level_sample_bits(None), self.copy_sample_bits(None))
            && widest > base
            && let Some(bits) = options.inherited_sample_bits(
                RasterDriver::Cog,
                self.data_type(),
                &vec![Some(widest.min(capacity)); self.band_count()],
                &nodatas,
            )
        {
            options.creation_options.push(("NBITS".into(), bits.to_string()));
        }
        // GDAL ignores the overview resampling for the overviews it copies; supplied ones refuse it.
        options.overview_resampling = None;
        options.creation_options.retain(|(k, _)| !k.eq_ignore_ascii_case("OVERVIEW_RESAMPLING") && !k.eq_ignore_ascii_case("RESAMPLING"));
        Ok(options)
    }

    /// `options` for writing the raster, read whole, to a COG at `path`: with the source's
    /// overviews copied as GDAL's COG driver copies them (see `overviews_to_copy`),
    /// supplied to the writer as [`crate::RasterWriteOptions::overview_data`], for callers that
    /// write the raster read whole (the WebAssembly bindings): every level is held in memory
    /// besides the raster, so a copy this way takes about a third more than the raster for
    /// halved levels, where `write` of a file to another file copies them a strip at a time.
    /// The options as they are otherwise. The overviews of a masked source, or of one whose
    /// overviews alone have masks, are not copied this way, as their masks would be lost: they are
    /// computed, with a warning (an error with `OVERVIEWS=FORCE_USE_EXISTING`). A handle of
    /// [`LazyRaster::shared`] copies those of the raster it shares. The options also take the
    /// raster's block as [`crate::RasterWriteOptions::source_block_size`] (a block set by the
    /// caller wins), which the overviews a COG computes are chunked by, as
    /// [`LazyRaster::write`] sets it.
    pub fn with_copied_overviews(&mut self, path: &str, options: &crate::RasterWriteOptions) -> Result<crate::RasterWriteOptions> {
        let mut options = if let Inner::Source(_, source) = &self.inner
            && let Some(reader) = source.shared_reader()
        {
            let mut reader = reader.lock().map_err(|_| Error::InvalidData("shared raster lock poisoned".into()))?;
            reader.with_copied_overviews(path, options)?
        } else {
            match self.copy_decision(path, options, true, true, false)? {
                Some(copy) => self.options_with_overview_data(&copy, options)?,
                None => options.clone(),
            }
        };
        options.source_block_size = options.source_block_size.or(self.block_size());
        Ok(options)
    }

    /// [`LazyRaster::overviews_to_copy`], for a writer that gives the COG rows only (`translate`):
    /// overviews that need the raster read whole are declined as other uncopyable ones are.
    pub(crate) fn overviews_to_copy_in_rows(
        &mut self,
        path: &str,
        options: &crate::RasterWriteOptions,
    ) -> Result<Option<crate::ops::strips::OverviewCopy>> {
        let Some(copy) = self.overviews_to_copy(path, options)? else { return Ok(None) };
        if copy.whole_source.is_none() {
            return Ok(Some(copy));
        }
        let reason = "the masks of its overviews are copied with the raster read whole, which this write does not do";
        if crate::drivers::gtiff_write::OverviewsMode::from_options(options)?
            == crate::drivers::gtiff_write::OverviewsMode::ForceUseExisting
        {
            return Err(Error::Unsupported(format!("OVERVIEWS=FORCE_USE_EXISTING cannot write the source's overviews: {reason}")));
        }
        crate::warnings::warn(format!("the source's overviews are not copied but computed, as {reason}"));
        Ok(None)
    }

    /// Whether [`LazyRaster::write`] copies the raster's overviews to a COG at `path` (see
    /// `overviews_to_copy`).
    pub fn copies_overviews(&mut self, path: &str, options: &crate::RasterWriteOptions) -> Result<bool> {
        Ok(self.copy_decision(path, options, true, false, true)?.is_some())
    }

    /// The header a COG copying the overviews is written from: its sample width (`NBITS`) the
    /// widest of the levels', so that a source whose overviews are wider than its image keeps them
    /// whole (unknown widths leave it out, as for any copy).
    pub(crate) fn copy_header(&self, mut header: RasterDataset) -> RasterDataset {
        header.set_sample_bits(self.copy_sample_bits(None).unwrap_or(0));
        header
    }

    /// The rows of the strips overview `i`, of `width` pixels, is copied to a COG in, and whether
    /// they are whole rows of its blocks.
    fn overview_strip_rows(&self, i: usize, width: usize) -> (usize, bool) {
        let (bands, value_size) = (self.band_count(), self.data_type().size_bytes());
        let block = match &self.inner {
            Inner::Tiff(t) => t.levels.get(i + 1).map(|l| l.block.1),
            _ => None,
        };
        let aligned = crate::ops::strips::bounded_alignment(width, bands, value_size, block);
        (crate::ops::strips::strip_rows_of_blocks(width, bands, value_size, aligned, None), aligned.is_some())
    }

    /// The rows of the overviews `copy` describes, written to `out` a strip at a time, each strip
    /// of the rows of the overview's blocks that fit about 32 MB.
    pub(crate) fn write_overviews(
        &mut self,
        copy: &crate::ops::strips::OverviewCopy,
        out: &mut crate::ops::strips::StripWriter,
        source_mask: bool,
    ) -> Result<()> {
        for (i, &(width, height)) in copy.sizes.iter().enumerate() {
            let (rows, aligned) = self.overview_strip_rows(i, width);
            let read = WindowOptions { bands: Vec::new(), overview: Some(i) };
            // As the full resolution's strips (see `LazyRaster::write`).
            for y in (0..height).step_by(rows) {
                let window = Window::new(0, y, width, rows.min(height - y));
                let mask = if source_mask {
                    Some(self.read_level_mask(window, Some(i))?.ok_or_else(|| {
                        Error::InvalidData(format!("overview {i} has no mask of its own, though the source's mask is copied with it"))
                    })?)
                } else {
                    None
                };
                let mut pixels = || self.read_window(window, &read);
                let data = if aligned { crate::block_cache::read_once(pixels) } else { pixels() }?.raster.data;
                out.write_level(i + 1, data, window.height, mask)?;
            }
        }
        Ok(())
    }

    /// Fetches the byte ranges of the chunks a window read needs, for sources whose bytes the
    /// caller fetches (see [`crate::sparse`]). The next read of the window then decodes without
    /// stopping at its first missing chunk. A no-op for sources read locally.
    ///
    /// # Errors
    ///
    /// When the window or band is invalid, or the source is a sparse one that still misses some
    /// of the chunks: fetch them with [`crate::sparse::SparseFile::missing`] and try again.
    pub fn prefetch_window(&mut self, window: Window, options: &WindowOptions) -> Result<()> {
        self.prefetch_windows(&[window], options)
    }

    /// Prefetches one bounded batch of the windows the sampler actually reads.
    pub(crate) fn prefetch_windows(&mut self, windows: &[Window], options: &WindowOptions) -> Result<()> {
        let _scope = self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        let (lw, lh) = self.level_size(options.overview)?;
        for window in windows {
            window.check(lw, lh)?;
        }
        let bands = read_bands(&options.bands, self.band_count())?;
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, options.overview) {
            let idx = ovr.levels[i].1;
            return ovr.lock()?.prefetch_windows(windows, &WindowOptions { bands, overview: idx });
        }
        match &mut self.inner {
            Inner::Tiff(t) => t.prefetch_windows(options.overview.map_or(0, |i| i + 1), windows, &bands),
            _ => Ok(()),
        }
    }

    fn prefetch_mask_windows(&mut self, windows: &[Window], overview: Option<usize>) -> Result<()> {
        let _scope = self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        let (lw, lh) = self.level_size(overview)?;
        for window in windows {
            window.check(lw, lh)?;
        }
        if let Some(m) = self.sidecar_mask.as_mut() {
            return prefetch_sidecar_masks(m, windows, (lw, lh));
        }
        if let Inner::Tiff(t) = &mut self.inner {
            t.prefetch_mask_windows(overview.map_or(0, |i| i + 1), windows)?;
        }
        Ok(())
    }

    pub(crate) fn prefetch_mask_band_window(&mut self, window: Window, overview: Option<usize>) -> Result<()> {
        self.prefetch_mask_band_windows(&[window], overview)
    }

    /// Prefetches the own-mask windows selected by the mask sampler, without filling gaps
    /// between distant sampled blocks.
    pub(crate) fn prefetch_mask_band_windows(&mut self, windows: &[Window], overview: Option<usize>) -> Result<()> {
        let _scope = self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        let Some(j) = overview else {
            return self.prefetch_mask_windows(windows, None);
        };
        let Some(size) = self.mask_band_overviews().get(j).copied() else {
            return Ok(());
        };
        if let Some(m) = self.sidecar_mask.as_mut() {
            return prefetch_sidecar_own_masks(m, windows, size);
        }
        let Some(level) = self.overviews().iter().position(|s| *s == size) else {
            return Ok(());
        };
        if let Inner::Tiff(t) = &mut self.inner {
            t.prefetch_own_mask_windows(level + 1, windows)?;
        }
        Ok(())
    }

    pub(crate) fn prefetch_own_level_mask_windows(&mut self, windows: &[Window], overview: usize) -> Result<()> {
        let _scope = self.enter_asset_read()?;
        if let Some(ovr) = &self.sidecar_ovr
            && let Some(&(size, idx)) = ovr.levels.get(overview)
        {
            if !ovr.has_internal_mask(overview)
                && let Some(m) = self.sidecar_mask.as_mut()
            {
                return match m.overviews().iter().position(|s| *s == size) {
                    Some(i) => m.prefetch_windows(windows, &WindowOptions { bands: vec![1], overview: Some(i) }),
                    None => Ok(()),
                };
            }
            let mut reader = ovr.lock()?;
            return match idx {
                None => reader.prefetch_mask_windows(windows, None),
                Some(k) => reader.prefetch_own_level_mask_windows(windows, k),
            };
        }
        if let Inner::Tiff(t) = &self.inner
            && t.levels.get(overview + 1).is_some_and(|l| l.external.is_some())
            && !ovr_has_internal_mask(t, overview + 1)
            && let Some(m) = self.sidecar_mask.as_mut()
        {
            // The sidecar's overview of the level's size, when it has one.
            let size = (t.levels[overview + 1].width, t.levels[overview + 1].height);
            return match m.overviews().iter().position(|s| *s == size) {
                Some(i) => m.prefetch_windows(windows, &WindowOptions { bands: vec![1], overview: Some(i) }),
                None => Ok(()),
            };
        }
        if let Inner::Tiff(t) = &mut self.inner {
            t.prefetch_own_mask_windows(overview + 1, windows)?;
        }
        Ok(())
    }

    /// Reads a window of some bands, at full resolution or from an overview, as a raster
    /// georeferenced to the window.
    ///
    /// Pixels are band-major, each band row-major from the top, regardless of the file's
    /// interleave: `data[band * (height * width) + row * width + col]` (zero-based indices,
    /// returned window dimensions). Planes follow the requested band order. This also applies
    /// to internal and external overviews; no pixel reordering is needed before a warp.
    /// The result does not retain the dataset mask. Read it separately with [`Self::read_mask`]
    /// using the same window and overview selection when needed. A window the process
    /// cannot hold (more than [`crate::usable_memory`]) is refused with [`Error::ResourceLimit`]
    /// before it is allocated.
    pub fn read_window(&mut self, window: Window, options: &WindowOptions) -> Result<RasterDataset> {
        self.read_window_impl(window, options, false, None)
    }

    /// Reads a window of pixels with cooperative cancellation checked between blocks/chunks.
    pub fn read_window_with_cancel(
        &mut self,
        window: Window,
        options: &WindowOptions,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterDataset> {
        self.read_window_impl(window, options, false, cancel)
    }

    pub(crate) fn read_window_for_resampling(&mut self, window: Window, options: &WindowOptions) -> Result<RasterData> {
        Ok(self.read_window_impl(window, options, true, None)?.raster.data)
    }

    pub(crate) fn read_window_for_resampling_with_cancel(
        &mut self,
        window: Window,
        options: &WindowOptions,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        Ok(self.read_window_impl(window, options, true, cancel)?.raster.data)
    }

    fn read_window_impl(
        &mut self,
        window: Window,
        options: &WindowOptions,
        resampling: bool,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterDataset> {
        if let Some(c) = cancel {
            c.check()?;
        }
        let _scope = self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        let (lw, lh) = self.level_size(options.overview)?;
        window.check(lw, lh)?;
        let bands = read_bands(&options.bands, self.band_count())?;
        // Repeated bands can make even a small in-memory raster's output exceed usable memory.
        // Check the returned buffer before dispatching to any reader or allocating band metadata.
        crate::dataset::fallible::check_raster_buffer("a window", window.width, window.height, bands.len(), self.data_type())?;
        let band_nodata = self.level_band_nodata(&bands, options.overview);
        let gt = self.level_geo_transform(options.overview)?;
        let data = if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, options.overview) {
            let idx = ovr.levels[i].1;
            ovr.lock()?.read_geotiff_samples_with_cancel(window, &WindowOptions { bands: bands.clone(), overview: idx }, cancel)?
        } else {
            match &mut self.inner {
                Inner::Tiff(t) => t.read_with_cancel(options.overview.map_or(0, |i| i + 1), window, &bands, cancel)?,
                Inner::Memory(ds) => {
                    let r = &ds.raster;
                    if r.cols.checked_mul(r.rows).and_then(|n| n.checked_mul(r.bands)) != Some(r.data.len()) {
                        return Err(Error::InvalidData(format!(
                            "the raster holds {} values for {} band(s) of {} x {} pixels",
                            r.data.len(),
                            r.bands,
                            r.cols,
                            r.rows
                        )));
                    }
                    cut(r, window, &bands)
                }
                Inner::Source(_, s) => {
                    let level = options.overview.map_or(0, |i| i + 1);
                    if resampling {
                        s.read_for_resampling_with_cancel(level, window, &bands, cancel)?
                    } else {
                        s.read_with_cancel(level, window, &bands, cancel)?
                    }
                }
            }
        };
        let (x, y) = (window.x as f64, window.y as f64);
        let geo_transform = [gt[0] + x * gt[1] + y * gt[2], gt[1], gt[2], gt[3] + x * gt[4] + y * gt[5], gt[4], gt[5]];
        let (full_cols, full_rows) = (self.width() as f64, self.height() as f64);
        let gcp = |pixel: f64, line: f64| (pixel * lw as f64 / full_cols - x, line * lh as f64 / full_rows - y);
        let whole = options.overview.is_none() && window == Window::full(lw, lh);
        let mut dataset = self.window_dataset(&bands, band_nodata, data, (window.width, window.height), geo_transform, gcp, whole)?;
        self.apply_integer_nodata(&mut dataset, &bands, options.overview);
        if options.overview.is_some() && !dataset.complex {
            if let Some(&first_band) = bands.first() {
                dataset.color_table = self.level_band_color_table(first_band, options.overview)?.to_vec();
            }
            for (out_idx, &src_band) in bands.iter().enumerate().skip(1) {
                if let Some(md) = dataset.band_metadata.get_mut(out_idx) {
                    md.color_table = self.level_band_color_table(src_band, options.overview)?.to_vec();
                }
            }
        }
        if let Some(bits) = self.level_sample_bits(options.overview) {
            dataset.set_sample_bits(bits);
        } else if options.overview.is_some() {
            // An unknown overview width cannot safely inherit the base image's NBITS.
            dataset.set_sample_bits(0);
        }
        Ok(dataset)
    }

    /// The samples of a window of some bands, band after band, as [`LazyRaster::read_window`]
    /// reads them: for a GeoTIFF without the dataset it builds around them
    /// ([`LazyRaster::read_geotiff_samples`], which applies no mask), else from that dataset.
    pub(crate) fn read_window_samples(&mut self, window: Window, options: &WindowOptions) -> Result<RasterData> {
        if matches!(self.inner, Inner::Tiff(_)) {
            return self.read_geotiff_samples(window, options);
        }
        Ok(self.read_window(window, options)?.raster.data)
    }

    /// The samples of a window of some bands of a GeoTIFF, band after band, as
    /// [`LazyRaster::read_window`] reads them, without the dataset it builds around them: no mask
    /// is applied and no CRS resolved, so a build that reads only this way and with
    /// [`LazyRaster::geotiff_epsg`] leaves the CRS engine out (terrio-js/cog).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a raster that is not a GeoTIFF, a window outside the image or
    /// overview, or a band that does not exist; the read's own errors otherwise.
    pub fn read_geotiff_samples(&mut self, window: Window, options: &WindowOptions) -> Result<RasterData> {
        self.read_geotiff_samples_with_cancel(window, options, None)
    }

    pub(crate) fn read_geotiff_samples_with_cancel(
        &mut self,
        window: Window,
        options: &WindowOptions,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        if let Some(c) = cancel {
            c.check()?;
        }
        let _scope = self.enter_asset_read()?;
        let (lw, lh) = self.level_size(options.overview)?;
        window.check(lw, lh)?;
        let bands = read_bands(&options.bands, self.band_count())?;
        crate::dataset::fallible::check_raster_buffer("a window", window.width, window.height, bands.len(), self.data_type())?;
        match &mut self.inner {
            Inner::Tiff(t) => t.read_with_cancel(options.overview.map_or(0, |i| i + 1), window, &bands, cancel),
            Inner::Memory(_) | Inner::Source(..) => Err(Error::InvalidArgument("not a GeoTIFF".into())),
        }
    }

    /// [`LazyRaster::read_window`] with a thread limit: the read runs under
    /// [`crate::with_thread_limit`], so its chunk decoding and band copying use at most `max_threads`
    /// threads (fewer inside a smaller limit), without changing the process-wide pool or other
    /// threads. With `max_threads == 1` it starts no decode workers. Codecs that parallelize on the
    /// shared pool, network requests and external backends follow their own policies, as
    /// [`crate::with_thread_limit`] describes. The pixels are those of [`LazyRaster::read_window`]
    /// for any `max_threads`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `max_threads` is 0; otherwise the errors of
    /// [`LazyRaster::read_window`].
    pub fn read_window_with_threads(&mut self, window: Window, options: &WindowOptions, max_threads: usize) -> Result<RasterDataset> {
        check_max_threads(max_threads)?;
        crate::with_thread_limit(max_threads, || self.read_window(window, options))
    }

    /// [`LazyRaster::read_geotiff_samples`] with a thread limit, as
    /// [`LazyRaster::read_window_with_threads`] applies it.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `max_threads` is 0; otherwise the errors of
    /// [`LazyRaster::read_geotiff_samples`].
    pub fn read_geotiff_samples_with_threads(&mut self, window: Window, options: &WindowOptions, max_threads: usize) -> Result<RasterData> {
        check_max_threads(max_threads)?;
        crate::with_thread_limit(max_threads, || self.read_geotiff_samples(window, options))
    }

    /// The nodata values of some bands (numbered from 1) at full resolution or of an overview,
    /// whose own tags a GeoTIFF's overview may carry. On the TIFF-sidecar overviews of a raw
    /// (non-TIFF) raster, a Float32 band's nodata is rounded to Float32, and a finite value beyond
    /// the Float32 range is `None` rather than the infinity it would round to.
    pub fn level_band_nodata(&self, bands: &[usize], overview: Option<usize>) -> Vec<Option<f64>> {
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, overview)
            && let Some(&(_, idx)) = ovr.levels.get(i)
            && let Ok(reader) = ovr.reader.lock()
        {
            return match &self.inner {
                Inner::Memory(base) | Inner::Source(base, _) => reader.level_band_nodata_inheriting(bands, idx, base),
                Inner::Tiff(_) => reader.level_band_nodata(bands, idx),
            };
        }
        if let Inner::Tiff(t) = &self.inner {
            let tags = t.tags_at_level(overview.map_or(0, |i| i + 1));
            bands.iter().map(|b| tags.band_nodata.iter().find(|(i, _)| i == b).map(|(_, v)| *v).or(tags.nodata)).collect()
        } else {
            if let (Inner::Source(base, source), Some(i)) = (&self.inner, overview)
                && let Some(nodata) = source.overview_band_nodata(i, bands, base)
            {
                return nodata;
            }
            bands.iter().map(|b| self.band_nodata(*b)).collect()
        }
    }

    /// A band's nodata value (numbered from 1) at full resolution or of an overview, as a sample of
    /// the band's data type holds it. For 8- to 32-bit integer and floating-point bands, this is
    /// the value to compare the band's pixels, widened to `f64`, with. **For Int64 and UInt64 bands
    /// it is not exact beyond 2^53 in magnitude** (see below).
    ///
    /// A Float32 band whose nodata is declared as `-9999.9` holds `-9999.900390625` in its pixels:
    /// this returns that value. [`Self::band_nodata`] returns `-9999.9` when the value comes from
    /// metadata such as PAM (where terrio's writer puts it), which no pixel equals; a native Float32
    /// `GDAL_NODATA` tag is already rounded when the file is opened. A
    /// Float16 band (read as Float32) holds the value rounded to Float16: `-10000`. `None` when the
    /// band has no nodata, or when no sample of its type holds the declared value:
    ///
    /// - an integer type: a fraction or an out-of-range value;
    /// - Float32 or Float16: a finite value beyond the type's range (which would round to an
    ///   infinity, a real pixel value), declared in metadata such as a PAM `NoDataValue` (where
    ///   terrio's writer puts such a value). A native Float32 TIFF tag beyond the range is read as an
    ///   infinity when the file is opened (terrio's TIFF reader rounds a Float32 band's tag to Float32)
    ///   and is returned as that infinity, which also matches real `+inf` pixels.
    ///
    /// 64-bit integer types: a native TIFF tag's exact integer decides whether the type holds the
    /// value (`18446744073709551615` for UInt64 does), but the value returned is an `f64`, so a
    /// nodata beyond 2^53 in magnitude is the nearest `f64`, and comparing `f64` pixel values with it
    /// also matches pixels one or more integers away; this API does not return the exact integer.
    /// A 64-bit nodata from other metadata (a PAM `NoDataValue`, a VRT) is only its `f64`, so one
    /// that rounds to 2^64 (UInt64) or 2^63 (Int64), such as the type's maximum, is `None`.
    ///
    /// A NaN nodata is returned as NaN, which no pixel equals: find those pixels with `f64::is_nan`
    /// rather than `==`. A nonzero Float32 nodata below half the smallest subnormal rounds to zero,
    /// as a cast rounds it, and so matches zero pixels.
    pub fn band_nodata_for_type(&self, band: usize, overview: Option<usize>) -> Option<f64> {
        self.level_band_nodata_for_type(&[band], overview).into_iter().next().flatten()
    }

    /// [`Self::level_band_nodata`], each value as its band's data type holds it (see
    /// [`Self::band_nodata_for_type`]); `None` for a band that does not exist.
    pub fn level_band_nodata_for_type(&self, bands: &[usize], overview: Option<usize>) -> Vec<Option<f64>> {
        let count = self.band_count();
        self.level_band_nodata(bands, overview)
            .into_iter()
            .zip(bands)
            .map(|(declared, &band)| {
                if band == 0 || band > count {
                    return None;
                }
                let (declared, dt) = (declared?, self.band_data_type(band));
                // A 64-bit TIFF tag's exact integer decides whether the type holds it: its `f64`
                // (`18446744073709551615` rounds to 2^64) may fall outside the type's range.
                if matches!(dt, DataType::I64 | DataType::U64)
                    && let Some(exact) = self.band_integer_nodata(band, overview).filter(|&exact| exact as f64 == declared)
                {
                    let holds = if dt == DataType::I64 { i64::try_from(exact).is_ok() } else { u64::try_from(exact).is_ok() };
                    return holds.then_some(declared);
                }
                // Float16 samples are read as Float32 ([`Self::sample_bits`]); their pixels hold
                // the declaration rounded to Float16.
                if dt == DataType::F32 && self.level_sample_bits(overview) == Some(16) {
                    let held = half::f16::from_f64(declared);
                    return (held.is_finite() || !declared.is_finite()).then_some(held.to_f64());
                }
                nodata_for_data_type(declared, dt)
            })
            .collect()
    }

    /// A Float32 band's nodata value (numbered from 1) as `f32`, the value its pixels hold (see
    /// [`Self::band_nodata_for_type`]), for callers that hold Float32 planes. `None` for a band of
    /// any other type, whose nodata an `f32` may not hold exactly.
    pub fn band_nodata_f32(&self, band: usize, overview: Option<usize>) -> Option<f32> {
        if self.band_data_type(band) != DataType::F32 {
            return None;
        }
        self.band_nodata_for_type(band, overview).map(|v| v as f32)
    }

    /// Explicit TIFF-sidecar band nodata wins; otherwise per-band base metadata wins over a
    /// shared TIFF tag, including an unset value for a band. A scalar base sentinel is used when
    /// the sidecar has no nodata. GDAL 3.12.1 exposes the TIFF's shared value for all overview
    /// bands; this deliberately preserves the base's per-band metadata instead. A Float32 reader's
    /// value is then rounded to Float32, and one beyond the Float32 range is `None`.
    pub(crate) fn level_band_nodata_inheriting(&self, bands: &[usize], overview: Option<usize>, base: &RasterDataset) -> Vec<Option<f64>> {
        let mut values = self.level_band_nodata(bands, overview);
        if let Inner::Tiff(t) = &self.inner {
            let tags = t.tags_at_level(overview.map_or(0, |i| i + 1));
            for (&band, value) in bands.iter().zip(&mut values) {
                if !tags.band_nodata.iter().any(|(b, _)| *b == band) {
                    let inherited = base.band_nodata(band);
                    if !base.band_nodata.is_empty() || value.is_none() {
                        *value = inherited;
                    }
                }
                // Float16 samples are read as Float32 too, so their value is rounded to Float32 here and
                // to Float16 by the typed accessors; a value very close to a Float16 midpoint can round
                // differently than a direct rounding to Float16 would.
                if self.data_type() == DataType::F32 {
                    *value = value.and_then(|v| nodata_for_data_type(v, DataType::F32));
                }
            }
        }
        values
    }

    /// The dataset of a read of some bands (numbered from 1): their pixels `data` on a grid of
    /// `cols` × `rows` georeferenced by `geo_transform`, with the raster's description of those
    /// bands, their nodata values `band_nodata`, and its GCPs moved onto the grid by `gcp`
    /// (`(pixel, line)` to `(pixel, line)`). Band statistics are kept only when the read is the
    /// `whole` full-resolution image.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn window_dataset(
        &self,
        bands: &[usize],
        band_nodata: Vec<Option<f64>>,
        data: RasterData,
        (cols, rows): (usize, usize),
        geo_transform: [f64; 6],
        gcp: impl Fn(f64, f64) -> (f64, f64),
        whole: bool,
    ) -> Result<RasterDataset> {
        let first_nodata = band_nodata.first().copied().flatten();
        let crs = match &self.inner {
            Inner::Tiff(t) => t.tags.crs_info(),
            Inner::Memory(ds) | Inner::Source(ds, _) => ds.raster.crs.clone(),
        };
        let cfg = crate::raster::RasterConfig {
            cols,
            rows,
            bands: bands.len(),
            nodata: first_nodata.unwrap_or(-9999.),
            data_type: data.data_type(),
            crs,
            // Source-wide statistics and other dataset items do not describe a subset.
            metadata: self.metadata().into_iter().filter(|(k, _)| k == "AREA_OR_POINT").collect(),
            ..Default::default()
        };
        let raster = crate::pixel::raster_from_data(cfg, data)?;
        let mut ds = RasterDataset::with_driver(raster, self.driver(), first_nodata.is_some());
        ds.set_geo_transform(geo_transform);
        ds.geotransform_present = Some(self.geotransform_present());
        let gcps = match &self.inner {
            Inner::Tiff(t) => &t.tags.gcps,
            Inner::Memory(source) | Inner::Source(source, _) => &source.gcps,
        };
        ds.gcps = gcps
            .iter()
            .cloned()
            .map(|mut g| {
                (g.pixel, g.line) = gcp(g.pixel, g.line);
                g
            })
            .collect();
        ds.band_metadata = self.bands_metadata(bands);
        if ds.raster.data_type == self.data_type() {
            ds.metadata_domains = crate::dataset::selected_nbits(self.metadata_domains(), bands);
        }
        ds.band_nodata = band_nodata;
        ds.complex = self.reads_complex(bands);
        if !ds.complex {
            if let Some(&first_band) = bands.first() {
                ds.color_table = self.band_color_table(first_band).to_vec();
            }
            if let Some(first) = ds.band_metadata.first_mut() {
                first.color_table.clear();
            }
            for (out_idx, &src_band) in bands.iter().enumerate().skip(1) {
                if let Some(md) = ds.band_metadata.get_mut(out_idx) {
                    md.color_table = self.band_color_table(src_band).to_vec();
                }
            }
        } else {
            for band in &mut ds.band_metadata {
                band.color_table.clear();
            }
        }
        if !whole {
            for band in &mut ds.band_metadata {
                band.items.retain(|(key, _)| !key.starts_with("STATISTICS_"));
            }
        }
        Ok(ds)
    }

    pub(crate) fn apply_integer_nodata(&self, ds: &mut RasterDataset, bands: &[usize], overview: Option<usize>) {
        if !matches!(ds.raster.data_type, DataType::I64 | DataType::U64) {
            return;
        }
        let values: Vec<Option<i128>> = bands
            .iter()
            .enumerate()
            .map(|(i, &b)| crate::dataset::exact_nodata(self.band_integer_nodata(b, overview), ds.band_nodata(i + 1)))
            .collect();
        if values.iter().any(Option::is_some) {
            ds.integer_nodata = values.first().copied().flatten();
            ds.band_integer_nodata = values;
        }
    }

    /// Whether a window of the raster reads only the parts of it the window covers and gives the
    /// values a whole read gives them: a GeoTIFF (read in place or from memory), a JPEG 2000 file,
    /// or a VRT of such files copied or picked by nearest neighbour. Decoded rasters in memory,
    /// and sources that decode the whole raster for any window, are not. [`LazyRaster::write`]
    /// writes those that are a strip of rows at a time (a GeoTIFF only when read from a file).
    pub fn reads_by_window(&self) -> bool {
        match &self.inner {
            Inner::Tiff(_) => true,
            Inner::Source(_, s) => s.reads_by_window(),
            Inner::Memory(_) => false,
        }
    }

    /// Whether a read of some bands (numbered from 1) gives complex bands: whole complex bands
    /// (a band's real then imaginary parts), which are read as complex bands.
    fn reads_complex(&self, bands: &[usize]) -> bool {
        self.is_complex() && bands.len().is_multiple_of(2) && bands.as_chunks::<2>().0.iter().all(|p| p[0] % 2 == 1 && p[1] == p[0] + 1)
    }

    /// The description and metadata of some bands (numbered from 1) as a read of the whole image
    /// gives them, band statistics included: per complex band for whole complex bands.
    pub(crate) fn bands_metadata(&self, bands: &[usize]) -> Vec<crate::BandMetadata> {
        let band_metadata = match &self.inner {
            Inner::Tiff(t) => &t.tags.band_properties,
            Inner::Memory(source) | Inner::Source(source, _) => &source.band_metadata,
        };
        if self.reads_complex(bands) {
            return bands.as_chunks::<2>().0.iter().map(|p| band_metadata.get((p[0] - 1) / 2).cloned().unwrap_or_default()).collect();
        }
        bands.iter().map(|&b| band_metadata.get(b - 1).cloned().unwrap_or_default()).collect()
    }

    /// The tile (or strip) size `(width, height)` of the full-resolution image or of an overview,
    /// when the format reads by blocks.
    pub(crate) fn level_block_size(&self, overview: Option<usize>) -> Option<(usize, usize)> {
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, overview) {
            let idx = ovr.levels.get(i)?.1;
            return ovr.reader.lock().ok()?.level_block_size(idx);
        }
        match &self.inner {
            Inner::Tiff(t) => t.levels.get(overview.map_or(0, |i| i + 1)).map(|l| l.block),
            Inner::Memory(_) => None,
            Inner::Source(_, s) => s.level_block_size(overview),
        }
    }

    /// Whether available image metadata identifies a palette, without discovering overview
    /// sources. Inspecting virtual overviews here could open a disjoint mosaic tile.
    pub(crate) fn has_color_table_metadata(&self) -> bool {
        if self.sidecar_ovr.as_ref().is_some_and(|ovr| ovr.reader.lock().is_ok_and(|r| r.has_color_table_metadata())) {
            return true;
        }
        match &self.inner {
            Inner::Tiff(t) => t.levels.iter().any(|level| level.has_color_table),
            Inner::Memory(_) => !self.color_table().is_empty(),
            Inner::Source(_, source) => !self.color_table().is_empty() || source.has_color_table_metadata(),
        }
    }

    /// Whether the first band of the selected level has its own palette.
    pub(crate) fn level_has_color_table(&self, level: Option<usize>) -> bool {
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, level) {
            return ovr.levels.get(i).is_some_and(|&(_, idx)| ovr.reader.lock().is_ok_and(|r| r.level_has_color_table(idx)));
        }
        match (&self.inner, level) {
            (Inner::Tiff(t), None) => !t.tags.color_table.is_empty(),
            (Inner::Tiff(t), Some(i)) => t.levels.get(i + 1).is_some_and(|l| l.has_color_table),
            (Inner::Source(_, source), Some(i)) => source.overview_has_color_table(i),
            (_, None) => !self.color_table().is_empty(),
            _ => false,
        }
    }

    /// Whether one-based `band` of the selected level has a palette, as GDAL's
    /// `GDALRasterBand::IRasterIO` checks each band's `GetColorTable`. Band 1 follows the level's
    /// own table; a palette on a later band (an Imagine layer's) is known at full resolution only.
    pub(crate) fn level_band_has_color_table(&self, band: usize, level: Option<usize>) -> bool {
        if band == 1 { self.level_has_color_table(level) } else { level.is_none() && !self.band_color_table(band).is_empty() }
    }

    /// Color entries of one-based `band` at the selected level (see
    /// [`LazyRaster::level_band_has_color_table`]).
    pub(crate) fn level_band_color_table(&mut self, band: usize, level: Option<usize>) -> Result<Arc<[[u8; 4]]>> {
        if band == 1 {
            self.level_color_table(level)
        } else if level.is_none() {
            Ok(Arc::from(self.band_color_table(band)))
        } else {
            Ok(Arc::from([]))
        }
    }

    /// Color entries for the selected level. Overview TIFF tables are loaded on demand.
    pub(crate) fn level_color_table(&mut self, level: Option<usize>) -> Result<Arc<[[u8; 4]]>> {
        let _scope = self.enter_asset_read()?;
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, level) {
            let Some(&(_, idx)) = ovr.levels.get(i) else { return Ok(Arc::from([])) };
            return ovr.lock()?.level_color_table(idx);
        }
        match (&mut self.inner, level) {
            (Inner::Tiff(t), None) => Ok(Arc::from(t.tags.color_table.as_slice())),
            (Inner::Tiff(t), Some(i)) => t.overview_color_table(i + 1),
            (Inner::Source(_, source), Some(i)) => source.overview_color_table(i),
            (Inner::Memory(ds) | Inner::Source(ds, _), None) => Ok(Arc::from(ds.color_table.as_slice())),
            _ => Ok(Arc::from([])),
        }
    }

    /// Reads the pixels at columns `cols` of rows `rows` (each in any order, repeated or not) of
    /// some bands, at full resolution or from an overview, as nearest-neighbour resampling picks
    /// them: `(bands, rows, cols)`, band-major, as stored. Read, as GDAL reads them, from the
    /// blocks that hold them alone, by the formats whose reader can (Zarr: one chunk at a time,
    /// rather than a window spanning billions of columns; a GeoTIFF image stored as strips larger
    /// than the chunk limit, [`TiffReadLimits::chunk_bytes`]: their sampled rows, each strip read
    /// once and in order); `None` for the others, whose callers read the window spanning the
    /// pixels.
    pub fn read_sampled(&mut self, cols: &[usize], rows: &[usize], options: &WindowOptions) -> Result<Option<RasterData>> {
        self.read_sampled_with_cancel(cols, rows, options, None)
    }

    /// Reads sampled pixels with cooperative cancellation checked between chunks/strips.
    pub fn read_sampled_with_cancel(
        &mut self,
        cols: &[usize],
        rows: &[usize],
        options: &WindowOptions,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<Option<RasterData>> {
        if let Some(c) = cancel {
            c.check()?;
        }
        let _scope = self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        let (lw, lh) = self.level_size(options.overview)?;
        if let Some(c) = cols.iter().find(|c| **c >= lw) {
            return Err(Error::InvalidArgument(format!("column {c} is outside the {lw}x{lh} image")));
        }
        if let Some(r) = rows.iter().find(|r| **r >= lh) {
            return Err(Error::InvalidArgument(format!("row {r} is outside the {lw}x{lh} image")));
        }
        let bands = read_bands(&options.bands, self.band_count())?;
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, options.overview) {
            let idx = ovr.levels[i].1;
            return ovr.lock()?.read_sampled_with_cancel(cols, rows, &WindowOptions { bands, overview: idx }, cancel);
        }
        match &mut self.inner {
            Inner::Source(_, s) => s.read_sampled_with_cancel(options.overview.map_or(0, |i| i + 1), cols, rows, &bands, cancel),
            Inner::Tiff(t) => t.read_sampled_with_cancel(options.overview.map_or(0, |i| i + 1), cols, rows, &bands, cancel),
            Inner::Memory(_) => Ok(None),
        }
    }
}

/// Whether GDAL's `ComputeRasterMinMax` reads a band's `GetMaskBand()` (when its mask flags are
/// not `GMF_ALL_VALID`) given the band's nodata and data type: when `GDALNoDataValues` holds no
/// double nodata. That is a band without nodata, one whose nodata is NaN, or a Float32 (or
/// Float16) band whose nodata is within the float range, infinities included, which
/// `ComputeFloatNoDataValue` moves to the float nodata; such a band is then filtered by both
/// nodata and mask. A nodata within `1e-10 * f32::MAX` of `±f32::MAX` counts as `±f32::MAX`
/// (`GDALAdjustNoDataCloseToFloatMax`). `t` is the band's own type. Reference: GDAL 3.13.3
/// `gcore/gdalrasterband.cpp` and `gcore/gdal_misc.cpp` (source); the GDAL 3.12.1 runs behind
/// the unit test are recorded in `tests/data/approx_min_max_mask.provenance.md`.
fn gdal_min_max_reads_mask(nodata: Option<f64>, t: DataType) -> bool {
    let max = f32::MAX as f64;
    let fits_float = |v: f64| v.is_infinite() || v.abs() <= max || (v.abs() - max).abs() < 1e-10 * max;
    nodata.is_none_or(|v| v.is_nan() || (t == DataType::F32 && fits_float(v)))
}

impl LazyRaster {
    /// A raster in memory with its full-resolution per-dataset mask (0 where invalid, one byte
    /// per pixel), which a [`RasterDataset`] does not hold.
    pub fn from_masked_dataset(dataset: RasterDataset, mask: Vec<u8>) -> Result<Self> {
        let mut raster = Self::from(dataset);
        if raster.width().checked_mul(raster.height()) != Some(mask.len()) {
            return Err(Error::InvalidArgument("mask must contain one byte per pixel".into()));
        }
        let dataset = crate::ops::derived(&raster.header(), crate::raster::RasterData::U8(mask), 1)?;
        raster.sidecar_mask = Some(Box::new(Self::from(dataset)));
        Ok(raster)
    }

    /// Reads a window into memory, as [`LazyRaster::read_window`], with the per-dataset mask of
    /// its pixels ([`LazyRaster::read_mask`]), which a [`RasterDataset`] does not hold.
    pub fn read_window_masked(&mut self, window: Window, options: &WindowOptions) -> Result<Self> {
        let mask = self.read_mask(window, options.overview)?;
        let ds = self.read_window(window, options)?;
        match mask {
            Some(mask) => Self::from_masked_dataset(ds, mask),
            None => Ok(Self::from(ds)),
        }
    }

    /// Opens a raster and reads it whole into memory, as [`crate::open_raster`] and as fast, with
    /// its per-dataset mask, which a [`RasterDataset`] does not hold. Overviews are left out. A
    /// remote file is downloaded once. A raster read through GDAL has no internal mask.
    pub fn open_whole(path: &str) -> Result<Self> {
        crate::dataset::open_raster_whole(path)
    }

    /// The whole full-resolution raster in memory, with its per-dataset mask, whichever way it
    /// was opened. Overviews are left out. A raster already in memory is not copied. From a file,
    /// [`LazyRaster::open_whole`] is faster.
    pub fn into_memory(mut self) -> Result<Self> {
        let mask = self.read_mask(Window::full(self.width(), self.height()), None)?;
        let ds = match self.inner {
            Inner::Memory(ds) => Arc::unwrap_or_clone(ds),
            _ => {
                let mut ds = self.read()?;
                // A window read leaves out the items and named domains that describe the whole raster.
                ds.raster.metadata = self.metadata();
                match &self.inner {
                    Inner::Tiff(t) => ds.metadata_domains.extend(t.tags.metadata_domains.iter().cloned()),
                    Inner::Source(header, _) if matches!(header.driver, RasterDriver::GTiff | RasterDriver::Cog) => {
                        let named = header.metadata_domains.iter().filter(|(_, name, _)| !name.eq_ignore_ascii_case("IMAGE_STRUCTURE"));
                        ds.metadata_domains.extend(named.cloned());
                    }
                    _ => {}
                }
                ds
            }
        };
        match mask {
            Some(mask) => Self::from_masked_dataset(ds, mask),
            None => Ok(Self::from(ds)),
        }
    }

    /// Whether the raster has a per-dataset mask (GDAL's `GMF_PER_DATASET`): a GeoTIFF's
    /// internal mask, or a `.msk` sidecar.
    pub fn has_mask(&self) -> bool {
        self.sidecar_mask.is_some()
            || match &self.inner {
                Inner::Source(_, source) => source.has_mask(),
                Inner::Tiff(t) => mask_for_image(&t.masks, &t.levels[0]).is_some(),
                _ => false,
            }
    }

    /// Whether the per-dataset mask is a `.msk` sidecar (GDAL's external mask).
    pub(crate) fn has_sidecar_mask(&self) -> bool {
        self.sidecar_mask.is_some()
    }

    /// Tile archive writers cannot retain a dataset mask or an explicit one.
    fn refuse_masked_tile_archive(&self, driver: Option<RasterDriver>, options: &crate::RasterWriteOptions) -> Result<()> {
        if matches!(driver, Some(RasterDriver::PMTiles | RasterDriver::MBTiles)) && (self.has_mask() || options.mask.is_some()) {
            return Err(Error::InvalidArgument("tile archive writes do not preserve dataset masks; use an explicit alpha band".into()));
        }
        Ok(())
    }

    /// Prepares inherited validity for an output window. GeoTIFF/COG retain
    /// per-dataset masks unless an explicit mask is supplied. Tile archives
    /// reject masked sources because their writers cannot retain that validity.
    /// Other formats keep their existing pixel/alpha/nodata serialization.
    pub fn prepare_output_mask(
        &mut self,
        filename: &str,
        options: &mut crate::RasterWriteOptions,
        window: Window,
        overview: Option<usize>,
    ) -> Result<()> {
        use crate::formats::RasterDriver;
        let driver = options.driver.or_else(|| RasterDriver::for_extension(filename));
        self.refuse_masked_tile_archive(driver, options)?;
        if options.mask.is_none() && matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog)) {
            options.mask = self.read_mask(window, overview)?;
        }
        Ok(())
    }

    /// Reads a window of the per-dataset mask, at full resolution or of an overview: 255 for
    /// valid pixels, 0 for invalid ones, row by row. `None` when the raster has no mask (for an
    /// overview without a mask of its own, the full-resolution mask is sampled by nearest
    /// neighbour, as GDAL does).
    pub fn read_mask(&mut self, window: Window, overview: Option<usize>) -> Result<Option<Vec<u8>>> {
        let _scope = self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        let (lw, lh) = self.level_size(overview)?;
        window.check(lw, lh)?;
        // An external overview is its own TIFF dataset. GDAL does not inherit
        // the base raster's mask when that dataset has no mask of its own.
        if let (Some(ovr), Some(i)) = (&self.sidecar_ovr, overview) {
            let (size, idx) = ovr.levels[i];
            if let Some(m) = self.sidecar_mask.as_mut() {
                if ovr.has_internal_mask(i) {
                    return ovr.lock()?.read_level_mask(window, idx);
                }
                let Some(j) = m.overviews().iter().position(|s| *s == size) else { return Ok(None) };
                return m.read_window(window, &WindowOptions { bands: vec![1], overview: Some(j) }).map(|ds| Some(sidecar_mask_values(ds)));
            }
            return ovr.lock()?.read_mask(window, idx);
        }
        if let Inner::Tiff(t) = &mut self.inner
            && t.levels[overview.map_or(0, |i| i + 1)].external.is_some()
        {
            let level = overview.map_or(0, |i| i + 1);
            if let Some(m) = self.sidecar_mask.as_mut() {
                return read_ovr_level_mask_of_msk(t, m, window, level);
            }
            return read_tiff_mask(t, window, level);
        }
        if let Inner::Source(_, source) = &mut self.inner
            && let Some(i) = overview
            && !source.level_keeps_mask_flags(i + 1)
        {
            return source.read_mask(i + 1, window);
        }
        if let Some(m) = self.sidecar_mask.as_mut() {
            return read_sidecar_mask(m, window, (lw, lh)).map(Some);
        }
        if let Inner::Source(_, source) = &mut self.inner {
            return source.read_mask(overview.map_or(0, |i| i + 1), window);
        }
        let Inner::Tiff(t) = &mut self.inner else { return Ok(None) };
        read_tiff_mask(t, window, overview.map_or(0, |i| i + 1))
    }

    /// Whether overview `overview` (from 0) has a mask image of its own (GDAL's internal mask
    /// of an overview), rather than none. External `.ovr` levels are excluded; use
    /// [`Self::level_has_own_mask`] to include their own masks.
    pub fn has_overview_mask(&self, overview: usize) -> bool {
        let Inner::Tiff(t) = &self.inner else { return false };
        let Some(l) = t.levels.get(overview + 1) else { return false };
        l.external.is_none() && mask_for_image(&t.masks, l).is_some()
    }

    /// Reads a window of the per-dataset mask of the full-resolution image or of an overview as
    /// GDAL's band of that level has it (`GetMaskBand()`), which weights its resampled reads: an
    /// overview's own mask (an internal mask overview, the sidecar's overview of its size), else
    /// `None`, all valid, as is the full-resolution image without a mask. Unlike
    /// [`LazyRaster::read_mask`], an overview without a mask of its own does not sample the
    /// full-resolution mask.
    pub fn read_level_mask(&mut self, window: Window, overview: Option<usize>) -> Result<Option<Vec<u8>>> {
        let _scope = self.asset_policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        let Some(i) = overview else { return self.read_mask(window, None) };
        let (lw, lh) = self.level_size(overview)?;
        window.check(lw, lh)?;
        if let Some(ovr) = &self.sidecar_ovr {
            let (size, idx) = ovr.levels[i];
            if let Some(m) = self.sidecar_mask.as_mut() {
                if ovr.has_internal_mask(i) {
                    return ovr.lock()?.read_level_mask(window, idx);
                }
                let Some(j) = m.overviews().iter().position(|s| *s == size) else { return Ok(None) };
                return m.read_window(window, &WindowOptions { bands: vec![1], overview: Some(j) }).map(|ds| Some(sidecar_mask_values(ds)));
            }
            return ovr.lock()?.read_level_mask(window, idx);
        }
        if let Inner::Tiff(t) = &mut self.inner
            && t.levels[i + 1].external.is_some()
        {
            if let Some(m) = self.sidecar_mask.as_mut() {
                return read_ovr_level_mask_of_msk(t, m, window, i + 1);
            }
            return read_tiff_own_mask(t, window, i + 1);
        }
        if let Inner::Source(_, source) = &mut self.inner
            && !source.level_keeps_mask_flags(i + 1)
        {
            return source.read_own_mask(i + 1, window);
        }
        if let Some(m) = self.sidecar_mask.as_mut() {
            return read_sidecar_own_mask(m, window, (lw, lh));
        }
        match &mut self.inner {
            Inner::Source(_, source) if source.level_has_own_mask(i + 1) => source.read_own_mask(i + 1, window),
            Inner::Source(..) => Ok(None),
            Inner::Tiff(t) => read_tiff_own_mask(t, window, i + 1),
            Inner::Memory(_) => Ok(None),
        }
    }

    /// Whether overview `overview` has a per-dataset mask of its own, which
    /// [`LazyRaster::read_level_mask`] reads, rather than none.
    pub fn level_has_own_mask(&self, overview: usize) -> bool {
        let Some(&size) = self.overviews().get(overview) else { return false };
        if let Some(ovr) = &self.sidecar_ovr {
            return ovr.level_has_own_mask(overview, self.sidecar_mask.as_deref());
        }
        if let Inner::Source(_, source) = &self.inner
            && !source.level_keeps_mask_flags(overview + 1)
        {
            return source.level_has_own_mask(overview + 1);
        }
        if let Inner::Tiff(t) = &self.inner
            && let Some(i) = t.levels[overview + 1].external
        {
            if let Some(m) = &self.sidecar_mask {
                return ovr_has_internal_mask(t, overview + 1) || m.overviews().contains(&size);
            }
            return match (&t.ovr_mask, &t.ovr) {
                (Some(m), _) => (m.width(), m.height()) == size || m.overviews().contains(&size),
                (None, Some(ovr)) => mask_for_image(&ovr.masks, &ovr.levels[i]).is_some(),
                (None, None) => false,
            };
        }
        if let Some(m) = &self.sidecar_mask {
            return m.overviews().contains(&size);
        }
        match &self.inner {
            Inner::Tiff(_) => self.has_overview_mask(overview),
            Inner::Source(_, s) => s.level_has_own_mask(overview + 1),
            Inner::Memory(_) => false,
        }
    }

    /// Whether GDAL's band of overview `overview` reports the mask flags of full resolution when
    /// it has no mask of its own (an internal overview), rather than its own (an external
    /// overview, a dataset of its own).
    pub(crate) fn level_keeps_mask_flags(&self, overview: usize) -> bool {
        if self.sidecar_ovr.is_some() {
            return false;
        }
        match &self.inner {
            Inner::Tiff(t) => !t.levels.get(overview + 1).is_some_and(|l| l.external.is_some()),
            Inner::Source(_, s) => s.level_keeps_mask_flags(overview + 1),
            Inner::Memory(_) => true,
        }
    }

    /// The overviews (numbered as [`LazyRaster::overviews`]) of GDAL's band of a level, which
    /// `RasterIO` chooses among when it reads that band into a smaller buffer: every overview for
    /// full resolution. The first level of an external `.ovr` is that file's image, whose band
    /// has the file's other images as overviews, in their order there (GDAL's
    /// `GDALDefaultOverviews::GetOverview` in GDAL 3.13.3); other overviews have none.
    pub(crate) fn level_overviews(&self, overview: Option<usize>) -> Vec<usize> {
        let Some(i) = overview else { return (0..self.overviews().len()).collect() };
        if let Some(ovr) = &self.sidecar_ovr {
            return if ovr.levels.get(i).is_some_and(|(_, idx)| idx.is_none()) { ovr.first_level_overviews.clone() } else { Vec::new() };
        }
        match &self.inner {
            Inner::Tiff(t) if t.levels.get(i + 1).is_some_and(|l| l.external == Some(0)) => {
                let mut own: Vec<(usize, usize)> =
                    t.levels[1..].iter().enumerate().filter_map(|(j, l)| l.external.filter(|&k| k > 0).map(|_| (l.ifd, j))).collect();
                own.sort_unstable();
                own.into_iter().map(|(_, j)| j).collect()
            }
            Inner::Source(_, s) => s.level_band_overviews(i + 1),
            Inner::Tiff(_) | Inner::Memory(_) => Vec::new(),
        }
    }

    /// Whether the per-dataset mask band's levels are placed as the data levels of their sizes
    /// ([`LazyRaster::placed_level_pixel_map`]): not a `.msk` sidecar's, a TIFF of its own grid.
    pub(crate) fn mask_band_shares_placement(&self) -> bool {
        self.sidecar_mask.is_none()
    }

    /// The overviews of GDAL's per-dataset mask band (a band's `GetMaskBand()` when the dataset
    /// has a mask), largest first: the sidecar's overviews, or the levels of a GeoTIFF with an
    /// internal mask of their own. A mask read into another size chooses among these, and reads
    /// the full-resolution mask when there are none.
    pub(crate) fn mask_band_overviews(&self) -> Vec<(usize, usize)> {
        if let Some(m) = &self.sidecar_mask {
            return m.overviews();
        }
        if self.sidecar_ovr.is_some() {
            return Vec::new();
        }
        match &self.inner {
            Inner::Tiff(t) => (0..t.levels.len() - 1)
                .filter(|&i| t.levels[i + 1].external.is_none() && self.has_overview_mask(i))
                .map(|i| (t.levels[i + 1].width, t.levels[i + 1].height))
                .collect(),
            Inner::Source(_, s) => s.mask_band_overviews(),
            _ => Vec::new(),
        }
    }

    /// The first external overview of a `.msk` can itself have overviews, as for raster bands.
    pub(crate) fn mask_band_nested_overviews(&self, overview: usize) -> Vec<usize> {
        if let Some(m) = &self.sidecar_mask {
            return m.level_overviews(Some(overview));
        }
        if self.sidecar_ovr.is_some() {
            return Vec::new();
        }
        match &self.inner {
            Inner::Source(_, source) => source.mask_band_nested_overviews(overview),
            _ => Vec::new(),
        }
    }

    /// The bits of a sample of the per-dataset mask band as stored (GDAL's `NBITS`): 1 for a
    /// GeoTIFF's internal mask, the sidecar's bits; `None` for other sources.
    pub(crate) fn mask_band_bits(&self) -> Option<u16> {
        match (&self.sidecar_mask, &self.inner) {
            (Some(m), _) => m.sample_bits(),
            (None, Inner::Tiff(t)) if !t.masks.is_empty() => Some(1),
            (None, Inner::Source(_, s)) => s.mask_band_bits(),
            _ => None,
        }
    }

    /// Reads a window of GDAL's per-dataset mask band at full resolution or of its overview
    /// `overview` (numbered in [`LazyRaster::mask_band_overviews`]): 255 for valid pixels, 0 for
    /// invalid ones.
    pub(crate) fn read_mask_band(&mut self, window: Window, overview: Option<usize>, sampling: crate::WindowSampling) -> Result<Vec<u8>> {
        let all_valid = || vec![255; window.width * window.height];
        let Some(j) = overview else { return Ok(self.read_mask(window, None)?.unwrap_or_else(all_valid)) };
        if sampling == crate::WindowSampling::Integer
            && let Inner::Source(_, source) = &mut self.inner
            && let Some(mask) = source.read_mask_band_overview(window, j)?
        {
            return Ok(mask);
        }
        let size = *self.mask_band_overviews().get(j).ok_or_else(|| Error::InvalidArgument(format!("no mask overview {j}")))?;
        if let Some(m) = self.sidecar_mask.as_mut() {
            return read_sidecar_own_mask(m, window, size)?.ok_or_else(|| Error::InvalidData("missing sidecar mask overview".into()));
        }
        let level = self
            .overviews()
            .iter()
            .position(|s| *s == size)
            .ok_or_else(|| Error::InvalidData(format!("no overview of the mask overview's size {size:?}")))?;
        Ok(self.read_level_mask(window, Some(level))?.unwrap_or_else(all_valid))
    }

    /// The first overview's `RESAMPLING` item, which GDAL writes with the overviews it builds
    /// (`GTIFFBuildOverviewMetadata`), if any.
    pub fn overview_resampling(&mut self) -> Option<String> {
        self.level_resampling(0)
    }

    /// The resampling a COG records for the overviews it copies from this raster: the first
    /// overview's `RESAMPLING` item, else the `OVERVIEW_RESAMPLING` item of the full-resolution
    /// image's `IMAGE_STRUCTURE`, which a COG's overviews carry none of their own for (GDAL reports
    /// it as their `RESAMPLING`). Read from the file when asked for.
    pub(crate) fn copied_overview_resampling(&mut self) -> Option<String> {
        self.level_resampling(0).or_else(|| if self.sidecar_ovr.is_none() { self.tiff_base_overview_resampling() } else { None })
    }

    /// The `OVERVIEW_RESAMPLING` item of the `IMAGE_STRUCTURE` domain in the first image's
    /// `GDAL_METADATA` tag (COGs), if the raster is a GeoTIFF with overviews.
    fn tiff_base_overview_resampling(&mut self) -> Option<String> {
        let _scope = self.enter_asset_read().ok()?;
        let Inner::Tiff(t) = &mut self.inner else { return None };
        if t.levels.len() < 2 {
            return None;
        }
        t.decoder.seek_to_image(0).ok()?;
        t.current_ifd = 0;
        let xml = t.decoder.find_tag(Tag::Unknown(42112)).ok()??.into_string().ok()?;
        crate::drivers::gtiff_write::gdal_metadata_items(&xml)
            .into_iter()
            .find(|i| i.attr("domain") == Some("IMAGE_STRUCTURE") && i.attr("name") == Some("OVERVIEW_RESAMPLING"))
            .map(|i| i.text.trim().to_string())
    }

    /// A candidate overview's `RESAMPLING`, used by GDAL 3.13.3's best-overview selection.
    pub(crate) fn level_resampling(&mut self, overview: usize) -> Option<String> {
        let _scope = self.enter_asset_read().ok()?;
        if let Some(ovr) = &self.sidecar_ovr {
            let idx = ovr.levels.get(overview)?.1;
            return ovr.reader.lock().ok()?.tiff_level_resampling(idx);
        }
        if let Inner::Source(_, source) = &mut self.inner {
            return source.level_resampling(overview);
        }
        self.tiff_level_resampling(Some(overview))
    }

    /// A TIFF level's `RESAMPLING` item (`None` for IFD 0, `Some(k)` for overview `k`).
    fn tiff_level_resampling(&mut self, overview: Option<usize>) -> Option<String> {
        let Inner::Tiff(t) = &mut self.inner else { return None };
        let index = overview.map_or(0, |k| k + 1);
        let level = t.levels.get(index)?;
        if let Some(value) = &level.resampling {
            return value.clone();
        }
        let (external, ifd) = (level.external, level.ifd);
        let value = (|| {
            // An external overview uses its own TIFF dataset's metadata.
            let t = match (external, t.ovr.as_mut()) {
                (Some(i), Some(ovr)) => {
                    let ifd = ovr.levels.get(i)?.ifd;
                    ovr.decoder.seek_to_image(ifd).ok()?;
                    ovr.current_ifd = ifd;
                    ovr
                }
                _ => {
                    t.decoder.seek_to_image(ifd).ok()?;
                    t.current_ifd = ifd;
                    &mut *t
                }
            };
            overview_resampling_metadata(&mut t.decoder).ok()
        })()?;
        t.levels[index].resampling = Some(value.clone());
        value
    }

    /// [`WindowSource::read_resampled`] of a raster another driver reads; `None` for others.
    pub(crate) fn source_read_resampled(&mut self, options: &crate::ResampledReadOptions) -> Result<Option<RasterData>> {
        self.source_read_resampled_as(options, None)
    }

    /// Forwards the type of the caller's buffer through virtual and shared sources.
    pub(crate) fn source_read_resampled_as(
        &mut self,
        options: &crate::ResampledReadOptions,
        buffer_type: Option<DataType>,
    ) -> Result<Option<RasterData>> {
        match &mut self.inner {
            Inner::Source(_, source) => source.read_resampled_as(options, buffer_type),
            _ => Ok(None),
        }
    }

    /// A raster read by window by `source`, described by `header` (a dataset without pixels).
    pub(crate) fn from_source(header: RasterDataset, source: Box<dyn WindowSource>) -> Self {
        Self {
            inner: Inner::Source(Arc::new(header), source),
            sidecar_mask: None,
            sidecar_ovr: None,
            asset_policy: crate::stac::AssetReadPolicy::current(),
        }
    }

    /// Wraps an archive of image tiles (PMTiles, MBTiles), its zoom levels as overviews.
    #[cfg(feature = "tiles")]
    pub(crate) fn from_tiles(t: crate::tiles::raster::TileRaster) -> Self {
        Self::from_source(t.header(), Box::new(t))
    }
}

impl From<RasterDataset> for LazyRaster {
    /// Wraps a raster in memory, so that it is read by window like a lazy one.
    fn from(ds: RasterDataset) -> Self {
        Self {
            inner: Inner::Memory(Arc::new(ds)),
            sidecar_mask: None,
            sidecar_ovr: None,
            asset_policy: crate::stac::AssetReadPolicy::current(),
        }
    }
}

/// Prefer matching flags; retain a unique size-matching legacy first-image mask when flags disagree.
fn mask_for_image<'a>(masks: &'a [crate::tiff_mask::MaskImage], image: &Level) -> Option<&'a crate::tiff_mask::MaskImage> {
    let same_size = |m: &&crate::tiff_mask::MaskImage| (m.width, m.height) == (image.width, image.height);
    masks.iter().filter(same_size).find(|m| m.overview == image.reduced).or_else(|| {
        if image.ifd != 0 || !image.reduced {
            return None;
        }
        let mut matches = masks.iter().filter(same_size);
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    })
}

/// Whether level `level` of `t`, an image of its `.ovr`, has an internal mask of its own. When it
/// has none and the base raster has a `.msk` sidecar, GDAL's band of that level takes the
/// sidecar's overview of its size as its mask (from the `.msk`'s own overviews or its
/// `.msk.ovr`), or no mask (all valid) when the sidecar has no overview of that size: the
/// overview dataset's mask file is then never looked for (`.ovr.msk`; GDAL 3.13.2,
/// `GDALDefaultOverviews::HaveMaskFile` for an overview of a base with a mask file).
fn ovr_has_internal_mask(t: &TiffRaster, level: usize) -> bool {
    match (t.levels.get(level).and_then(|l| l.external), &t.ovr) {
        (Some(i), Some(ovr)) => mask_for_image(&ovr.masks, &ovr.levels[i]).is_some(),
        _ => false,
    }
}

/// The mask of level `level` of `t`, an image of its `.ovr`, when the base raster has the `.msk`
/// sidecar `m`, as GDAL's band of that level has it: the image's internal mask, else the
/// sidecar's overview of the level's size (never its full-resolution mask, which a level of the
/// base's size does not take), else none (all valid).
fn read_ovr_level_mask_of_msk(t: &mut TiffRaster, m: &mut LazyRaster, window: Window, level: usize) -> Result<Option<Vec<u8>>> {
    if ovr_has_internal_mask(t, level)
        && let (Some(i), Some(ovr)) = (t.levels[level].external, t.ovr.as_mut())
    {
        return read_tiff_own_mask(ovr, window, i);
    }
    let size = (t.levels[level].width, t.levels[level].height);
    let Some(i) = m.overviews().iter().position(|s| *s == size) else { return Ok(None) };
    m.read_window(window, &WindowOptions { bands: vec![1], overview: Some(i) }).map(|ds| Some(sidecar_mask_values(ds)))
}

/// A TIFF level's own mask, then its full-resolution mask as a nearest fallback.
fn read_tiff_mask(t: &mut TiffRaster, window: Window, level: usize) -> Result<Option<Vec<u8>>> {
    if let Some(i) = t.levels[level].external
        && let Some(ovr) = t.ovr.as_mut()
    {
        if let Some(mask) = t.ovr_mask.as_mut() {
            return read_sidecar_mask(mask, window, (ovr.levels[i].width, ovr.levels[i].height)).map(Some);
        }
        return read_tiff_mask(ovr, window, i);
    }
    let (lw, lh) = (t.levels[level].width, t.levels[level].height);
    let (fw, fh) = (t.levels[0].width, t.levels[0].height);
    let w = (window.x, window.y, window.width, window.height);
    let limit = t.limits.chunk_bytes;
    // The masks are borrowed, not copied with their chunk tables.
    let own = mask_for_image(&t.masks, &t.levels[level]);
    let reader = t.decoder.inner();
    if let Some(m) = own {
        return crate::tiff_mask::read_mask(reader, m, w, limit).map(Some);
    }
    let Some(full) = mask_for_image(&t.masks, &t.levels[0]) else { return Ok(None) };
    // Nearest neighbour from the full-resolution mask.
    let (sx, sy) = (fw as f64 / lw as f64, fh as f64 / lh as f64);
    let col = |c: usize| (((c as f64 + 0.5) * sx) as usize).min(fw - 1);
    let row = |r: usize| (((r as f64 + 0.5) * sy) as usize).min(fh - 1);
    let (c0, c1) = (col(window.x), col(window.x + window.width - 1));
    let (r0, r1) = (row(window.y), row(window.y + window.height - 1));
    let src = crate::tiff_mask::read_mask(reader, full, (c0, r0, c1 - c0 + 1, r1 - r0 + 1), limit)?;
    let sw = c1 - c0 + 1;
    let mut out = Vec::new();
    crate::dataset::fallible::reserve(&mut out, crate::dataset::fallible::len(&[window.width, window.height], "the mask")?, "the mask")?;
    for r in window.y..window.y + window.height {
        for c in window.x..window.x + window.width {
            out.push(src[(row(r) - r0) * sw + col(c) - c0]);
        }
    }
    Ok(Some(out))
}

/// A TIFF level's own mask, as GDAL's band of that level has it (see
/// [`LazyRaster::read_level_mask`]): `None` for an overview without one.
fn read_tiff_own_mask(t: &mut TiffRaster, window: Window, level: usize) -> Result<Option<Vec<u8>>> {
    if let Some(i) = t.levels[level].external
        && let Some(ovr) = t.ovr.as_mut()
    {
        if let Some(mask) = t.ovr_mask.as_mut() {
            return read_sidecar_own_mask(mask, window, (ovr.levels[i].width, ovr.levels[i].height));
        }
        return read_tiff_own_mask(ovr, window, i);
    }
    let w = (window.x, window.y, window.width, window.height);
    let limit = t.limits.chunk_bytes;
    let own = mask_for_image(&t.masks, &t.levels[level]);
    let reader = t.decoder.inner();
    own.map(|m| crate::tiff_mask::read_mask(reader, m, w, limit)).transpose()
}

/// Reads a window of a `.msk` sidecar's mask at a level of size `(lw, lh)` when the sidecar has
/// one of that size (its full-resolution mask or an overview); `None` otherwise.
fn read_sidecar_own_mask(m: &mut LazyRaster, window: Window, (lw, lh): (usize, usize)) -> Result<Option<Vec<u8>>> {
    let level = if (lw, lh) == (m.width(), m.height()) {
        None
    } else {
        match m.overviews().iter().position(|s| *s == (lw, lh)) {
            Some(i) => Some(i),
            None => return Ok(None),
        }
    };
    read_sidecar_mask(m, window, m.level_size(level)?).map(Some)
}

/// Total bytes held in memory when a source and its copied overviews are written whole: the base
/// raster, its mask when present, and each copied overview level together with its mask when
/// copied or generated. Returns `None` on overflow.
fn whole_copy_bytes(
    base: (usize, usize),
    bands: usize,
    sample_size: usize,
    base_mask: bool,
    levels: &[(usize, usize)],
    level_has_mask: impl Fn(usize) -> bool,
) -> Option<usize> {
    let pixel_bytes = bands.checked_mul(sample_size)?;
    let level_bytes = |(w, h): (usize, usize), with_mask: bool| -> Option<usize> {
        let pixels = w.checked_mul(h)?;
        let per_pixel = pixel_bytes.checked_add(usize::from(with_mask))?;
        pixels.checked_mul(per_pixel)
    };
    let mut total = level_bytes(base, base_mask)?;
    for (i, &size) in levels.iter().enumerate() {
        total = total.checked_add(level_bytes(size, level_has_mask(i))?)?;
    }
    Some(total)
}

/// Maps windows exactly as the nearest fallback in read_tiff_mask/read_sidecar_mask does.
fn full_mask_windows(windows: &[Window], (lw, lh): (usize, usize), (fw, fh): (usize, usize)) -> Vec<Window> {
    let (sx, sy) = (fw as f64 / lw as f64, fh as f64 / lh as f64);
    let col = |c: usize| (((c as f64 + 0.5) * sx) as usize).min(fw - 1);
    let row = |r: usize| (((r as f64 + 0.5) * sy) as usize).min(fh - 1);
    windows
        .iter()
        .map(|w| {
            let (x0, x1) = (col(w.x), col(w.x + w.width - 1));
            let (y0, y1) = (row(w.y), row(w.y + w.height - 1));
            Window::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1)
        })
        .collect()
}

fn prefetch_sidecar_own_masks(m: &mut LazyRaster, windows: &[Window], size: (usize, usize)) -> Result<()> {
    let overview = if (m.width(), m.height()) == size {
        None
    } else if let Some(i) = m.overviews().iter().position(|s| *s == size) {
        Some(i)
    } else {
        return Ok(());
    };
    m.prefetch_windows(windows, &WindowOptions { bands: vec![1], overview })
}

fn prefetch_sidecar_masks(m: &mut LazyRaster, windows: &[Window], size: (usize, usize)) -> Result<()> {
    if (m.width(), m.height()) == size || m.overviews().contains(&size) {
        return prefetch_sidecar_own_masks(m, windows, size);
    }
    let windows = full_mask_windows(windows, size, (m.width(), m.height()));
    m.prefetch_windows(&windows, &WindowOptions { bands: vec![1], overview: None })
}

/// The mask chunks touched by a bounded set of actual decoder windows.
fn mask_prefetch_ranges(mask: &crate::tiff_mask::MaskImage, windows: &[Window]) -> Vec<(u64, u64)> {
    let count = windows.iter().fold(0usize, |n, w| n.saturating_add(mask.chunk_count((w.x, w.y, w.width, w.height))));
    if count > MAX_PREFETCH_CHUNKS {
        return Vec::new();
    }
    windows.iter().flat_map(|w| mask.chunk_ranges((w.x, w.y, w.width, w.height))).collect()
}

/// A window read of a `.msk` sidecar's band as mask values: 255 valid, 0 not. A Byte band (as GDAL
/// writes masks); another type read through doubles.
fn sidecar_mask_values(ds: RasterDataset) -> Vec<u8> {
    match ds.raster.data {
        RasterData::U8(v) => v.into_iter().map(|b| if b != 0 { 255 } else { 0 }).collect(),
        other => other.to_f64_vec().into_iter().map(|v| if v != 0.0 { 255 } else { 0 }).collect(),
    }
}

/// Reads a window of a `.msk` sidecar's mask at a level of size `(lw, lh)`: the sidecar's own
/// overview of that size, else its full-resolution mask sampled by nearest neighbour, as GDAL
/// does. 255 for valid pixels, 0 for invalid ones.
fn read_sidecar_mask(m: &mut LazyRaster, window: Window, (lw, lh): (usize, usize)) -> Result<Vec<u8>> {
    if window.width == 0 || window.height == 0 {
        return Ok(Vec::new());
    }
    let opts = |overview| WindowOptions { bands: vec![1], overview };
    let to_mask = sidecar_mask_values;
    let (fw, fh) = (m.width(), m.height());
    if (lw, lh) == (fw, fh) {
        return m.read_window(window, &opts(None)).map(to_mask);
    }
    if let Some(i) = m.overviews().iter().position(|s| *s == (lw, lh)) {
        return m.read_window(window, &opts(Some(i))).map(to_mask);
    }
    let (sx, sy) = (fw as f64 / lw as f64, fh as f64 / lh as f64);
    let col = |c: usize| (((c as f64 + 0.5) * sx) as usize).min(fw - 1);
    let row = |r: usize| (((r as f64 + 0.5) * sy) as usize).min(fh - 1);
    let (c0, c1) = (col(window.x), col(window.x + window.width - 1));
    let (r0, r1) = (row(window.y), row(window.y + window.height - 1));
    let sw = c1 - c0 + 1;
    let src = to_mask(m.read_window(Window::new(c0, r0, sw, r1 - r0 + 1), &opts(None))?);
    let mut out = Vec::with_capacity(window.width * window.height);
    for r in window.y..window.y + window.height {
        for c in window.x..window.x + window.width {
            out.push(src[(row(r) - r0) * sw + col(c) - c0]);
        }
    }
    Ok(out)
}

/// Whether a stream starts with a TIFF or BigTIFF signature. Rewinds it.
fn is_tiff<R: Read + Seek>(r: &mut R) -> bool {
    let mut b = [0u8; 4];
    let ok = r.read_exact(&mut b).is_ok();
    let _ = r.seek(SeekFrom::Start(0));
    ok && matches!(&b, b"II*\0" | b"MM\0*" | b"II+\0" | b"MM\0+")
}

/// Whether `path` is a local file whose first bytes show a VRT.
fn is_local_vrt(path: &str) -> bool {
    matches!(Location::parse(path), Location::Local(p) if p.is_file())
        && crate::formats::identify(path).by_content.as_deref() == Some("VRT")
}

/// Cuts a window of some bands (numbered from 1) out of a raster in memory.
pub(crate) fn cut(r: &crate::raster::Raster, w: Window, bands: &[usize]) -> RasterData {
    macro_rules! cut {
        ($($v:ident),*) => {
            match &r.data {
                $(RasterData::$v(src) => {
                    let mut out = Vec::with_capacity(bands.len() * w.width * w.height);
                    for b in bands {
                        for row in w.y..w.y + w.height {
                            let start = (b - 1) * r.cols * r.rows + row * r.cols + w.x;
                            out.extend_from_slice(&src[start..start + w.width]);
                        }
                    }
                    RasterData::$v(out)
                })*
            }
        };
    }
    cut!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64)
}

/// A TIFF's bytes in memory, which more decoders can read at once to decode chunks in parallel.
#[derive(Clone)]
struct SharedBytes(std::sync::Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Where a TIFF's bytes come from.
enum Source {
    File(crate::vfs::NearSeek<crate::geotiff::FileCursor>),
    Memory(std::io::Cursor<SharedBytes>),
    #[cfg(remote)]
    Http(crate::http::RangeReader),
    /// A remote file whose bytes the caller fetches (see [`crate::sparse`]). Buffered so the
    /// decoder's many small reads do not each enter the sparse block store.
    Sparse(BufReader<SparseBlockReader>),
    /// A zip archive member read in place: stored, or seek-optimized (SOZip).
    Zip(Box<crate::vsi::sozip::MemberReader>),
}

/// A buffered TIFF read may read ahead within the current held block, never into the next
/// missing block. Direct SparseFile reads retain their multi-block request semantics.
struct SparseBlockReader {
    file: crate::sparse::SparseFile,
    block_size: u64,
}

impl SparseBlockReader {
    fn new(file: crate::sparse::SparseFile) -> Self {
        let block_size = file.block_size();
        Self { file, block_size }
    }
}

impl Read for SparseBlockReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // BufReader bypasses its buffer for larger explicit reads. Those bytes are genuinely
        // requested, so keep SparseFile's batched missing-range behavior for them.
        if buf.len() as u64 > self.block_size {
            return self.file.read(buf);
        }
        let pos = self.file.stream_position()?;
        let len = (self.block_size - pos % self.block_size).min(buf.len() as u64) as usize;
        self.file.read(&mut buf[..len])
    }
}

impl Seek for SparseBlockReader {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(position)
    }
}

impl Source {
    /// A remote file whose bytes the caller fetches, buffered by at most a block
    /// ([`SPARSE_BUFFER_BYTES`]).
    fn sparse(file: crate::sparse::SparseFile) -> Self {
        let capacity = file.block_size().min(SPARSE_BUFFER_BYTES as u64) as usize;
        Source::Sparse(BufReader::with_capacity(capacity, SparseBlockReader::new(file)))
    }

    /// Whether reading needs [`Source::prefetch`]: a source whose bytes the caller fetches.
    fn prefetches(&self) -> bool {
        match self {
            Source::Sparse(_) => true,
            #[cfg(remote)]
            Source::Http(_) => true,
            _ => false,
        }
    }

    /// Fetches byte ranges `(offset, length)` ahead of reading them, when that saves requests.
    #[cfg_attr(not(remote), allow(unused_variables))]
    fn prefetch(&self, ranges: &[(u64, u64)]) -> Result<()> {
        match self {
            Source::File(_) | Source::Memory(_) | Source::Zip(_) => Ok(()),
            #[cfg(remote)]
            Source::Http(r) => Ok(r.prefetch(ranges)?),
            Source::Sparse(r) => Ok(r.get_ref().file.prefetch(ranges)?),
        }
    }
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Source::File(f) => f.read(buf),
            Source::Memory(m) => m.read(buf),
            #[cfg(remote)]
            Source::Http(r) => r.read(buf),
            Source::Sparse(s) => s.read(buf),
            Source::Zip(z) => z.read(buf),
        }
    }
}

impl Seek for Source {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match self {
            Source::File(f) => f.seek(pos),
            Source::Memory(m) => m.seek(pos),
            #[cfg(remote)]
            Source::Http(r) => r.seek(pos),
            Source::Sparse(s) => s.seek(pos),
            Source::Zip(z) => z.seek(pos),
        }
    }
}

/// A definitive metadata answer, distinguishing an absent tag from an I/O/decoding error.
fn overview_resampling_metadata<R: Read + Seek>(decoder: &mut Decoder<R>) -> tiff::TiffResult<Option<String>> {
    let xml = decoder.find_tag(Tag::Unknown(42112))?.map(|value| value.into_string()).transpose()?;
    Ok(xml.and_then(|xml| {
        crate::drivers::gtiff_write::parse_gdal_band_metadata(&xml)
            .into_iter()
            .find(|(band, key, _)| *band == 0 && key == "RESAMPLING")
            .map(|(_, _, value)| value)
    }))
}

/// One image of a TIFF: the full-resolution image or an overview.
struct Level {
    /// BitsPerSample of this image, which can differ from the full-resolution image.
    bits: u16,
    /// The image's index in the file.
    ifd: usize,
    width: usize,
    height: usize,
    /// The image's own reduced-resolution bit, independent of its position in the file.
    reduced: bool,
    /// The tile or strip size.
    block: (usize, usize),
    /// Whether the image is stored in tiles (rather than strips).
    tiled: bool,
    /// The level of the `.ovr` file (see [`TiffRaster::ovr`]) this one is, rather than an image
    /// of this file.
    external: Option<usize>,
    /// The image's chunk tables, read by the level's first window read and reused by the next.
    tables: Option<Arc<ChunkTables>>,
    /// How the image's chunks are decoded, settled by the level's first window read that gets to
    /// decoding: `Some(None)` when the `tiff` crate decodes them itself.
    codec: Option<Option<Arc<crate::tiff_codecs::ChunkCodec>>>,
    /// How the image's chunks are stored, read by the level's first window read.
    storage: Option<Storage>,
    /// Cached GDAL RESAMPLING metadata, including absence, for repeated selection.
    resampling: Option<Option<String>>,
    /// Presence is known from the directory entry. Its out-of-line contents are loaded on demand.
    has_color_table: bool,
    color_table: Option<Arc<[[u8; 4]]>>,
}

/// How an image's chunks are stored: its PlanarConfiguration and Compression tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Storage {
    /// Band-interleaved (PlanarConfiguration 2) rather than pixel-interleaved.
    planar: bool,
    /// The TIFF compression code (1 when the tag is absent).
    compression: u16,
}

struct TiffRaster {
    decoder: Decoder<PatchedReader<Source>>,
    tags: Arc<GeoTags>,
    /// The bands reported: the samples per pixel, or 4 for CMYK read as RGBA.
    bands: usize,
    /// The samples per pixel of the file's images.
    samples: usize,
    alpha: Option<usize>,
    /// 8-bit CMYK, read as GDAL reads it: RGBA (see [`cmyk_to_rgba`]).
    cmyk: bool,
    /// The type of the samples, or of their parts when they are complex.
    data_type: DataType,
    /// Complex samples (see [`sample_type`]): `bands` counts their real and imaginary parts.
    complex: bool,
    /// `BitsPerSample` of the full-resolution image.
    bits: u16,
    /// The full-resolution image's Compression tag code (1 when the tag is absent).
    compression: u16,
    /// The full-resolution image's PhotometricInterpretation tag.
    photometric: u16,
    /// Whether the full-resolution image is band-interleaved (PlanarConfiguration 2).
    planar: bool,
    geo_transform: [f64; 6],
    /// The full-resolution image, then the overviews, largest first.
    levels: Vec<Level>,
    /// GDAL's internal masks (of the full-resolution image and of overviews).
    masks: Vec<crate::tiff_mask::MaskImage>,
    /// The index of the image the decoder is on.
    current_ifd: usize,
    /// Keeps a file extracted from an archive.
    _local: Option<vfs::LocalPath>,
    /// The local file path, used for output alias checks and sidecar discovery.
    file: Option<std::path::PathBuf>,
    /// The local backing container of an in-place `/vsisubfile/`, used for overwrite alias checks
    /// without enabling sidecar discovery on the container file.
    backing_file: Option<std::path::PathBuf>,
    /// The opening scope's sidecar permission, retained when the reader moves to a worker.
    sidecars_allowed: bool,
    /// Reopening and native archive alias information for an in-place ZIP member.
    zip: Option<crate::vsi::sozip::MemberReopen>,
    /// The decoders' limits.
    limits: TiffReadLimits,
    /// The length of the TIFF, in bytes.
    file_len: u64,
    /// The files [`LazyRaster::file_list`] lists: the TIFF as it was named, and the sidecars read.
    files: Vec<String>,
    /// The external overviews (`.ovr` file) of a file without internal ones.
    ovr: Option<Box<TiffRaster>>,
    /// The external overview dataset's per-dataset `.ovr.msk`, if present.
    ovr_mask: Option<Box<LazyRaster>>,
    /// Whether the `.ovr.msk` is still to be looked for ([`TiffRaster::attach_ovr_mask`]).
    ovr_mask_pending: bool,
    /// The identity of this open reader in [`crate::block_cache`]: its chunks are keyed by it, not
    /// by the file's path, so that a file replaced under another reader is never read from the
    /// first one's chunks.
    cache_handle: u64,
    /// The decoders that decode chunks in parallel, kept between window reads (see
    /// [`crate::geotiff::DecoderPool`]).
    workers: Arc<crate::geotiff::DecoderPool<PatchedReader<Source>>>,
}

impl Drop for TiffRaster {
    fn drop(&mut self) {
        crate::geotiff::release_tiles(crate::block_cache::take_handle(self.cache_handle));
    }
}

/// What more decoders of a TIFF read: its local file, or its bytes in memory.
enum Reopened {
    File(crate::geotiff::FileCursor),
    Memory(SharedBytes),
    Zip(crate::vsi::sozip::MemberReopen),
    /// A remote file whose bytes the caller fetches: the chunks were prefetched before decoding.
    /// Quiet ([`crate::sparse::SparseFile::quiet`]): a decoder that cannot be opened is done
    /// without.
    Sparse(crate::sparse::SparseFile),
    /// A remote file read over HTTP: the chunks were prefetched before decoding.
    #[cfg(remote)]
    Http(crate::http::RangeReader),
}

fn tiff_err(e: tiff::TiffError) -> Error {
    match e {
        tiff::TiffError::LimitsExceeded => Error::ResourceLimit("TIFF: decoding limits exceeded (see TiffReadLimits)".into()),
        tiff::TiffError::IoError(e)
            if e.kind() == std::io::ErrorKind::OutOfMemory
                || crate::error::is_http_io(&e)
                || e.get_ref().is_some_and(|e| e.is::<crate::sparse::NotFetched>()) =>
        {
            Error::Io(e)
        }
        e => Error::InvalidData(format!("TIFF: {e}")),
    }
}

/// Whether a level's geotransform `level` places it apart from `scaled`, the full resolution's
/// transform scaled to the level's size, and is not rotated: a GeoZarr multiscales level whose
/// own `spatial:transform` is offset from the full resolution's. Placed as scaled to within
/// rounding (a transform from a `spatial:bbox`, or decimals that round otherwise than the scaled
/// product) is not apart: within a billionth of a level pixel, and a few units in the last place
/// of each term (an origin of millions of metres).
pub(crate) fn placed_apart(level: &[f64; 6], scaled: &[f64; 6]) -> bool {
    if [level[2], level[4], scaled[2], scaled[4]] != [0.0; 4] {
        return false;
    }
    let pixel = 1e-9 * level[1].abs().max(level[5].abs());
    !level.iter().zip(scaled).all(|(l, s)| (l - s).abs() <= pixel + 16.0 * f64::EPSILON * l.abs().max(s.abs()))
}

/// The external TIFF pyramid of a local raster (`dem.flt.ovr`, `dem.tif.ovr`).
pub(crate) fn ovr_path(file: &std::path::Path) -> std::path::PathBuf {
    let mut path = file.as_os_str().to_owned();
    path.push(".ovr");
    path.into()
}

#[cfg(test)]
thread_local! {
    /// Count of `.ovr` sidecar existence checks performed on the current thread, for tests.
    static OVR_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The `.ovr` image a level read from a `.ovr` comes from: `(true, IFD)`, IFD 0 for `None` and the
/// image of the `.ovr`'s overview `k` for `Some(k)`, which tells levels of one size apart.
pub(crate) fn ovr_level_ifd(reader: &Mutex<LazyRaster>, level: Option<usize>) -> Option<(bool, usize)> {
    match level {
        None => Some((true, 0)),
        Some(k) => reader.lock().ok()?.tiff_overview_ifd(k).map(|(_, ifd)| (true, ifd)),
    }
}

/// Opens a matching TIFF overview sidecar without looking for another pyramid beside it.
///
/// Missing, unreadable, corrupt, or band/type-mismatched `.ovr` files return `Ok(None)`.
/// Security and resource-limit refusals ([`Error::is_resource_refusal`], including
/// `TERRIO_MAX_DECLARED_BYTES`, `TERRIO_MAX_BANDS`, and `TiffReadLimits`) are propagated rather
/// than silently discarded, matching GeoTIFF `.tif.ovr` and `.msk` sidecar policy.
pub(crate) fn open_ovr(
    path: &std::path::Path,
    samples: (usize, DataType, bool),
    limits: impl FnOnce() -> Result<TiffReadLimits>,
) -> Result<Option<LazyRaster>> {
    #[cfg(test)]
    OVR_PROBES.with(|c| c.set(c.get() + 1));
    if !path.is_file() {
        return Ok(None);
    }
    let Ok(file) = std::fs::File::open(path) else { return Ok(None) };
    let source =
        Source::File(crate::vfs::NearSeek::with_capacity(crate::geotiff::LOCAL_READ_BUFFER_BYTES, crate::geotiff::FileCursor::new(file)));
    let mut ovr = match TiffRaster::new::<true>(source, None, limits()?) {
        Ok(ovr) => ovr,
        Err(error) if error.is_resource_refusal() => return Err(error),
        Err(_) => return Ok(None),
    };
    if (ovr.bands, ovr.data_type, ovr.complex) != samples {
        return Ok(None);
    }
    let first = &ovr.levels[0];
    crate::declared::check(first.width, first.height, ovr.bands, ovr.data_type, ovr.complex)?;
    ovr.file = Some(path.to_path_buf());
    ovr.files.push(path.to_string_lossy().into_owned());
    if Arc::make_mut(&mut ovr.tags).apply_sidecar_crs(path) {
        ovr.files.push(format!("{}.aux.xml", path.display()));
    }
    Ok(Some(LazyRaster {
        inner: Inner::Tiff(Box::new(ovr)),
        sidecar_mask: None,
        sidecar_ovr: None,
        asset_policy: crate::stac::AssetReadPolicy::current(),
    }))
}

/// One item of a named metadata domain of the dataset (`band` `None`) or a band (from 0). Keys
/// and domains match case-insensitively.
fn domain_item(domains: &[crate::dataset::MetadataDomain], band: Option<usize>, key: &str, domain: &str) -> Option<String> {
    domains
        .iter()
        .find(|(b, d, _)| *b == band && d.eq_ignore_ascii_case(domain))
        .and_then(|(_, _, items)| items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.clone()))
}

impl TiffRaster {
    /// Reads a local RPC sidecar lazily, without broadening the opening scope's permission.
    fn sidecar_rpc(&self) -> Result<Option<crate::ops::rpc::Rpc>> {
        if !self.sidecars_allowed || crate::config::sidecars_disabled() {
            return Ok(None);
        }
        match &self.file {
            Some(path) => crate::ops::rpc::rpc_sidecar(path),
            None => Ok(None),
        }
    }

    /// Opens a TIFF; without the CRS engine (`ENGINE` false), its CRS is only the EPSG code its
    /// GeoKeys name.
    fn new<const ENGINE: bool>(mut source: Source, local: Option<vfs::LocalPath>, limits: TiffReadLimits) -> Result<Self> {
        let zip = match &source {
            Source::Zip(member) => member.reopen(),
            _ => None,
        };
        let uploaded = matches!(&source, Source::Memory(_));
        let tags = if ENGINE { try_read_geo_tags_from(&mut source) } else { crate::geotiff::try_read_geo_tags_epsg_only(&mut source) }
            .map_err(|error| {
                // Invalid metadata is malformed input regardless of its source. An immutable
                // buffer's EOF is malformed too; live EOF errors retain their I/O causes.
                if error.kind() == std::io::ErrorKind::InvalidData || (uploaded && error.kind() == std::io::ErrorKind::UnexpectedEof) {
                    Error::InvalidData(format!("TIFF: {error}"))
                } else {
                    Error::Io(error)
                }
            })?
            .ok_or_else(|| Error::InvalidData("not a TIFF file".into()))?;
        // A directory libtiff cannot read is refused here, before any pixel is decoded.
        tags.check_structure()?;
        let masks = crate::tiff_mask::find_masks(&mut source)?;
        let len = match &source {
            // A seek to the end would drop the buffer, and the header would be read again.
            Source::File(file) => file.get_ref().len()?,
            _ => source.seek(SeekFrom::End(0))?,
        };
        source.seek(SeekFrom::Start(0))?;
        let tiff_err = limits.error();
        // The caller's limits, within the file's bounds (see `TiffReadLimits::tiff_within`).
        let mut dec = Decoder::new(PatchedReader::new(source, &tags)).map_err(tiff_err)?.with_limits(limits.tiff_within(len));
        let (w, h) = dec.dimensions().map_err(tiff_err)?;
        crate::geotiff::check_open(&mut dec, tiff_err)?;
        let samples = dec.find_tag_unsigned::<u16>(Tag::SamplesPerPixel).map_err(tiff_err)?.unwrap_or(1).max(1) as usize;
        let (data_type, complex) = sample_type(&mut dec)?;
        let cmyk = reads_cmyk_as_rgba(&mut dec, samples, data_type)?;
        // A complex sample is two bands: its real and its imaginary parts.
        let bands = if cmyk { 4 } else { samples * if complex { 2 } else { 1 } };
        let alpha = dec
            .get_tag_u16_vec(Tag::ExtraSamples)
            .ok()
            .and_then(|samples| samples.last().copied())
            .is_some_and(|sample| matches!(sample, 1 | 2))
            .then_some(bands);
        let bits = dec.find_tag_unsigned_vec::<u16>(Tag::BitsPerSample).map_err(tiff_err)?.and_then(|v| v.first().copied()).unwrap_or(1);
        let reduced = dec.find_tag_unsigned::<u32>(Tag::NewSubfileType).ok().flatten().unwrap_or(0) & 1 != 0;
        let (cw, ch) = dec.chunk_dimensions();
        let tiled = dec.get_chunk_type() == tiff::decoder::ChunkType::Tile;
        let mut levels = vec![Level {
            bits,
            ifd: 0,
            reduced,
            width: w as usize,
            height: h as usize,
            block: (cw as usize, ch as usize),
            tiled,
            external: None,
            tables: None,
            codec: None,
            storage: None,
            resampling: None,
            has_color_table: !tags.color_table.is_empty(),
            color_table: None,
        }];
        let mut ifd = 1;
        while dec.more_images() && ifd < MAX_IMAGES {
            // Images the decoder cannot read (such as unusual masks) are skipped.
            if dec.seek_to_image(ifd).is_ok() {
                let subfile = dec.find_tag_unsigned::<u32>(Tag::NewSubfileType).ok().flatten().unwrap_or(0);
                let level_samples = dec.find_tag_unsigned::<u16>(Tag::SamplesPerPixel).ok().flatten().unwrap_or(1).max(1) as usize;
                let same_type = sample_type(&mut dec).is_ok_and(|t| t == (data_type, complex));
                // A reduced-resolution image that is not a transparency mask.
                if subfile & 1 == 1 && subfile & 4 == 0 && level_samples == samples && same_type {
                    let (ow, oh) = dec.dimensions().map_err(tiff_err)?;
                    let (cw, ch) = dec.chunk_dimensions();
                    let block = (cw as usize, ch as usize);
                    let tiled = dec.get_chunk_type() == tiff::decoder::ChunkType::Tile;
                    let bits = dec
                        .find_tag_unsigned_vec::<u16>(Tag::BitsPerSample)
                        .map_err(tiff_err)?
                        .and_then(|v| v.first().copied())
                        .unwrap_or(1);
                    levels.push(Level {
                        bits,
                        ifd,
                        reduced: subfile & 1 != 0,
                        width: ow as usize,
                        height: oh as usize,
                        block,
                        tiled,
                        external: None,
                        tables: None,
                        codec: None,
                        storage: None,
                        resampling: None,
                        has_color_table: bits <= 16
                            && dec
                                .image_ifd()
                                .find_entry(Tag::ColorMap)
                                .is_some_and(|entry| entry.field_type() == tiff::tags::Type::SHORT && entry.count() == 3 * (1u64 << bits)),
                        color_table: None,
                    });
                }
            }
            ifd += 1;
        }
        levels[1..].sort_by_key(|l| std::cmp::Reverse((l.width, l.height)));
        if ifd > 1 {
            dec.seek_to_image(0).map_err(tiff_err)?;
        }
        // As the in-memory reader does without georeferencing: unit pixels, with the image's
        // bottom at y = 0.
        let geo_transform = tags.corner_geo_transform().unwrap_or([0.0, 1.0, 0.0, h as f64, 0.0, -1.0]);
        // The decoder is back on the first image here.
        let compression = dec.find_tag_unsigned::<u16>(Tag::Compression).map_err(tiff_err)?.unwrap_or(1);
        let photometric = dec.find_tag_unsigned::<u16>(Tag::PhotometricInterpretation).map_err(tiff_err)?.unwrap_or(1);
        let planar = dec.find_tag_unsigned::<u16>(Tag::PlanarConfiguration).map_err(tiff_err)? == Some(2);
        Ok(Self {
            decoder: dec,
            tags: Arc::new(tags),
            bands,
            samples,
            alpha,
            cmyk,
            data_type,
            complex,
            bits,
            compression,
            photometric,
            planar,
            geo_transform,
            levels,
            masks,
            current_ifd: 0,
            _local: local,
            file: None,
            backing_file: None,
            sidecars_allowed: !crate::config::sidecars_disabled(),
            zip,
            limits,
            file_len: len,
            files: Vec::new(),
            ovr: None,
            ovr_mask: None,
            ovr_mask_pending: false,
            cache_handle: crate::block_cache::new_handle(),
            workers: Arc::new(Default::default()),
        })
    }

    /// Takes the images of a GDAL `.ovr` file as overviews, as GDAL does when the TIFF has none
    /// of its own, when they have the TIFF's bands and type.
    /// Attaches an `.ovr` sidecar's images as the overviews, and looks for its `.ovr.msk` with
    /// `probe_mask` (else [`TiffRaster::attach_ovr_mask`] does).
    fn attach_ovr(&mut self, path: &std::path::Path, probe_mask: bool) -> Result<()> {
        if self.levels.len() > 1 {
            return Ok(());
        }
        let Some(view) = open_ovr(path, (self.bands, self.data_type, self.complex), || Ok(self.limits))? else { return Ok(()) };
        let files = view.file_list().unwrap_or_else(|_| vec![path.to_string_lossy().into_owned()]);
        let Inner::Tiff(ovr) = view.inner else { unreachable!() };
        for (i, l) in ovr.levels.iter().enumerate() {
            // GDAL accepts all matching-band/type images, including irregular,
            // equal-sized and larger images; there is no reduction-factor gate.
            // Read through the `.ovr`'s own levels, which keep their tables.
            self.levels.push(Level {
                bits: l.bits,
                ifd: l.ifd,
                reduced: l.reduced,
                width: l.width,
                height: l.height,
                block: l.block,
                tiled: l.tiled,
                external: Some(i),
                tables: None,
                codec: None,
                storage: None,
                resampling: None,
                has_color_table: l.has_color_table,
                color_table: None,
            });
        }
        self.levels[1..].sort_by_key(|l| std::cmp::Reverse((l.width, l.height)));
        // Listed after the TIFF, as GDAL lists it.
        let at = self.files.len().min(1);
        self.files.splice(at..at, files);
        self.ovr = Some(ovr);
        self.ovr_mask_pending = true;
        if probe_mask {
            self.attach_ovr_mask()?;
        }
        Ok(())
    }

    /// Looks for the `.ovr.msk` of the attached `.ovr`, with the same sidecar-mask policy as a
    /// local base TIFF: only when an external overview was actually opened.
    fn attach_ovr_mask(&mut self) -> Result<()> {
        self.ovr_mask_pending = false;
        let Some(ovr) = self.ovr.take() else { return Ok(()) };
        let name = ovr.files.first().cloned().unwrap_or_default();
        let mut view = LazyRaster {
            inner: Inner::Tiff(ovr),
            sidecar_mask: None,
            sidecar_ovr: None,
            asset_policy: crate::stac::AssetReadPolicy::current(),
        };
        let found = view.find_sidecar_mask(&name);
        let mask = view.sidecar_mask.take();
        let Inner::Tiff(ovr) = view.inner else { unreachable!() };
        self.ovr = Some(ovr);
        found?;
        if let Some(mask) = mask {
            // Listed after the `.ovr`.
            let at = self.files.iter().position(|f| *f == name).map_or(self.files.len(), |i| i + 1);
            self.files.splice(at..at, mask.file_list()?);
            self.ovr_mask = Some(mask);
        }
        Ok(())
    }

    fn tags_at_level(&self, level: usize) -> &GeoTags {
        match (self.levels[level].external, self.ovr.as_ref()) {
            (Some(i), Some(ovr)) => ovr.tags_at_level(i),
            _ => &self.tags,
        }
    }

    fn overview_color_table(&mut self, level: usize) -> Result<Arc<[[u8; 4]]>> {
        let image = &self.levels[level];
        if let (Some(i), Some(ovr)) = (image.external, self.ovr.as_mut()) {
            return ovr.overview_color_table(i);
        }
        if level == 0 {
            return Ok(Arc::from(self.tags.color_table.as_slice()));
        }
        if let Some(colors) = &image.color_table {
            return Ok(colors.clone());
        }
        if !image.has_color_table {
            return Ok(Arc::from([]));
        }
        let ifd = image.ifd;
        let error = self.limits.error();
        if self.current_ifd != ifd {
            self.decoder.seek_to_image(ifd).map_err(error)?;
            self.current_ifd = ifd;
        }
        let map = self.decoder.get_tag_u16_vec(Tag::ColorMap).map_err(error)?;
        let colors: Arc<[[u8; 4]]> = crate::geotiff::decode_color_map(&map).into();
        self.levels[level].color_table = Some(colors.clone());
        Ok(colors)
    }

    /// One dataset metadata item of a domain, as GDAL's `GetMetadataItem(key, domain)` returns it
    /// (GDAL 3.13.3): the default domain (`""`) holds the `GDAL_METADATA` and `TIFFTAG_*` items,
    /// `IMAGE_STRUCTURE` the storage ones (`COMPRESSION`, `INTERLEAVE`), `RPC` the rational
    /// polynomial coefficients. Keys match case-insensitively.
    fn metadata_item(&self, key: &str, domain: &str) -> Option<String> {
        if domain.is_empty() {
            self.tags.metadata.iter().chain(&self.tags.tiff_tag_items).find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.clone())
        } else if domain.eq_ignore_ascii_case("IMAGE_STRUCTURE") {
            match key.to_ascii_uppercase().as_str() {
                "COMPRESSION" if self.compression == 7 && self.photometric == 6 => Some("YCbCr JPEG".into()),
                "COMPRESSION" => crate::geotiff::compression_name(self.compression).map(str::to_string),
                // GDAL reports BAND for a band-interleaved image and for a single-band one.
                "INTERLEAVE" => Some(if self.planar || self.samples == 1 { "BAND" } else { "PIXEL" }.to_string()),
                _ => None,
            }
        } else if domain.eq_ignore_ascii_case("RPC") {
            let sidecar = if self.tags.rpc.is_none() { self.sidecar_rpc().ok().flatten().map(|rpc| rpc.to_tiff_tag()) } else { None };
            let rpc = self.tags.rpc.as_ref().or(sidecar.as_ref())?;
            crate::ops::compare::rpc_items(rpc).into_iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
        } else {
            domain_item(&self.tags.metadata_domains, None, key, domain)
        }
    }

    /// One band metadata item of a domain, as GDAL's band `GetMetadataItem(key, domain)` returns
    /// it (GDAL 3.13.3; band from 1): the default domain holds the `GDAL_METADATA` tag's band
    /// items (with a `.aux.xml` sidecar's over them, as GDAL 3.13.2 reads them), `IMAGE_STRUCTURE`
    /// the stored width (`NBITS`, when the samples are narrower than their unsigned type). Signed
    /// 8-bit bands use `DataType::I8`, as GDAL 3.13.3 does.
    fn band_metadata_item(&self, band: usize, key: &str, domain: &str) -> Option<String> {
        if domain.is_empty() {
            // The tag's band items, with a sidecar's set over them.
            let index = if self.complex { (band - 1) / 2 } else { band - 1 };
            let items = self.tags.band_properties.get(index).map(|b| b.items.as_slice()).unwrap_or_default();
            items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.clone())
        } else if domain.eq_ignore_ascii_case("IMAGE_STRUCTURE") {
            match key.to_ascii_uppercase().as_str() {
                "NBITS" => {
                    let width = self.data_type.size_bytes() as u16 * 8;
                    (crate::dataset::nbits_capable(self.data_type) && self.bits > 0 && self.bits < width).then(|| self.bits.to_string())
                }
                _ => None,
            }
        } else {
            domain_item(&self.tags.metadata_domains, Some(if self.complex { (band - 1) / 2 } else { band - 1 }), key, domain)
        }
    }

    fn block_range(&mut self, band: usize, x: usize, y: usize, level: usize) -> Result<Option<(u64, u64)>> {
        let Some(image) = self.levels.get(level) else { return Ok(None) };
        let (width, height) = image.block;
        if width == 0 || height == 0 || x >= image.width.div_ceil(width) || y >= image.height.div_ceil(height) {
            return Ok(None);
        }
        if let Some(external) = image.external {
            return match self.ovr.as_mut() {
                Some(ovr) => ovr.block_range(band, x, y, external),
                None => Ok(None),
            };
        }
        let across = image.width.div_ceil(width);
        let rows = image.height.div_ceil(height);
        let ifd = image.ifd;
        let error = self.limits.error();
        if self.current_ifd != ifd {
            self.decoder.seek_to_image(ifd).map_err(error)?;
            self.current_ifd = ifd;
        }
        let storage = match self.levels[level].storage {
            Some(storage) => storage,
            None => {
                let storage = Storage {
                    planar: self.decoder.find_tag_unsigned::<u16>(Tag::PlanarConfiguration).map_err(error)? == Some(2),
                    compression: self.decoder.find_tag_unsigned::<u16>(Tag::Compression).map_err(error)?.unwrap_or(1),
                };
                self.levels[level].storage = Some(storage);
                storage
            }
        };
        let plane = if storage.planar { (band - 1) / if self.complex { 2 } else { 1 } } else { 0 };
        let Some(index) =
            plane.checked_mul(rows).and_then(|v| v.checked_add(y)).and_then(|v| v.checked_mul(across)).and_then(|v| v.checked_add(x))
        else {
            return Ok(None);
        };
        if self.levels[level].tables.is_none() {
            self.levels[level].tables = Some(Arc::new(ChunkTables::read(&mut self.decoder).map_err(error)?));
        }
        Ok(self.levels[level].tables.as_ref().and_then(|tables| tables.get(index)))
    }

    /// Reads a window of some bands (numbered from 1) of a level, band-major: CMYK read as GDAL
    /// reads it, as RGBA.
    fn read_with_cancel(
        &mut self,
        level: usize,
        w: Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        if let Some(c) = cancel {
            c.check()?;
        }
        // A level of an external `.ovr` is read from it.
        if let Some(i) = self.levels[level].external
            && let Some(ovr) = self.ovr.as_mut()
        {
            return ovr.read_with_cancel(i, w, bands, cancel);
        }
        if !self.cmyk {
            return self.read_samples(level, w, bands, true, cancel);
        }
        // GDAL reads 8-bit CMYK through its RGBA bands, never by its multi-threaded read: it keeps
        // the chunks of any read.
        let RasterData::U8(cmyk) = self.read_samples(level, w, &[1, 2, 3, 4], false, cancel)? else {
            return Err(Error::InvalidData("CMYK samples that are not bytes".into()));
        };
        cmyk_to_rgba(&cmyk, w.width * w.height, bands)
    }

    /// Fetches the byte ranges of the chunks a window of some bands (numbered from 1) needs at a
    /// level, before [`TiffRaster::read`] decodes them: one sparse fetch round for the whole
    /// window instead of one per chunk. A strip the read streams by rows contributes only the
    /// uncompressed rows the window needs, so prefetching does not fetch the whole strip first.
    fn prefetch_windows(&mut self, level: usize, windows: &[Window], bands: &[usize]) -> Result<()> {
        // A level of an external `.ovr` is fetched from it.
        if let Some(i) = self.levels[level].external
            && let Some(ovr) = self.ovr.as_mut()
        {
            return ovr.prefetch_windows(i, windows, bands);
        }
        // CMYK is read as RGBA from all four samples, whatever bands were asked for.
        let bands = if self.cmyk { &[1, 2, 3, 4][..] } else { bands };
        let tiff_err = self.limits.error();
        let ifd = self.levels[level].ifd;
        let dec = &mut self.decoder;
        if !dec.inner().get_ref().prefetches() {
            return Ok(());
        }
        if self.current_ifd != ifd {
            dec.seek_to_image(ifd).map_err(tiff_err)?;
            self.current_ifd = ifd;
        }
        let (lw, lh) = (self.levels[level].width, self.levels[level].height);
        let planar = dec.find_tag_unsigned::<u16>(Tag::PlanarConfiguration).map_err(tiff_err)? == Some(2);
        let (cw, ch) = dec.chunk_dimensions();
        let (cw, ch) = (cw as usize, ch as usize);
        let across = lw.div_ceil(cw);
        let per_plane = across * lh.div_ceil(ch);
        let tables = match &self.levels[level].tables {
            Some(tables) => tables.clone(),
            None => {
                let tables = Arc::new(ChunkTables::read(dec).map_err(tiff_err)?);
                self.levels[level].tables = Some(tables.clone());
                tables
            }
        };
        // The chunks of the planes the requested bands are stored in.
        let parts = if self.complex { 2 } else { 1 };
        let mut planes: Vec<usize> = if planar { bands.iter().map(|b| (b - 1) / parts).collect() } else { vec![0] };
        planes.sort_unstable();
        planes.dedup();
        let compression = dec.find_tag_unsigned::<u16>(Tag::Compression).map_err(tiff_err)?.unwrap_or(1);
        // Match the row-streaming fallback in `read_samples`: a strip over the chunk limit whose rows
        // the window needs fit it is read row by row. Uncompressed rows are prefetched at their
        // offsets rather than as the strip's whole stored range.
        let spp = if planar { parts } else { self.samples * parts };
        let row_bytes = cw.checked_mul(spp).and_then(|n| n.checked_mul(self.data_type.size_bytes())).filter(|n| *n > 0);
        let strip_candidate = !self.complex && dec.get_chunk_type() == tiff::decoder::ChunkType::Strip;
        // The rows of a strip a window read can stream, as `read_samples` decides them: `(first
        // row in the strip, rows needed, row bytes, strip bytes)`. Its stored range gates this
        // below, once a missing candidate justifies reading the optional row-decoding tags.
        let strip_row_window = |idx: usize, w: &Window| {
            let row_bytes = row_bytes?;
            if !strip_candidate {
                return None;
            }
            let limit = self.limits.chunk_bytes as u64;
            let strip_index = idx % per_plane;
            let strip_y = strip_index * ch;
            let rows_in_strip = ch.min(lh - strip_y);
            let strip_bytes = (rows_in_strip as u64).checked_mul(row_bytes as u64)?;
            if strip_bytes <= limit {
                return None;
            }
            let first = w.y.max(strip_y);
            let end = (w.y + w.height).min(strip_y + rows_in_strip);
            if end <= first || (end - first) as u64 * row_bytes as u64 > limit {
                return None;
            }
            Some((first - strip_y, end - first, row_bytes, strip_bytes))
        };
        struct MissingChunk {
            window: usize,
            stored: (u64, u64),
            row_window: Option<(usize, usize, usize, u64)>,
        }
        let what = "the TIFF chunk list";
        let mut ranges = Vec::new();
        let mut missing = Vec::new();
        let chunks = windows.iter().fold(0usize, |n, w| {
            let rows = (w.y + w.height - 1) / ch - w.y / ch + 1;
            let cols = (w.x + w.width - 1) / cw - w.x / cw + 1;
            n.saturating_add(rows.saturating_mul(cols))
        });
        if planes.len().saturating_mul(chunks) > MAX_PREFETCH_CHUNKS {
            return Ok(());
        }
        crate::dataset::fallible::reserve(&mut missing, crate::dataset::fallible::len(&[planes.len(), chunks], what)?, what)?;
        crate::dataset::fallible::reserve(&mut ranges, crate::dataset::fallible::len(&[planes.len(), chunks], what)?, what)?;
        for &plane in &planes {
            for (window, w) in windows.iter().enumerate() {
                for ty in w.y / ch..=(w.y + w.height - 1) / ch {
                    for tx in w.x / cw..=(w.x + w.width - 1) / cw {
                        let idx = plane * per_plane + ty * across + tx;
                        if crate::block_cache::contains(self.cache_handle, ifd, idx as u32) {
                            continue;
                        }
                        if let Some(stored) = tables.get(idx).filter(|(_, count)| *count > 0) {
                            missing.push(MissingChunk { window, stored, row_window: strip_row_window(idx, w) });
                        }
                    }
                }
            }
        }
        // `read_samples` reads strips by rows only while their summed decoded bytes stay within
        // its factor of the chunk limit. Apply that gate per window read here too: over it, the
        // strips take the whole-chunk path and belong in this prefetch. Read the optional tags
        // only when a missing chunk can take that path, as the read does.
        let strip_rows = if missing.iter().any(|chunk| chunk.row_window.is_some()) {
            crate::tiff_strip_rows::Rows::of(dec, self.data_type, compression).map_err(tiff_err)?
        } else {
            None
        };
        let row_read = |chunk: &MissingChunk| {
            let (first, rows, row_bytes, strip_bytes) = chunk.row_window?;
            strip_rows?
                .reads_by_rows(chunk.stored, strip_bytes, self.file_len, self.limits.chunk_bytes as u64)
                .then_some((first, rows, row_bytes))
        };
        let row_within: Vec<bool> = if let Some(how) = strip_rows {
            let limit = self.limits.chunk_bytes as u64;
            (0..windows.len())
                .map(|window| {
                    let decoded = missing
                        .iter()
                        .filter(|chunk| chunk.window == window)
                        .filter_map(row_read)
                        .fold(0u64, |n, (first, rows, row_bytes)| {
                            n.saturating_add(((first + rows) as u64).saturating_mul(row_bytes as u64))
                        });
                    how.decodes_within(decoded, limit)
                })
                .collect()
        } else {
            vec![false; windows.len()]
        };
        for chunk in missing {
            if let Some((first, rows, row_bytes)) = row_read(&chunk).filter(|_| row_within[chunk.window]) {
                if compression == 1 {
                    let row_bytes = row_bytes as u64;
                    let offset = chunk.stored.0.saturating_add((first as u64).saturating_mul(row_bytes));
                    ranges.push((offset, (rows as u64).saturating_mul(row_bytes)));
                } else {
                    // A compressed row stream's byte prefix is unknown before decoding it; keep the
                    // public prefetch contract by registering its stored bytes rather than leaving
                    // a sparse read to stop at the first missing row-stream part.
                    ranges.push(chunk.stored);
                }
                continue;
            }
            ranges.push(chunk.stored);
        }
        crate::geotiff::check_stored_chunks(compression, ranges.iter().copied(), self.file_len)?;
        dec.inner().get_ref().prefetch(&ranges)
    }

    /// Fetches the byte ranges of a level's mask chunks a window needs: the level's own mask
    /// image, else the full-resolution mask sampled at the window as [`read_tiff_mask`] does.
    fn prefetch_mask_windows(&mut self, level: usize, windows: &[Window]) -> Result<()> {
        if let Some(i) = self.levels[level].external
            && let Some(ovr) = self.ovr.as_mut()
        {
            if let Some(mask) = self.ovr_mask.as_mut() {
                return prefetch_sidecar_masks(mask, windows, (ovr.levels[i].width, ovr.levels[i].height));
            }
            return ovr.prefetch_mask_windows(i, windows);
        }
        if !self.decoder.inner().get_ref().prefetches() {
            return Ok(());
        }
        let (lw, lh) = (self.levels[level].width, self.levels[level].height);
        let (fw, fh) = (self.levels[0].width, self.levels[0].height);
        let ranges = if let Some(mask) = mask_for_image(&self.masks, &self.levels[level]) {
            mask_prefetch_ranges(mask, windows)
        } else if let Some(mask) = mask_for_image(&self.masks, &self.levels[0]) {
            mask_prefetch_ranges(mask, &full_mask_windows(windows, (lw, lh), (fw, fh)))
        } else {
            Vec::new()
        };
        self.decoder.inner().get_ref().prefetch(&ranges)
    }

    fn prefetch_own_mask_windows(&mut self, level: usize, windows: &[Window]) -> Result<()> {
        if let Some(i) = self.levels[level].external
            && let Some(ovr) = self.ovr.as_mut()
        {
            if let Some(mask) = self.ovr_mask.as_mut() {
                return prefetch_sidecar_own_masks(mask, windows, (ovr.levels[i].width, ovr.levels[i].height));
            }
            return ovr.prefetch_own_mask_windows(i, windows);
        }
        if !self.decoder.inner().get_ref().prefetches() {
            return Ok(());
        }
        let ranges = mask_for_image(&self.masks, &self.levels[level]).map(|mask| mask_prefetch_ranges(mask, windows)).unwrap_or_default();
        self.decoder.inner().get_ref().prefetch(&ranges)
    }

    /// Reads a window of some samples (numbered from 1) of a level, band-major, as stored.
    /// `whole_uncached`: whether a whole read keeps its chunks out of the cache, as GDAL's
    /// multi-threaded read does (not for CMYK, which GDAL never reads that way).
    fn read_samples(
        &mut self,
        level: usize,
        w: Window,
        bands: &[usize],
        whole_uncached: bool,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        if let Some(c) = cancel {
            c.check()?;
        }
        // A window too large for any allocation is refused before its chunks are listed or fetched,
        // and so is one the process cannot hold: allocated beyond the usable memory, it would kill
        // the process as its pages are written.
        let len = bands
            .len()
            .checked_mul(w.width)
            .and_then(|n| n.checked_mul(w.height))
            .filter(|n| n.checked_mul(self.data_type.size_bytes()).is_some_and(|b| b <= isize::MAX as usize))
            .ok_or_else(|| {
                Error::InvalidArgument(format!("a window of {}x{} pixels in {} band(s) is too large", w.width, w.height, bands.len()))
            })?;
        crate::dataset::fallible::check_raster_buffer("a window", w.width, w.height, bands.len(), self.data_type)?;
        let tiff_err = self.limits.error();
        let ifd = self.levels[level].ifd;
        let (Storage { planar, compression }, tables) = self.level_chunks(level)?;
        let dec = &mut self.decoder;
        let (lw, lh) = (self.levels[level].width, self.levels[level].height);
        let (cw, ch) = dec.chunk_dimensions();
        let (cw, ch) = (cw as usize, ch as usize);
        let across = lw.div_ceil(cw);
        let per_plane = across * lh.div_ceil(ch);

        // The chunks to read, with the output bands each one fills: (chunk, [(sample, out band)]).
        // A complex sample's parts are two consecutive samples of the chunk: band `b` (from 1)
        // is part `(b - 1) % 2` of the plane (or sample) `(b - 1) / 2`.
        let parts = if self.complex { 2 } else { 1 };
        let planes: Vec<(usize, Vec<(usize, usize)>)> = if planar {
            bands.iter().enumerate().map(|(k, b)| ((b - 1) / parts, vec![((b - 1) % parts, k)])).collect()
        } else {
            vec![(0, bands.iter().enumerate().map(|(k, b)| (b - 1, k)).collect())]
        };
        let (rows, cols) = ((w.y + w.height - 1) / ch - w.y / ch + 1, (w.x + w.width - 1) / cw - w.x / cw + 1);
        let what = "the TIFF chunk list";
        let mut chunks = Vec::new();
        crate::dataset::fallible::reserve(&mut chunks, crate::dataset::fallible::len(&[planes.len(), rows, cols], what)?, what)?;
        for (plane, map) in &planes {
            for ty in w.y / ch..=(w.y + w.height - 1) / ch {
                for tx in w.x / cw..=(w.x + w.width - 1) / cw {
                    chunks.push((plane * per_plane + ty * across + tx, tx * cw, ty * ch, map));
                }
            }
        }
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        crate::dataset::fallible::reserve(&mut ranges, chunks.len(), what)?;
        ranges.extend(chunks.iter().filter_map(|(i, ..)| tables.get(*i)).filter(|(_, n)| *n > 0));
        // Compressed chunks whose stored bytes run past the end of the file: refused, as GDAL does,
        // before anything is fetched.
        crate::geotiff::check_stored_chunks(compression, ranges.iter().copied(), self.file_len)?;
        drop(ranges);

        // Missing (sparse) chunks read as nodata, or 0, as in GDAL.
        let mut out = nodata_filled(&self.tags, self.data_type, bands, parts, w.width * w.height, len)?;
        let spp = if planar { parts } else { self.samples * parts };
        // Chunks with data, and where they go.
        let mut wanted: Vec<u32> = Vec::new();
        crate::dataset::fallible::reserve(&mut wanted, chunks.len(), what)?;
        // A chunk can fill several output bands (a band asked for twice in a planar image).
        let mut targets: std::collections::HashMap<u32, Vec<ChunkTarget>> = std::collections::HashMap::new();
        targets.try_reserve(chunks.len()).map_err(|_| crate::dataset::fallible::out_of_memory(None, what))?;
        // GDAL's count of a read's blocks: those of the window, in each plane read; a chunk listed
        // twice (a band asked twice) counts once.
        let blocks_beyond_one = chunks.first().is_some_and(|f| chunks.iter().any(|c| c.0 != f.0));
        let mut sparse = false;
        for (idx, x0, y0, map) in chunks {
            if tables.counts.get(idx).copied().unwrap_or(0) == 0 {
                sparse = true;
                continue;
            }
            let t = targets.entry(idx as u32).or_default();
            if t.is_empty() {
                wanted.push(idx as u32);
            }
            t.push((x0, y0, map));
        }
        // One tile, which this thread decodes: it writes all of its buffers.
        let _populating = (wanted.len() == 1 && !sparse).then(crate::hugepage_alloc::Populating::new);
        // Not beside the bytes that some codecs decode into first (LZW's, among those tried): the read would
        // hold both.
        if !sparse && matches!(compression, 1 | 7 | 8 | 32946 | 34887 | 50000 | 50001) {
            crate::pixel::with_data!(&mut out, values => crate::hugepage_alloc::populate(values));
        }
        // Chunks decoded by earlier reads are placed from the cache; only the others are fetched
        // and decoded.
        let (handle, caching) = (self.cache_handle, crate::block_cache::max_bytes() > 0);
        // A read of more than one block of a whole image in all its samples in order (in any of
        // them, each stored in its own plane) keeps none of the chunks it decodes, as GDAL 3.13.3's
        // multi-threaded read of a whole image skips its block cache (`GDAL_NUM_THREADS` above 1,
        // `GTiffDataset::IRasterIO` and `MultiThreadedRead`; terrio does so whatever its thread
        // count and codec): the output holds them, and the cache would double the read's memory.
        // Nor does a read of a copy that reads each chunk once ([`crate::block_cache::read_once`]).
        let whole = whole_uncached && blocks_beyond_one && w == Window::full(lw, lh) && (planar || bands.iter().copied().eq(1..=spp));
        let keep = caching && !whole && !crate::block_cache::reading_once();
        let _reused = (!keep).then(crate::geotiff::ReusedTiles::new);
        #[cfg(not(target_family = "wasm"))]
        if whole && w.width.saturating_mul(w.height).saturating_mul(parts * bands.len() * self.data_type.size_bytes()) >= RELEASE_BYTES {
            // The memory of the tiles of earlier reads, which each thread's arena keeps: beside a whole
            // image, for which it is of no use, it would add to the peak.
            crate::spare_tiles::give_back_freed_memory();
        }
        let mut misses: Vec<u32> = if caching {
            let mut misses = Vec::new();
            crate::dataset::fallible::reserve(&mut misses, wanted.len(), what)?;
            let mut hits = Vec::new();
            crate::dataset::fallible::reserve(&mut hits, wanted.len().min(CACHE_LOOKUP_BATCH_CHUNKS), what)?;
            for slice in wanted.chunks(CACHE_LOOKUP_BATCH_CHUNKS) {
                if let Some(c) = cancel {
                    c.check()?;
                }
                hits.clear();
                crate::block_cache::get_many(handle, ifd, slice, &mut hits, &mut misses);
                for (idx, cached) in hits.drain(..) {
                    place_decoded(&mut out, &cached.samples, cached.dims, &targets[&idx], w, spp)?;
                }
            }
            misses
        } else {
            wanted
        };
        if misses.is_empty() {
            return Ok(out);
        }
        // A strip that takes more than the chunk limit (an image stored as one strip, as TIFF 6.0
        // allows) is read by the rows the window needs, a few at a time, when those rows fit the
        // limit: the limit then bounds what the read holds, not what the strip declares.
        // Uncompressed rows are read at their offsets in the file; a compressed strip is decoded
        // from its start to the window's last row, the rows before the window dropped as they
        // are decoded ([`crate::tiff_strip_rows`]). Only for a strip the file holds whole, whose
        // stored bytes hold its rows (or can decode to them), and, compressed, that declares at
        // most four times the limit; and only while the read decodes at most that much by rows,
        // summed over its strips and planes, which bounds what a read decodes. Any other strip is
        // decoded whole, and refused, as any chunk.
        if !self.complex && dec.get_chunk_type() == tiff::decoder::ChunkType::Strip {
            let limit = self.limits.chunk_bytes as u64;
            let row_bytes = cw.checked_mul(spp).and_then(|n| n.checked_mul(self.data_type.size_bytes())).filter(|n| *n > 0);
            // (first row, rows, rows of the strip, its bytes) of a strip over the limit whose
            // rows the window needs fit it.
            let strip_rows_of = |idx: u32, row_bytes: usize| -> Option<(usize, usize, usize, u64)> {
                let rows = ch.min(lh - (idx as usize % per_plane) * ch);
                let strip = (rows as u64).checked_mul(row_bytes as u64)?;
                let y0 = targets[&idx][0].1;
                let (first, end) = (w.y.max(y0) - y0, (w.y + w.height).min(y0 + rows) - y0);
                (strip > limit && (end - first) as u64 * row_bytes as u64 <= limit).then_some((first, end - first, rows, strip))
            };
            if let Some(row_bytes) = row_bytes
                && misses.iter().any(|idx| strip_rows_of(*idx, row_bytes).is_some())
                && let Some(how) = crate::tiff_strip_rows::Rows::of(dec, self.data_type, compression).map_err(tiff_err)?
            {
                // The strips read by rows, and what they decode, each from its start to the
                // window's last row in it, summed over the window's strips and planes: over the
                // bound, none is read by rows.
                let by_rows = |idx: u32| {
                    strip_rows_of(idx, row_bytes)
                        .zip(tables.get(idx as usize))
                        .filter(|((.., strip), stored)| how.reads_by_rows(*stored, *strip, self.file_len, limit))
                };
                let decoded = misses
                    .iter()
                    .filter_map(|&idx| by_rows(idx))
                    .fold(0u64, |n, ((first, rows, ..), _)| n.saturating_add(((first + rows) as u64).saturating_mul(row_bytes as u64)));
                let within = how.decodes_within(decoded, limit);
                let batch = (STRIP_ROWS_BYTES / row_bytes).max(1);
                let mut whole: Vec<u32> = Vec::new();
                crate::dataset::fallible::reserve(&mut whole, misses.len(), what)?;
                let mut read_at = |at: u64, buf: &mut [u8]| read_stored(dec, at, buf);
                for &idx in &misses {
                    if let Some(c) = cancel {
                        c.check()?;
                    }
                    let Some(((first, rows, height, _), stored)) = by_rows(idx).filter(|_| within) else {
                        whole.push(idx);
                        continue;
                    };
                    // Rows larger than the batch are read one at a time, each held whole, with the
                    // row the floating-point predictor is undone in: refused, as a whole strip is,
                    // when the process cannot hold them.
                    let most = batch.min(rows);
                    crate::dataset::fallible::check_usable(how.working_bytes(most, row_bytes), || "a TIFF strip row".into())
                        .map_err(Error::ResourceLimit)?;
                    let mut samples = crate::tiff_strip_rows::sample_buffer(self.data_type, most * cw * spp)?;
                    let mut strip_rows = how.strip(stored, cw, spp, height);
                    let mut row = first;
                    while row < first + rows {
                        if let Some(c) = cancel {
                            c.check()?;
                        }
                        let n = batch.min(first + rows - row);
                        crate::tiff_strip_rows::truncate(&mut samples, n * cw * spp);
                        strip_rows.read(&mut read_at, row, &mut samples)?;
                        let placed: Vec<ChunkTarget> = targets[&idx].iter().map(|&(x0, y0, map)| (x0, y0 + row, map)).collect();
                        place_decoded(&mut out, &samples, (cw, n), &placed, w, spp)?;
                        row += n;
                    }
                }
                misses = whole;
                if misses.is_empty() {
                    return Ok(out);
                }
            }
        }
        if let Some(c) = cancel {
            c.check()?;
        }
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        crate::dataset::fallible::reserve(&mut ranges, misses.len(), what)?;
        ranges.extend(misses.iter().filter_map(|i| tables.get(*i as usize)));
        dec.inner().get_ref().prefetch(&ranges)?;
        drop(ranges);
        // More decoders over the file: local, in memory, in a zip archive or remote.
        let (tags, limits) = (self.tags.clone(), self.limits);
        let source = match dec.inner().get_ref() {
            Source::File(f) => Some(Reopened::File(f.get_ref().clone())),
            Source::Memory(m) => Some(Reopened::Memory(m.get_ref().clone())),
            Source::Zip(member) => member.reopen().map(Reopened::Zip),
            // Without recording what they miss: a header the caller's cache dropped would be
            // fetched again for decoders the read does without.
            Source::Sparse(s) => Some(Reopened::Sparse(s.get_ref().file.quiet())),
            // Clones share the prefetched blocks and the connections, each with its own position.
            // A prefetch larger than the block cache is fetched in batches as reads reach them:
            // reads from several threads at once would evict each other's blocks before they are
            // read, so its chunks are decoded on this thread, in file order.
            #[cfg(remote)]
            Source::Http(r) if r.prefetched_whole() => Some(Reopened::Http(r.clone())),
            #[cfg(remote)]
            Source::Http(_) => None,
        };
        let tiled = dec.get_chunk_type() == tiff::decoder::ChunkType::Tile;
        let buffer = if tiled { crate::geotiff::LOCAL_TILE_BUFFER_BYTES } else { crate::geotiff::LOCAL_READ_BUFFER_BYTES };
        let extra_overhead = if matches!(source, Some(Reopened::File(_))) { buffer as u64 } else { 0 };
        let reopen: Option<crate::geotiff::Reopen<PatchedReader<Source>>> = source.map(|source| {
            let tags = tags.clone();
            Arc::new(move || -> Result<Decoder<PatchedReader<Source>>> {
                // The `tiff` crate's limits bounded by the file's size, as for the first decoder.
                let (s, len) = match &source {
                    Reopened::File(file) => {
                        let mut file = file.clone();
                        file.seek(SeekFrom::Start(0))?;
                        let len = file.len()?;
                        (Source::File(crate::vfs::NearSeek::with_capacity(buffer, file)), len)
                    }
                    Reopened::Memory(bytes) => (Source::Memory(std::io::Cursor::new(bytes.clone())), bytes.as_ref().len() as u64),
                    Reopened::Zip(member) => {
                        let mut s = Source::Zip(Box::new(member.open()?));
                        let len = s.seek(SeekFrom::End(0))?;
                        s.seek(SeekFrom::Start(0))?;
                        (s, len)
                    }
                    Reopened::Sparse(file) => {
                        let mut s = Source::sparse(file.clone());
                        s.seek(SeekFrom::Start(0))?;
                        (s, file.len())
                    }
                    #[cfg(remote)]
                    Reopened::Http(r) => {
                        let mut s = Source::Http(r.clone());
                        s.seek(SeekFrom::Start(0))?;
                        (s, r.len())
                    }
                };
                Ok(Decoder::new(PatchedReader::new(s, &tags)).map_err(tiff_err)?.with_limits(limits.tiff_within(len)))
            }) as crate::geotiff::Reopen<PatchedReader<Source>>
        });
        // The compressions the `tiff` crate does not decode (alone), with the same limit: the
        // level's codec is made once, with the level's tables, and kept, as is the lack of one.
        let codec = &mut self.levels[level].codec;
        if codec.is_none() {
            *codec =
                Some(crate::tiff_codecs::ChunkCodec::new(dec, limits.chunk_bytes, Some(tables.clone())).map_err(tiff_err)?.map(Arc::new));
        }
        let codec = codec.as_ref().and_then(Option::as_ref);
        let pool = Some(&self.workers);
        let err_arc: Arc<dyn Fn(tiff::TiffError) -> Error + Send + Sync> = Arc::new(tiff_err);
        let can_reopen = reopen.is_some();
        // Several chunks, which this thread alone unpacks: it writes all of their buffers. Not other chunks, whose
        // buffers mostly have their pages already: asking again took uncompressed Float32 tiles 3% more time.
        let _populating = (misses.len() > 1 && codec.is_some_and(|c| c.unpacks()) && crate::par::threads_hint() == 1)
            .then(crate::hugepage_alloc::Populating::new);
        // A read of one band (or of planes) whose chunks cost little to decode: the calling thread
        // would copy them all, more slowly than the others decode them. Not for a codec that keeps
        // the cores decoding.
        let stripes = if (planar || bands.len() == 1) && can_reopen && compression == 1 { copy_stripes(len, misses.len()) } else { 1 };
        if stripes > 1 {
            // Consecutive chunks of different stripes, so that every copy thread has work.
            misses.sort_by_key(|&i| {
                let (plane, at) = (i as usize / per_plane, i as usize % per_plane);
                let (ty, tx) = (at / across, at % across);
                (plane, ty / stripes, tx, ty % stripes)
            });
        }
        let mut decode = |on_workers: Option<crate::geotiff::PlaceBatch>, place: &mut PlaceChunk| {
            crate::geotiff::decode_chunks(
                dec,
                reopen.clone(),
                pool,
                extra_overhead,
                ifd,
                &misses,
                codec,
                limits.chunk_bytes,
                err_arc.clone(),
                cancel,
                on_workers,
                place,
            )
        };
        // Many pixel-interleaved bands: one thread cannot copy the chunks out as fast as several
        // decode them, so groups of bands are copied on threads of their own.
        // Not when this thread decodes them all (no decoders over the file).
        let groups = if planar || !can_reopen { 1 } else { copy_groups(bands.len(), misses.len()) };
        // A grouped path has already settled pool startup against set_max_threads. Check the
        // cap after that race: pool codecs can occupy the entire cap while decoding a chunk.
        #[cfg(not(target_family = "wasm"))]
        let groups = if groups > 1
            && (crate::par::explicit_thread_limit().is_some() || crate::par::scoped_thread_limit().is_some())
            && codec.is_some_and(|c| c.uses_cpu_pool())
        {
            1
        } else {
            groups
        };
        if groups > 1 {
            let cached = keep.then_some((handle, ifd));
            let map = &planes[0].1;
            if crate::pixel::with_data!(&mut out, values => place_in_groups(values, groups, map, &targets, w, spp, cached, &mut |place| decode(None, place)))?
            {
                return Ok(out);
            }
        }
        if stripes > 1 {
            let cached = keep.then_some((handle, ifd));
            if crate::pixel::with_data!(&mut out, values => place_in_stripes(values, stripes, &targets, (w, ch), spp, cached, &mut |place| decode(None, place)))?
            {
                return Ok(out);
            }
        }
        // Compressed tiles: each thread copies those it decodes, while they are in its core's cache. One
        // thread that copies them all is one more than there are cores, and leaves the others idle at
        // the end, while it copies the last ones. Not small ones to be cached, which the threads would wait
        // for one another to add: 3 to 12% slower with tiles of 256 KiB, up to 16% faster from 512 KiB on.
        #[cfg(not(target_family = "wasm"))]
        if tiled
            && compression != 1
            && can_reopen
            && (!keep || cw.saturating_mul(ch).saturating_mul(spp * self.data_type.size_bytes()) >= PLACED_BY_WORKERS)
        {
            let places = ChunkPlaces {
                planes: planes.clone(),
                per_plane,
                across,
                chunk: (cw, ch),
                window: w,
                spp,
                reuses: codec.as_ref().is_some_and(|c| c.reuses_tiles()),
            };
            let cached = keep.then_some((handle, ifd));
            // SAFETY: `out` is not used before `decode_chunks` returned, which drops the value or leaves
            // it to no thread by then (see there), and `misses` lists a chunk once.
            let place = unsafe { crate::pixel::with_data!(&mut out, values => places.placer(values, cached)) };
            decode(Some(place.clone()), &mut |chunk| place(&mut vec![chunk]))?;
            return Ok(out);
        }
        let mut insert_batch = keep.then(|| CacheInsertBatch::new(handle, ifd));
        decode(None, &mut |(idx, chunk, dims)| {
            place_decoded(&mut out, &chunk, dims, &targets[&idx], w, spp)?;
            if let Some(batch) = insert_batch.as_mut() {
                batch.push(idx, chunk, dims);
            }
            Ok(())
        })?;
        if let Some(mut batch) = insert_batch {
            batch.flush();
        }
        Ok(out)
    }

    /// Positions the decoder on a level's image, and gives how its chunks are stored and its chunk
    /// tables, which list every chunk of the image whatever is read: both read by the level's
    /// first read, then reused.
    fn level_chunks(&mut self, level: usize) -> Result<(Storage, Arc<ChunkTables>)> {
        let tiff_err = self.limits.error();
        let ifd = self.levels[level].ifd;
        let dec = &mut self.decoder;
        if self.current_ifd != ifd {
            dec.seek_to_image(ifd).map_err(tiff_err)?;
            self.current_ifd = ifd;
        }
        let storage = match self.levels[level].storage {
            Some(storage) => storage,
            None => {
                let storage = Storage {
                    planar: dec.find_tag_unsigned::<u16>(Tag::PlanarConfiguration).map_err(tiff_err)? == Some(2),
                    compression: dec.find_tag_unsigned::<u16>(Tag::Compression).map_err(tiff_err)?.unwrap_or(1),
                };
                self.levels[level].storage = Some(storage);
                storage
            }
        };
        let tables = match &self.levels[level].tables {
            Some(tables) => tables.clone(),
            None => {
                let tables = Arc::new(ChunkTables::read(dec).map_err(tiff_err)?);
                self.levels[level].tables = Some(tables.clone());
                tables
            }
        };
        Ok((storage, tables))
    }

    /// Reads the pixels at columns `cols` of rows `rows` of some samples (numbered from 1) of a
    /// level, `(bands, rows, cols)`, as [`LazyRaster::read_sampled`] reads them, when some of those
    /// rows lie in a strip over the chunk limit: each strip holding them is read by rows, as
    /// [`TiffRaster::read_samples`] reads such a strip, once and in order, keeping the sampled
    /// pixels of a row as it comes: the read holds one row at a time, which must fit the limit. A
    /// strip within the limit is decoded to its end, as a window decodes it whole, and a strip left
    /// out (a sparse file's) reads as nodata, as in a window. `None` when a strip holding sampled
    /// rows is not read by rows, or none read is over the limit: the window spanning the pixels is
    /// read instead. Refused, as such a window is, when what the read would decode, summed over its
    /// strips and planes, is over what a read by rows may decode.
    fn read_sampled_with_cancel(
        &mut self,
        level: usize,
        cols: &[usize],
        rows: &[usize],
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<Option<RasterData>> {
        if let Some(c) = cancel {
            c.check()?;
        }
        if let Some(i) = self.levels[level].external
            && let Some(ovr) = self.ovr.as_mut()
        {
            return ovr.read_sampled_with_cancel(i, cols, rows, bands, cancel);
        }
        // No chunk of the level is over the limit, whatever its samples: the window is read.
        let limit = self.limits.chunk_bytes as u64;
        let (lh, (bw, bh)) = (self.levels[level].height, self.levels[level].block);
        let largest = [bw, bh.min(lh), self.samples, self.data_type.size_bytes()].iter().try_fold(1u64, |n, &d| n.checked_mul(d as u64));
        if self.cmyk || self.complex || cols.is_empty() || rows.is_empty() || largest.is_some_and(|n| n <= limit) {
            return Ok(None);
        }
        let limit_err = self.limits.error();
        let (Storage { planar, compression }, tables) = self.level_chunks(level)?;
        let dec = &mut self.decoder;
        if dec.get_chunk_type() != tiff::decoder::ChunkType::Strip {
            return Ok(None);
        }
        let (cw, ch) = dec.chunk_dimensions();
        let (cw, ch) = (cw as usize, ch as usize);
        let per_plane = lh.div_ceil(ch);
        let spp = if planar { 1 } else { self.samples };
        let Some(row_bytes) = cw.checked_mul(spp).and_then(|n| n.checked_mul(self.data_type.size_bytes())).filter(|n| *n > 0) else {
            return Ok(None);
        };
        if row_bytes as u64 > limit {
            return Ok(None);
        }
        let what = "the sampled rows";
        // The output rows, in the order of the image rows they sample.
        let mut order: Vec<usize> = Vec::new();
        crate::dataset::fallible::reserve(&mut order, rows.len(), what)?;
        order.extend(0..rows.len());
        order.sort_by_key(|&o| rows[o]);
        // The planes read, each once, with the output band of each of their samples: (plane,
        // [(sample, band)]). A band asked for twice fills two output bands from one decode.
        let mut planes: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
        for (k, &b) in bands.iter().enumerate() {
            let (plane, sample) = if planar { (b - 1, 0) } else { (0, b - 1) };
            match planes.iter_mut().find(|(p, _)| *p == plane) {
                Some((_, map)) => map.push((sample, k)),
                None => planes.push((plane, vec![(sample, k)])),
            }
        }
        // The strips holding the sampled rows: (strip in its plane, rows of the strip, rows to its
        // last sampled row).
        let mut strips: Vec<(usize, usize, usize)> = Vec::new();
        crate::dataset::fallible::reserve(&mut strips, rows.len().min(per_plane), what)?;
        for &o in &order {
            let (s, to) = (rows[o] / ch, rows[o] % ch + 1);
            match strips.last_mut() {
                Some((last, _, sampled)) if *last == s => *sampled = to,
                _ => strips.push((s, ch.min(lh - s * ch), to)),
            }
        }
        let Some(how) = crate::tiff_strip_rows::Rows::of(dec, self.data_type, compression).map_err(limit_err)? else {
            return Ok(None);
        };
        // What the read decodes: each strip from its start to its last sampled row, or to its end
        // when it is within the limit (below), summed over the strips and planes.
        let (mut over, mut decoded) = (false, 0u64);
        for (plane, _) in &planes {
            for &(s, height, sampled) in &strips {
                // Saturated: a strip of more bytes than 64 bits count is not read by rows.
                let strip = (height as u64).saturating_mul(row_bytes as u64);
                match tables.get(plane * per_plane + s) {
                    Some((_, 0)) => {}
                    Some(stored) if how.reads_by_rows(stored, strip, self.file_len, limit) => {
                        over |= strip > limit;
                        let to = if strip > limit { sampled } else { height };
                        decoded = decoded.saturating_add((to as u64).saturating_mul(row_bytes as u64));
                    }
                    _ => return Ok(None),
                }
            }
        }
        if !over {
            return Ok(None);
        }
        // Over the bound, the read is refused, as before: windows read instead would each read a
        // strip by rows within it, together decoding as much.
        if !how.decodes_within(decoded, limit) {
            return Err(limit_err(tiff::TiffError::LimitsExceeded));
        }
        let len = crate::dataset::fallible::len(&[bands.len(), rows.len(), cols.len()], what)?;
        // Complex samples are not read by rows (above): a sample is a band.
        let mut out = nodata_filled(&self.tags, self.data_type, bands, 1, rows.len() * cols.len(), len)?;
        crate::dataset::fallible::check_usable(how.working_bytes(1, row_bytes), || "a TIFF strip row".into())
            .map_err(Error::ResourceLimit)?;
        let mut samples = crate::tiff_strip_rows::sample_buffer(self.data_type, cw * spp)?;
        let mut read_at = |at: u64, buf: &mut [u8]| read_stored(dec, at, buf);
        for (plane, map) in &planes {
            if let Some(c) = cancel {
                c.check()?;
            }
            let mut strip: Option<(usize, crate::tiff_strip_rows::StripRows)> = None;
            let mut held = None;
            for &o in &order {
                if let Some(c) = cancel {
                    c.check()?;
                }
                let r = rows[o];
                let s = r / ch;
                let stored = tables.get(plane * per_plane + s).ok_or_else(|| Error::InvalidData(format!("TIFF: no strip {s}")))?;
                // The pixels of a strip left out stay nodata.
                if stored.1 == 0 {
                    continue;
                }
                if held != Some(r) {
                    let current = match strip.take() {
                        Some(same) if same.0 == s => strip.insert(same),
                        _ => strip.insert((s, how.strip(stored, cw, spp, ch.min(lh - s * ch)))),
                    };
                    current.1.read(&mut read_at, r - s * ch, &mut samples)?;
                    held = Some(r);
                }
                pick_sampled(&mut out, &samples, map, spp, cols, (o, rows.len()))?;
            }
            // The image's last strip, shorter than the others, can be within the limit: it is then
            // decoded to its end, as a window decodes it whole, and refused when cut short.
            if let Some((s, mut last)) = strip
                && (ch.min(lh - s * ch) as u64).saturating_mul(row_bytes as u64) <= limit
            {
                last.finish(&mut read_at)?;
            }
        }
        Ok(Some(out))
    }
}

/// The rows of a strip larger than the chunk limit read at a time: about this many bytes of them,
/// or one row when a row is larger.
const STRIP_ROWS_BYTES: usize = 8 << 20;

/// A declared nodata value as a sample of `dt` holds it: for Float32, rounded to Float32 as a cast
/// rounds it (a nonzero value below half the smallest subnormal becomes zero), and `None` for a finite
/// value beyond the Float32 range (which would round to an infinity, a real pixel value); for
/// Float64, unchanged; for an integer type, only an integer the type holds.
pub(crate) fn nodata_for_data_type(value: f64, dt: DataType) -> Option<f64> {
    match dt {
        DataType::F32 => {
            let held = value as f32;
            (held.is_finite() || !value.is_finite()).then_some(f64::from(held))
        }
        DataType::F64 => Some(value),
        _ if !value.is_finite() || value.fract() != 0.0 => None,
        DataType::U8 => (0.0..=f64::from(u8::MAX)).contains(&value).then_some(value),
        DataType::I8 => (f64::from(i8::MIN)..=f64::from(i8::MAX)).contains(&value).then_some(value),
        DataType::U16 => (0.0..=f64::from(u16::MAX)).contains(&value).then_some(value),
        DataType::I16 => (f64::from(i16::MIN)..=f64::from(i16::MAX)).contains(&value).then_some(value),
        DataType::U32 => (0.0..=f64::from(u32::MAX)).contains(&value).then_some(value),
        DataType::I32 => (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value).then_some(value),
        DataType::U64 => (0.0..18_446_744_073_709_551_616.0).contains(&value).then_some(value),
        DataType::I64 => (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value).then_some(value),
    }
}

/// `len` samples of `data_type` in `bands.len()` bands of `plane` samples each, every band filled
/// with its nodata (0 without one): the pixels of a chunk that a sparse file leaves out. `bands`
/// are samples (numbered from 1), `parts` to a band: both parts of a complex band's samples take
/// that band's nodata from the `.aux.xml`.
pub(crate) fn nodata_filled(
    tags: &GeoTags,
    data_type: DataType,
    bands: &[usize],
    parts: usize,
    plane: usize,
    len: usize,
) -> Result<RasterData> {
    let mut out = try_new_filled(data_type, len, tags.nodata.unwrap_or(0.0))?;
    if let Some(nodata) = tags.integer_nodata {
        match &mut out {
            RasterData::U64(values) => values.fill(nodata as u64),
            RasterData::I64(values) => values.fill(nodata as i64),
            _ => {}
        }
    }
    for (output_band, band) in bands.iter().enumerate() {
        let b = (band - 1) / parts + 1;
        if let Some((_, nodata)) = tags.band_nodata.iter().find(|(i, _)| *i == b) {
            let exact = tags.band_integer_nodata.iter().find(|(i, _)| *i == b).map(|(_, v)| *v);
            match (&mut out, crate::dataset::exact_nodata_for_type(exact, Some(*nodata), data_type)) {
                (RasterData::I64(values), Some(v)) => values[output_band * plane..(output_band + 1) * plane].fill(v as i64),
                (RasterData::U64(values), Some(v)) => values[output_band * plane..(output_band + 1) * plane].fill(v as u64),
                _ => {
                    crate::pixel::with_data!(&mut out, values => values[output_band * plane..(output_band + 1) * plane].fill(*nodata as _));
                }
            }
        }
    }
    Ok(out)
}

/// Reads the TIFF's bytes at `at` into `buf`, whole, fetching them first from a remote file.
fn read_stored(dec: &mut Decoder<PatchedReader<Source>>, at: u64, buf: &mut [u8]) -> Result<()> {
    dec.inner().get_ref().prefetch(&[(at, buf.len() as u64)])?;
    dec.inner().seek(SeekFrom::Start(at))?;
    dec.inner().read_exact(buf)?;
    Ok(())
}

/// Copies the pixels at columns `cols` of an image row of samples `row` (`spp` a pixel) into output
/// row `o` of `rows`, each sample of `map` into its band: `out` is `(bands, rows, cols)`.
fn pick_sampled(
    out: &mut RasterData,
    row: &DecodingResult,
    map: &[(usize, usize)],
    spp: usize,
    cols: &[usize],
    (o, rows): (usize, usize),
) -> Result<()> {
    macro_rules! pick {
        ($($variant:ident),*) => {
            match (out, row) {
                $((RasterData::$variant(out), DecodingResult::$variant(row)) => {
                    for &(sample, band) in map {
                        let start = (band * rows + o) * cols.len();
                        for (v, &c) in out[start..start + cols.len()].iter_mut().zip(cols) {
                            *v = row[c * spp + sample];
                        }
                    }
                })*
                _ => return Err(Error::InvalidData("TIFF rows differ in sample type".into())),
            }
        };
    }
    pick!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
    Ok(())
}

/// Places a decoded chunk, whose image data is `dims` (width, height) pixels, into the window `w`
/// held in `out`, at each of its `targets`. A half-float chunk is converted to `f32` here, as
/// decoded, so that the chunk can be kept as it is.
fn place_decoded(
    out: &mut RasterData,
    chunk: &DecodingResult,
    (dw, dh): (usize, usize),
    targets: &[ChunkTarget],
    w: Window,
    spp: usize,
) -> Result<()> {
    macro_rules! place {
        ($($variant:ident <- $res:ident),*) => {
            match (out, chunk) {
                $((RasterData::$variant(o), DecodingResult::$res(v)) => {
                    for &(x0, y0, map) in targets {
                        place(o, v, &ChunkGeom { x0, y0, dw, dh, spp }, w, map);
                    }
                })*
                (RasterData::F32(o), DecodingResult::F16(v)) => {
                    let mut f = Vec::new();
                    crate::dataset::fallible::reserve(&mut f, v.len(), "a TIFF chunk")?;
                    f.extend(v.iter().map(|x| x.to_f32()));
                    for &(x0, y0, map) in targets {
                        place(o, &f, &ChunkGeom { x0, y0, dw, dh, spp }, w, map);
                    }
                }
                _ => return Err(Error::InvalidData("TIFF chunks differ in sample type".into())),
            }
        };
    }
    place!(U8 <- U8, I8 <- I8, U16 <- U16, I16 <- I16, U32 <- U32, I32 <- I32, U64 <- U64, I64 <- I64, F32 <- F32, F64 <- F64);
    Ok(())
}

/// The decode threads one copy thread keeps up with: it copies a chunk of many pixel-interleaved
/// bands out about four times as fast as one decodes it (256 x 256 Deflate tiles of 12 UInt16
/// bands, decoded on other cores).
const DECODERS_PER_COPY_THREAD: usize = 4;

/// The groups of bands, each copied on a thread of its own, of a read of `bands` pixel-interleaved
/// bands that decodes `chunks` chunks: one for every [`DECODERS_PER_COPY_THREAD`] decode threads it
/// can start (no more than the thread count, nor than other reads leave free), at most one a band.
/// 1 (the calling thread copies them all) for a read of fewer chunks than decode threads, and in
/// WebAssembly.
#[cfg(not(target_family = "wasm"))]
fn copy_groups(bands: usize, chunks: usize) -> usize {
    // Two groups need twice the decoders a group keeps up with, and as many chunks: a smaller read
    // does not ask for the thread count.
    if bands < 2 || chunks < 2 * DECODERS_PER_COPY_THREAD {
        return 1;
    }
    let threads = crate::par::threads();
    if threads < 2 * DECODERS_PER_COPY_THREAD || chunks < threads {
        return 1;
    }
    (threads.min(crate::geotiff::decode_workers_free()) / DECODERS_PER_COPY_THREAD).clamp(1, bands)
}

#[cfg(target_family = "wasm")]
fn copy_groups(_bands: usize, _chunks: usize) -> usize {
    1
}

/// A sample type of the window, and the samples of a decoded chunk as that type: a half-float
/// chunk's as `f32`, as [`place_decoded`] converts them.
trait ChunkSamples: Copy + Send + Sync {
    fn of(chunk: &DecodingResult) -> Result<Option<std::borrow::Cow<'_, [Self]>>>;
}

macro_rules! chunk_samples {
    ($($t:ty: $variant:ident),*) => {$(
        impl ChunkSamples for $t {
            fn of(chunk: &DecodingResult) -> Result<Option<std::borrow::Cow<'_, [Self]>>> {
                Ok(match chunk {
                    DecodingResult::$variant(v) => Some(v.as_slice().into()),
                    _ => None,
                })
            }
        }
    )*};
}
chunk_samples!(u8: U8, i8: I8, u16: U16, i16: I16, u32: U32, i32: I32, u64: U64, i64: I64, f64: F64);

impl ChunkSamples for f32 {
    fn of(chunk: &DecodingResult) -> Result<Option<std::borrow::Cow<'_, [Self]>>> {
        Ok(match chunk {
            DecodingResult::F32(v) => Some(v.as_slice().into()),
            DecodingResult::F16(v) => {
                let mut f = Vec::new();
                crate::dataset::fallible::reserve(&mut f, v.len(), "a TIFF chunk")?;
                f.extend(v.iter().map(|x| x.to_f32()));
                Some(f.into())
            }
            _ => None,
        })
    }
}

/// Places the chunks that `decode` hands over into `out`, the window `w` in all its bands, as
/// [`place_decoded`] does: each of `groups` groups of bands is copied on a thread of its own, fed
/// every chunk, while the decode threads go on. No thread waits for the pool, whose threads may
/// all be waiting for a lock the read holds (a raster shared with the pool's tasks). `map` pairs
/// the samples to copy with their output band, in every chunk (a pixel-interleaved image). With
/// `cached` (the cache's handle and the image), the last group to copy a chunk keeps it in the
/// cache. Returns false, having decoded nothing, when a fork is pending, the copy budget is taken,
/// or a thread cannot be started.
#[allow(clippy::too_many_arguments)]
fn place_in_groups<T: ChunkSamples>(
    out: &mut [T],
    groups: usize,
    map: &[(usize, usize)],
    targets: &std::collections::HashMap<u32, Vec<ChunkTarget>>,
    w: Window,
    spp: usize,
    cached: Option<(u64, usize)>,
    decode: &mut dyn FnMut(&mut PlaceChunk) -> Result<()>,
) -> Result<bool> {
    // Join every copier before a fork, and reserve its CPU slot before decoding reserves the
    // remaining slots. Contention falls back to ordinary placement without starting threads.
    #[cfg(not(target_family = "wasm"))]
    let Some(_running) = crate::par::count_scoped_workers() else { return Ok(false) };
    // Declared after the fork guard, so the reservation drops before the fork can proceed.
    #[cfg(not(target_family = "wasm"))]
    let Some(_reserved) = crate::geotiff::reserve_copy_workers(groups) else { return Ok(false) };
    // Every target places through `map`: the grouped path splits that one map by group.
    debug_assert!(targets.values().flatten().all(|t| t.2.as_slice() == map), "targets of a grouped read share one map");
    let band_len = w.width * w.height;
    let per = (out.len() / band_len).div_ceil(groups);
    std::thread::scope(|scope| {
        let mut copiers = Vec::new();
        for (g, part) in out.chunks_mut(per * band_len).enumerate() {
            let bands = g * per..g * per + part.len() / band_len;
            // The group's samples to copy, with their band within the group.
            let map: Vec<(usize, usize)> = map.iter().filter(|(_, b)| bands.contains(b)).map(|&(s, b)| (s, b - bands.start)).collect();
            // A chunk or two waiting a group: chunks in flight stay about as many as the decode
            // threads queue.
            let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<crate::geotiff::DecodedChunk>>(2);
            let copy = move || -> Result<()> {
                #[cfg(test)]
                let _live = crate::geotiff::LiveWorker::enter_copy();
                let mut insert_batch = cached.map(|(handle, ifd)| CacheInsertBatch::new(handle, ifd));
                for chunk in rx {
                    let (idx, samples, (dw, dh)) = &*chunk;
                    let vals = T::of(samples)?.ok_or_else(|| Error::InvalidData("TIFF chunks differ in sample type".into()))?;
                    for &(x0, y0, _) in &targets[idx] {
                        place(part, &vals, &ChunkGeom { x0, y0, dw: *dw, dh: *dh, spp }, w, &map);
                    }
                    if let (Some(batch), Some((idx, samples, dims))) = (insert_batch.as_mut(), Arc::into_inner(chunk)) {
                        batch.push(idx, samples, dims);
                    }
                }
                if let Some(mut batch) = insert_batch {
                    batch.flush();
                }
                Ok(())
            };
            match std::thread::Builder::new().spawn_scoped(scope, copy) {
                Ok(thread) => copiers.push((tx, thread)),
                // The threads started end as their channels close.
                Err(_) => return Ok(false),
            }
        }
        let (senders, threads): (Vec<_>, Vec<_>) = copiers.into_iter().unzip();
        let mut run_decode = || {
            decode(&mut |chunk| {
                // Sent to every group and not held here: the last group done with it keeps it.
                let chunk = Arc::new(chunk);
                let ended = || Error::InvalidData("a TIFF chunk copy thread ended".into());
                for tx in &senders[1..] {
                    tx.send(chunk.clone()).map_err(|_| ended())?;
                }
                senders[0].send(chunk).map_err(|_| ended())
            })
        };
        let decoded = match crate::par::scoped_thread_limit() {
            Some(cap) => crate::par::with_thread_limit(cap.saturating_sub(groups).max(1), run_decode),
            None => run_decode(),
        };
        drop(senders);
        // A copy thread's error first: the send to a thread that ended failed on it.
        for thread in threads {
            thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
        }
        decoded.map(|()| true)
    })
}

/// The smallest read, in samples, whose copy [`place_in_stripes`] splits across threads: below it
/// one thread copies a read as fast as it starts others.
const STRIPE_MIN_SAMPLES: usize = 4 << 20;

/// The chunks each copy thread of [`place_in_stripes`] has at least, which bounds the chunks the
/// read holds beyond its output (two in each thread's queue) to a fraction of it.
const STRIPE_MIN_CHUNKS: usize = 8;

/// The threads, one fewer than the read may use (the others decode), that copy a read of `samples`
/// samples in `chunks` chunks, at most 6: 1 (the calling thread copies) for a small read, few
/// chunks, or in WebAssembly.
#[cfg(not(target_family = "wasm"))]
fn copy_stripes(samples: usize, chunks: usize) -> usize {
    if samples < STRIPE_MIN_SAMPLES {
        return 1;
    }
    let stripes = crate::par::threads().min(crate::geotiff::decode_workers_free()).saturating_sub(1).min(6).min(chunks / STRIPE_MIN_CHUNKS);
    stripes.max(1)
}

#[cfg(target_family = "wasm")]
fn copy_stripes(_samples: usize, _chunks: usize) -> usize {
    1
}

/// The rows of a window within one row of chunks: image rows `y0..y1`, with the same rows of every
/// band.
struct RowBlock<'a, T> {
    y0: usize,
    y1: usize,
    bands: Vec<&'a mut [T]>,
}

/// Copies the chunks decoded by [`TiffRaster::read_samples`] on `stripes` threads, as
/// [`place_in_groups`] copies bands: for a read of one band, or of planes whose targets each fill
/// one band. A thread copies every `stripes`th row of chunks (`w`, `ch`: the window and the chunks'
/// rows), so that chunks read in order keep them all busy. Returns false, having decoded nothing,
/// when a fork is pending, the copy budget is taken, or a thread cannot be started.
#[allow(clippy::too_many_arguments)]
fn place_in_stripes<T: ChunkSamples>(
    out: &mut [T],
    stripes: usize,
    targets: &std::collections::HashMap<u32, Vec<ChunkTarget>>,
    (w, ch): (Window, usize),
    spp: usize,
    cached: Option<(u64, usize)>,
    decode: &mut dyn FnMut(&mut PlaceChunk) -> Result<()>,
) -> Result<bool> {
    #[cfg(not(target_family = "wasm"))]
    let Some(_running) = crate::par::count_scoped_workers() else { return Ok(false) };
    #[cfg(not(target_family = "wasm"))]
    let Some(_reserved) = crate::geotiff::reserve_copy_workers(stripes) else { return Ok(false) };
    // The window's rows by rows of chunks, in the order of the image.
    let first = w.y / ch;
    let count = (w.y + w.height).div_ceil(ch) - first;
    let mut blocks: Vec<RowBlock<T>> = (0..count)
        .map(|b| RowBlock { y0: w.y.max((first + b) * ch), y1: (w.y + w.height).min((first + b + 1) * ch), bands: Vec::new() })
        .collect();
    for band in out.chunks_mut(w.width * w.height) {
        let mut rest = band;
        for block in &mut blocks {
            let (rows, tail) = rest.split_at_mut((block.y1 - block.y0) * w.width);
            block.bands.push(rows);
            rest = tail;
        }
    }
    let mut parts: Vec<Vec<RowBlock<T>>> = (0..stripes).map(|_| Vec::new()).collect();
    for (b, block) in blocks.into_iter().enumerate() {
        parts[b % stripes].push(block);
    }
    std::thread::scope(|scope| {
        let mut copiers = Vec::new();
        for part in parts {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<crate::geotiff::DecodedChunk>>(2);
            let copy = move || -> Result<()> {
                #[cfg(test)]
                let _live = crate::geotiff::LiveWorker::enter_copy();
                let mut part = part;
                let mut insert_batch = cached.map(|(handle, ifd)| CacheInsertBatch::new(handle, ifd));
                for chunk in rx {
                    let (idx, samples, (dw, dh)) = &*chunk;
                    let vals = T::of(samples)?.ok_or_else(|| Error::InvalidData("TIFF chunks differ in sample type".into()))?;
                    for &(x0, y0, map) in &targets[idx] {
                        let block = &mut part[(y0 / ch - first) / stripes];
                        let sub = Window { x: w.x, y: block.y0, width: w.width, height: block.y1 - block.y0 };
                        for &(sample, band) in map {
                            let geom = ChunkGeom { x0, y0, dw: *dw, dh: *dh, spp };
                            place(&mut *block.bands[band], &vals, &geom, sub, &[(sample, 0)]);
                        }
                    }
                    if let (Some(batch), Some((idx, samples, dims))) = (insert_batch.as_mut(), Arc::into_inner(chunk)) {
                        batch.push(idx, samples, dims);
                    }
                }
                if let Some(mut batch) = insert_batch {
                    batch.flush();
                }
                Ok(())
            };
            match std::thread::Builder::new().spawn_scoped(scope, copy) {
                Ok(thread) => copiers.push((tx, thread)),
                // The threads started end as their channels close.
                Err(_) => return Ok(false),
            }
        }
        let (senders, threads): (Vec<_>, Vec<_>) = copiers.into_iter().unzip();
        let mut run_decode = || {
            decode(&mut |chunk| {
                let chunk = Arc::new(chunk);
                // The chunk's rows are within one row of chunks, so within one stripe's blocks.
                let y0 = targets[&chunk.0][0].1;
                senders[(y0 / ch - first) % stripes].send(chunk).map_err(|_| Error::InvalidData("a TIFF chunk copy thread ended".into()))
            })
        };
        let decoded = match crate::par::scoped_thread_limit() {
            Some(cap) => crate::par::with_thread_limit(cap.saturating_sub(stripes).max(1), run_decode),
            None => run_decode(),
        };
        drop(senders);
        // A copy thread's error first: the send to a thread that ended failed on it.
        for thread in threads {
            thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
        }
        decoded.map(|()| true)
    })
}

/// What places each decoded chunk in a window.
type PlaceChunk<'a> = dyn FnMut(crate::geotiff::DecodedChunk) -> Result<()> + 'a;

/// Where a chunk goes in a window: its first column and row, and the output band of each of its
/// samples to copy.
type ChunkTarget<'a> = (usize, usize, &'a Vec<(usize, usize)>);

/// Where a decoded chunk lies in its image.
pub(crate) struct ChunkGeom {
    /// The image column and row of the chunk's first pixel.
    pub x0: usize,
    pub y0: usize,
    /// The chunk's columns and rows that hold image data (edge chunks are cropped).
    pub dw: usize,
    pub dh: usize,
    /// Samples per pixel in the chunk.
    pub spp: usize,
}

/// A window's band-major buffer, as [`place_in`] writes it.
trait Output<T> {
    /// The `len` samples from `start` on.
    fn part(&mut self, start: usize, len: usize) -> &mut [T];
}

impl<T> Output<T> for [T] {
    fn part(&mut self, start: usize, len: usize) -> &mut [T] {
        &mut self[start..][..len]
    }
}

/// A window's buffer that several threads write, each the samples of other chunks: no two chunks of an
/// image hold the same pixel of the same band.
#[cfg(not(target_family = "wasm"))]
struct SharedOutput<T> {
    samples: *mut T,
    len: usize,
}

#[cfg(not(target_family = "wasm"))]
impl<T> Clone for SharedOutput<T> {
    fn clone(&self) -> Self {
        Self { samples: self.samples, len: self.len }
    }
}

// SAFETY: a pointer to samples that any thread may write (`T: Send`); `SharedOutput::new`'s contract
// keeps the threads' writes apart, and none reads.
#[cfg(not(target_family = "wasm"))]
unsafe impl<T: Send> Send for SharedOutput<T> {}
// SAFETY: as above; a shared reference gives nothing but copies of the pointer.
#[cfg(not(target_family = "wasm"))]
unsafe impl<T: Send> Sync for SharedOutput<T> {}

#[cfg(not(target_family = "wasm"))]
impl<T> SharedOutput<T> {
    /// # Safety
    ///
    /// Until the last use of the value and its clones, `out` must be alive and used through them only, and
    /// no two of them may write the same samples at once.
    unsafe fn new(out: &mut [T]) -> Self {
        Self { samples: out.as_mut_ptr(), len: out.len() }
    }
}

#[cfg(not(target_family = "wasm"))]
impl<T> Output<T> for SharedOutput<T> {
    fn part(&mut self, start: usize, len: usize) -> &mut [T] {
        assert!(start.checked_add(len).is_some_and(|end| end <= self.len), "samples outside the window");
        // SAFETY: within the buffer (just checked), which is alive, and which no other thread writes
        // here (`SharedOutput::new`).
        unsafe { std::slice::from_raw_parts_mut(self.samples.add(start), len) }
    }
}

/// Which pixels and bands the chunks of a window's read go to.
#[cfg(not(target_family = "wasm"))]
struct ChunkPlaces {
    /// The planes read, with the samples of their chunks to copy and the output band of each.
    planes: Vec<(usize, Vec<(usize, usize)>)>,
    /// The chunks of a plane, and those of a row of them.
    per_plane: usize,
    across: usize,
    /// The columns and rows of a chunk.
    chunk: (usize, usize),
    window: Window,
    spp: usize,
    /// Whether their codec decodes into the buffers of earlier ones ([`ChunkCodec::reuses_tiles`]).
    ///
    /// [`ChunkCodec::reuses_tiles`]: crate::tiff_codecs::ChunkCodec::reuses_tiles
    reuses: bool,
}

/// The smallest tiles, decoded, that the threads which decode them place when they are to be cached.
#[cfg(not(target_family = "wasm"))]
const PLACED_BY_WORKERS: usize = 512 << 10;

/// The smallest whole image before whose read the memory freed by earlier ones is given back.
#[cfg(not(target_family = "wasm"))]
const RELEASE_BYTES: usize = 16 << 20;

#[cfg(not(target_family = "wasm"))]
impl ChunkPlaces {
    /// What copies the chunks a thread decoded to their places in `out`, then keeps them in the cache
    /// with `cached` (the cache's handle and the image).
    ///
    /// # Safety
    ///
    /// Until the last use of the value returned, `out` must be alive and used through it only, and no two
    /// threads may give it the same chunk at once.
    unsafe fn placer<T: ChunkSamples + 'static>(self, out: &mut [T], cached: Option<(u64, usize)>) -> crate::geotiff::PlaceBatch {
        // SAFETY: by this function's contract, as the chunks of a plane hold other pixels each, and each
        // plane fills output bands of its own.
        let out = unsafe { SharedOutput::new(out) };
        Arc::new(move |chunks| {
            for (idx, samples, (dw, dh)) in chunks.iter() {
                let vals = T::of(samples)?.ok_or_else(|| Error::InvalidData("TIFF chunks differ in sample type".into()))?;
                // Larger than its place, it would be written over its neighbours.
                if *dw > self.chunk.0 || *dh > self.chunk.1 {
                    return Err(Error::InvalidData("a TIFF chunk is larger than the image's chunks".into()));
                }
                let (plane, at) = (*idx as usize / self.per_plane, *idx as usize % self.per_plane);
                let (x0, y0) = (at % self.across * self.chunk.0, at / self.across * self.chunk.1);
                for (_, map) in self.planes.iter().filter(|(p, _)| *p == plane) {
                    place_in(&mut out.clone(), &vals, &ChunkGeom { x0, y0, dw: *dw, dh: *dh, spp: self.spp }, self.window, map);
                }
            }
            match cached {
                Some((handle, ifd)) => crate::block_cache::insert_many(handle, ifd, chunks),
                None if self.reuses => crate::geotiff::reuse_tiles(chunks),
                // Not held beside the buffers that the decoder allocates for the next.
                None => chunks.clear(),
            }
            Ok(())
        })
    }
}

/// Copies the part of a chunk that intersects a window into the window's band-major buffer.
/// `map` pairs each sample to copy with its output band.
pub(crate) fn place<T: Copy>(out: &mut [T], vals: &[T], g: &ChunkGeom, w: Window, map: &[(usize, usize)]) {
    place_in(out, vals, g, w, map);
}

/// [`place`] into any [`Output`].
fn place_in<T: Copy, O: Output<T> + ?Sized>(out: &mut O, vals: &[T], g: &ChunkGeom, w: Window, map: &[(usize, usize)]) {
    if g.dh == 0 {
        return;
    }
    // Rows in a chunk may be padded to the full chunk width.
    let stride = vals.len() / (g.dh * g.spp);
    let band_len = w.width * w.height;
    let (c0, c1) = (g.x0.max(w.x), (g.x0 + g.dw).min(w.x + w.width));
    let (r0, r1) = (g.y0.max(w.y), (g.y0 + g.dh).min(w.y + w.height));
    for row in r0..r1 {
        let src_row = (row - g.y0) * stride;
        let dst_row = (row - w.y) * w.width;
        if let [(0, band)] = map
            && g.spp == 1
        {
            // One sample per pixel: copy the row's samples the chunk holds.
            let src = (src_row + c0.saturating_sub(g.x0)).min(vals.len());
            let n = c1.saturating_sub(c0).min(vals.len() - src);
            let dst = band * band_len + dst_row + c0 - w.x;
            out.part(dst, n).copy_from_slice(&vals[src..src + n]);
            continue;
        }
        // Each sample copied to its band, a band at a time; a chunk shorter than its rows (a
        // truncated one) leaves the columns past its end as they are.
        if c1 <= c0 {
            continue;
        }
        let first = (src_row + c0 - g.x0) * g.spp;
        let dst = dst_row + c0 - w.x;
        let pixels = vals.get(first..first + (c1 - c0) * g.spp);
        for &(sample, band) in map {
            let out = out.part(band * band_len + dst, c1 - c0);
            // Whole pixels of 2 to 4 samples, as arrays: the copy is vectorized.
            match (g.spp, pixels) {
                (2, Some(p)) if sample < 2 => sample_of(out, p.as_chunks::<2>().0, sample),
                (3, Some(p)) if sample < 3 => sample_of(out, p.as_chunks::<3>().0, sample),
                (4, Some(p)) if sample < 4 => sample_of(out, p.as_chunks::<4>().0, sample),
                _ => {
                    let src = vals.get(first + sample..).unwrap_or_default().iter().step_by(g.spp);
                    for (o, v) in out.iter_mut().zip(src) {
                        *o = *v;
                    }
                }
            }
        }
    }
}

crate::ops::window::avx2_rows! {
    /// Sample `sample` of each pixel of `N` samples, into `out`.
    fn sample_of[T: Copy, const N: usize](out: &mut [T], pixels: &[[T; N]], sample: usize) {
        for (o, p) in out.iter_mut().zip(pixels) {
            *o = p[sample];
        }
    }
}

/// Whether the decoder's image is CMYK that GDAL reads through libtiff's RGBA interface, as RGBA
/// (GDAL 3.12.1 `GTiffDataset::OpenOffset`: `bTreatAsRGBA` for PHOTOMETRIC_SEPARATED of at most 8
/// bits when `TIFFRGBAImageOK`; libtiff 4.7 `TIFFRGBAImageOK` wants InkSet CMYK and 4 samples or
/// more, and its put routines exist for 8-bit samples, of 4 samples when planar). Other CMYK
/// images are left as they are stored.
pub(crate) fn reads_cmyk_as_rgba<R: Read + Seek>(dec: &mut Decoder<R>, samples: usize, data_type: DataType) -> Result<bool> {
    if dec.find_tag_unsigned::<u16>(Tag::PhotometricInterpretation).map_err(tiff_err)? != Some(5) {
        return Ok(false);
    }
    let bits = dec.find_tag_unsigned_vec::<u16>(Tag::BitsPerSample).map_err(tiff_err)?.and_then(|v| v.first().copied()).unwrap_or(1);
    let format = dec.find_tag_unsigned_vec::<u16>(Tag::SampleFormat).map_err(tiff_err)?.and_then(|v| v.first().copied()).unwrap_or(1);
    let inkset = dec.find_tag_unsigned::<u16>(Tag::Unknown(332)).map_err(tiff_err)?.unwrap_or(1);
    let planar = dec.find_tag_unsigned::<u16>(Tag::PlanarConfiguration).map_err(tiff_err)? == Some(2);
    Ok(bits == 8 && format == 1 && data_type == DataType::U8 && inkset == 1 && samples >= 4 && (!planar || samples == 4))
}

/// RGBA from 8-bit CMYK planes (`cmyk`: C, M, Y and K, `n` samples each), as libtiff's
/// `putRGBcontig8bitCMYKtile` and `putCMYKseparate8bittile` compute it: `k = 255 - K`, each color
/// `k * (255 - C) / 255` in integers, alpha 255. Returns the bands asked for (1 red, 2 green, 3
/// blue, 4 alpha), band-major.
pub(crate) fn cmyk_to_rgba(cmyk: &[u8], n: usize, bands: &[usize]) -> Result<RasterData> {
    let what = "the window";
    let mut out = Vec::new();
    crate::dataset::fallible::reserve(&mut out, crate::dataset::fallible::len(&[bands.len(), n], what)?, what)?;
    let plane = |i: usize| &cmyk[i * n..(i + 1) * n];
    for &b in bands {
        match b {
            1..=3 => out.extend(plane(b - 1).iter().zip(plane(3)).map(|(&c, &k)| ((u32::from(255 - k) * u32::from(255 - c)) / 255) as u8)),
            _ => out.extend(std::iter::repeat_n(255u8, n)),
        }
    }
    Ok(RasterData::U8(out))
}

/// [`RasterData::new_filled`], or an error when the samples cannot be allocated: a header can
/// declare an image of terabytes, whose full window would abort the process. Allocated as
/// [`crate::dataset::fallible::raster_data`] allocates: zeros from the allocator zeroed, their
/// pages untouched until written.
fn try_new_filled(data_type: DataType, len: usize, value: f64) -> Result<RasterData> {
    crate::dataset::fallible::raster_data(data_type, len, value, "the window")
        .map_err(|_| Error::InvalidArgument(format!("a window of {len} samples is too large to allocate")))
}

/// The pixel type of the decoder's current image, from `BitsPerSample` and `SampleFormat`, and
/// whether its samples are complex (`SampleFormat` 5 or 6, GDAL's `CInt16`, `CInt32`, `CFloat32`
/// and `CFloat64`): the type is then that of their real and imaginary parts, each sample two
/// values of it (see [`RasterDataset::complex`]).
pub(crate) fn sample_type<R: Read + Seek>(dec: &mut Decoder<R>) -> Result<(DataType, bool)> {
    let bits = dec.find_tag_unsigned_vec::<u16>(Tag::BitsPerSample).map_err(tiff_err)?.and_then(|v| v.first().copied()).unwrap_or(1);
    let format = dec.find_tag_unsigned_vec::<u16>(Tag::SampleFormat).map_err(tiff_err)?.and_then(|v| v.first().copied()).unwrap_or(1);
    Ok(match (format, bits) {
        // GDAL 3.12.1 `GTiffRasterBand::GTiffRasterBand`: complex integers of 32 and 64 bits,
        // complex floats of 64 and 128 bits (its CFloat16, of 32 bits, is not read).
        (5, 32) => (DataType::I16, true),
        (5, 64) => (DataType::I32, true),
        (6, 64) => (DataType::F32, true),
        (6, 128) => (DataType::F64, true),
        (2, 8) => (DataType::I8, false),
        (2, 16) => (DataType::I16, false),
        (2, 32) => (DataType::I32, false),
        (2, 64) => (DataType::I64, false),
        (3, 16 | 32) => (DataType::F32, false),
        (3, 64) => (DataType::F64, false),
        (_, 1..=8) => (DataType::U8, false),
        // Packed samples (GDAL's NBITS) are read as the type GDAL gives them.
        (1, 9..=16) => (DataType::U16, false),
        (1, 17..=32) => (DataType::U32, false),
        (_, 64) => (DataType::U64, false),
        _ => return Err(Error::Unsupported(format!("TIFF samples of {bits} bits (format {format}) are not supported"))),
    })
}

/// Refuses a per-call thread budget of 0, which [`crate::with_thread_limit`] would read as 1.
fn check_max_threads(max_threads: usize) -> Result<()> {
    if max_threads == 0 {
        return Err(Error::InvalidArgument("max_threads must be at least 1".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// A file in a remote Zarr store's tree is taken for its own format (a VRT stays a VRT, and
    /// is opened only when it reads by window); a store's names are Zarr.
    #[cfg(feature = "zarr")]
    #[test]
    fn window_reads_take_files_in_a_zarr_tree_for_their_own_format() {
        use crate::formats::RasterDriver;
        assert_eq!(window_driver("s3://b/x.zarr/m.vrt"), Some(RasterDriver::VRT));
        assert_eq!(window_driver("https://h/x.zarr/m.tif"), Some(RasterDriver::GTiff));
        assert_eq!(window_driver("s3://b/x.zarr"), Some(RasterDriver::Zarr));
        assert_eq!(window_driver("s3://b/x.zarr/group/array"), Some(RasterDriver::Zarr));
        assert_eq!(window_driver("ZARR:\"/data/x\""), Some(RasterDriver::Zarr));
    }

    /// A GeoTIFF is opened to be copied by window; a format read whole, or a file the lazy reader
    /// cannot open (which the whole read may still read, through GDAL, or report), is left to
    /// the whole read.
    #[test]
    fn open_raster_by_window_leaves_other_inputs_to_the_whole_read() {
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let opened = super::open_raster_by_window(data.join("approx_min_max_mask_blocks.tif").to_str().unwrap());
        assert!(opened.is_some_and(|r| r.reads_by_window()));
        // A JPEG 2000 file is opened lazily too: its mask, if any, is copied with it.
        #[cfg(feature = "jp2")]
        assert!(super::open_raster_by_window(data.join("jp2_gdal_metadata_box.jp2").to_str().unwrap()).is_some());
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str, text: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, text).unwrap();
            p.to_str().unwrap().to_string()
        };
        // A format read whole is not opened at all (a valid grid would be read whole all the same);
        // a broken VRT or TIFF, or a `GDAL:` path, is left for the whole read to open or report.
        assert!(super::open_raster_by_window(&path("a.asc", "not opened")).is_none());
        assert!(super::open_raster_by_window(&path("a.vrt", "<VRTDataset broken")).is_none());
        assert!(super::open_raster_by_window(&path("a.tif", "not a TIFF")).is_none());
        assert!(super::open_raster_by_window(&format!("GDAL:{}", data.join("approx_min_max_mask_blocks.tif").display())).is_none());
    }

    /// A transient metadata read must remain retryable, rather than become cached absence.
    #[test]
    fn overview_metadata_read_error_can_be_retried() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct Reader {
            inner: std::io::Cursor<Vec<u8>>,
            fail: Arc<AtomicBool>,
        }
        impl std::io::Read for Reader {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                if self.fail.swap(false, Ordering::Relaxed) {
                    return Err(std::io::Error::other("temporary read failure"));
                }
                self.inner.read(bytes)
            }
        }
        impl std::io::Seek for Reader {
            fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(position)
            }
        }
        let mut bytes = std::io::Cursor::new(Vec::new());
        {
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut bytes).unwrap();
            let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(1, 1).unwrap();
            image
                .encoder()
                .write_tag(
                    tiff::tags::Tag::Unknown(42112),
                    "<GDALMetadata><Item name=\"RESAMPLING\" sample=\"0\">AVERAGE_BIT2GRAYSCALE</Item></GDALMetadata>",
                )
                .unwrap();
            image.write_data(&[0u8]).unwrap();
        }
        let fail = Arc::new(AtomicBool::new(false));
        let mut decoder =
            tiff::decoder::Decoder::new(Reader { inner: std::io::Cursor::new(bytes.into_inner()), fail: fail.clone() }).unwrap();
        fail.store(true, Ordering::Relaxed);
        assert!(super::overview_resampling_metadata(&mut decoder).is_err());
        assert_eq!(super::overview_resampling_metadata(&mut decoder).unwrap().as_deref(), Some("AVERAGE_BIT2GRAYSCALE"));
    }

    #[test]
    fn window_allocation_capacity_overflow_returns_an_error() {
        let error = super::try_new_filled(crate::DataType::F64, usize::MAX, 0.0).unwrap_err();
        assert!(matches!(error, crate::Error::InvalidArgument(ref message) if message.contains("too large to allocate")));
    }

    use super::*;

    #[test]
    fn buffered_sparse_source_reads_seeks_and_prefetches_through_the_buffer() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let file = crate::sparse::SparseFile::with_block_size(data.len() as u64, 4096);
        file.insert(0, &data);

        let mut source = Source::Sparse(BufReader::with_capacity(1024, SparseBlockReader::new(file)));
        source.seek(SeekFrom::Start(150_000)).unwrap();
        let mut buf = vec![0u8; 1000];
        source.read_exact(&mut buf).unwrap();
        assert_eq!(buf, data[150_000..151_000]);

        let file = crate::sparse::SparseFile::with_block_size(data.len() as u64, 4096);
        let source = Source::Sparse(BufReader::with_capacity(1024, SparseBlockReader::new(file.clone())));
        // Prefetch reaches the SparseFile under the buffer and records whole blocks.
        assert!(source.prefetch(&[(10_000, 100)]).is_err());
        assert_eq!(file.missing(), [(8192, 4096)]);
        file.insert(8192, &data[8192..12288]);
        assert!(source.prefetch(&[(10_000, 100)]).is_ok());
        assert!(file.missing().is_empty());
    }

    #[test]
    fn sparse_read_ahead_stops_at_the_current_block_boundary() {
        for block in [4096, 65536] {
            let file = crate::sparse::SparseFile::with_block_size(4 * block, block);
            let capacity = (block as usize).min(SPARSE_BUFFER_BYTES);
            let mut source = Source::Sparse(BufReader::with_capacity(capacity, SparseBlockReader::new(file.clone())));
            source.seek(SeekFrom::Start(block - 1)).unwrap();
            assert!(source.read_exact(&mut [0]).is_err());
            assert_eq!(file.missing(), [(0, block)]);
        }
    }

    #[test]
    fn explicit_large_sparse_reads_keep_batched_missing_ranges() {
        let file = crate::sparse::SparseFile::with_block_size(100_000, 4096);
        let mut source = Source::Sparse(BufReader::with_capacity(4096, SparseBlockReader::new(file.clone())));
        source.seek(SeekFrom::Start(100)).unwrap();
        assert!(source.read_exact(&mut [0; 16_384]).is_err());
        assert_eq!(file.missing(), [(0, 5 * 4096)]);
    }

    #[test]
    fn memory_header_preserves_metadata_without_pixels() {
        let cfg = crate::raster::RasterConfig { cols: 4, rows: 3, bands: 2, data_type: DataType::I32, ..Default::default() };
        let raster = crate::raster::Raster::from_data_native(cfg, RasterData::I32((0..24).collect())).unwrap();
        let mut dataset = RasterDataset::new(raster, true);
        dataset.set_geo_transform([10., 2., 0.1, 20., 0.2, -3.]);
        dataset.complex = true;
        dataset.geolocation = Some(crate::Geolocation {
            srs: "EPSG:4326".into(),
            x_dataset: "x.tif".into(),
            y_dataset: "y.tif".into(),
            x_band: 1,
            y_band: 2,
            pixel_offset: 0.,
            line_offset: 0.,
            pixel_step: 2.,
            line_step: 2.,
            pixel_center: true,
        });
        dataset.band_metadata = vec![crate::BandMetadata { color_interp: Some("Gray".into()), ..Default::default() }];
        dataset.raster.metadata = vec![("example".into(), "value".into())];
        let lazy = LazyRaster::from(dataset.clone());
        let header = lazy.header();
        assert_eq!(header.raster.data.len(), 0);
        assert_eq!(header.geo_transform(), dataset.geo_transform());
        assert_eq!(header.geolocation, dataset.geolocation);
        assert_eq!(header.band_metadata, dataset.band_metadata);
        assert_eq!(header.complex, dataset.complex);
        assert_eq!(header.raster.metadata, dataset.raster.metadata);
        assert_eq!(header.raster.cols, 4);
        assert_eq!(lazy.dataset().unwrap().raster.data.len(), 24);
    }

    /// Unknown overview widths must not inherit a packed base width (GDAL 3.13.3 NBITS).
    #[test]
    fn unknown_overview_widths_do_not_clip_copied_samples() {
        struct UnknownWidth;
        impl WindowSource for UnknownWidth {
            fn level_sample_bits(&self, overview: Option<usize>) -> Option<u16> {
                overview.is_none().then_some(9)
            }
            fn overviews(&self) -> Vec<(usize, usize)> {
                vec![(2, 2)]
            }
            fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                Ok(RasterData::U16(vec![if level == 0 { 10 } else { 2000 }; window.width * window.height * bands.len()]))
            }
        }
        let cfg = crate::raster::RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::U16, ..Default::default() };
        let mut header = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U16(vec![10; 16])).unwrap(), false);
        header.set_sample_bits(9);
        let mut source = LazyRaster::from_source(header, Box::new(UnknownWidth));
        assert_eq!(source.widest_sample_bits(), None);
        let base = source.read_window(Window::full(4, 4), &WindowOptions::default()).unwrap();
        let inherited = |ds: &RasterDataset| {
            crate::RasterWriteOptions::default()
                .inherited_from(ds, Some(crate::formats::RasterDriver::GTiff))
                .creation_options
                .iter()
                .find(|(key, _)| key == "NBITS")
                .map(|(_, value)| value.parse::<u16>().unwrap())
        };
        assert_eq!(inherited(&base), Some(9));
        assert_eq!(source.widest_sample_bits(), None);
        let selected = source.read_window(Window::full(2, 2), &WindowOptions { overview: Some(0), ..Default::default() }).unwrap();
        assert_eq!(inherited(&selected), None);
        assert_eq!(selected.raster.data.to_f64_vec(), vec![2000.0; 4]);
        let translated = crate::ops::translate::translate_lazy(
            &mut source,
            &crate::ops::translate::TranslateOptions {
                out_size: Some((crate::ops::translate::Size::Pixels(2), crate::ops::translate::Size::Pixels(2))),
                ..Default::default()
            },
            crate::ops::overview::OverviewSelection::Auto,
        )
        .unwrap();
        assert_eq!(inherited(&translated), None);
        assert_eq!(translated.raster.data.to_f64_vec(), vec![2000.0; 4]);
        for overview in [crate::ops::overview::OverviewSelection::Level(0), crate::ops::overview::OverviewSelection::Auto] {
            let read = source.read_resampled(&crate::ResampledReadOptions { size: (2, 2), overview, ..Default::default() }).unwrap();
            assert_eq!(inherited(&read), None);
            assert_eq!(read.raster.data.to_f64_vec(), vec![2000.0; 4]);
        }
    }

    #[test]
    fn shares_loaded_buffers_and_lazy_window_readers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingSource(Arc<AtomicUsize>);
        impl WindowSource for CountingSource {
            fn overviews(&self) -> Vec<(usize, usize)> {
                vec![(512, 512)]
            }
            fn block_size(&self) -> Option<(usize, usize)> {
                Some((16, 16))
            }
            fn alpha_band(&self) -> Option<usize> {
                Some(2)
            }
            fn has_mask(&self) -> bool {
                true
            }
            fn read_mask(&mut self, _: usize, window: Window) -> Result<Option<Vec<u8>>> {
                Ok(Some(vec![255; window.width * window.height]))
            }
            fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                assert!(window.width <= 4 && window.height <= 4, "a shared source must stay windowed");
                let n = window.width * window.height * bands.len();
                self.0.fetch_add(n, Ordering::Relaxed);
                Ok(RasterData::U8(vec![10 + level as u8; n]))
            }
        }
        let cfg = crate::raster::RasterConfig { cols: 1024, rows: 1024, bands: 2, data_type: DataType::U8, ..Default::default() };
        let ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![7; 2 * 1024 * 1024])).unwrap(), false);
        let mut memory = LazyRaster::from(ds);
        let loaded = memory.shared();
        assert!(std::ptr::eq(memory.dataset().unwrap(), loaded.dataset().unwrap()));
        assert!(!memory.is_lazy() && !loaded.is_lazy());
        let pixels = Arc::new(AtomicUsize::new(0));
        let mut source = LazyRaster::from_source(memory.header(), Box::new(CountingSource(pixels.clone())));
        let mut shared = source.shared();
        let mut again = source.shared();
        assert_eq!(pixels.load(Ordering::Relaxed), 0);
        assert!(source.is_lazy() && shared.is_lazy());
        assert_eq!(shared.overviews(), vec![(512, 512)]);
        assert_eq!(shared.block_size(), Some((16, 16)));
        assert_eq!(shared.alpha_band(), Some(2));
        let window = Window::new(2, 3, 2, 2);
        assert_eq!(shared.read_mask(window, Some(0)).unwrap(), Some(vec![255; 4]));
        for reader in [&mut source, &mut shared, &mut again] {
            let read = reader.read_window(window, &WindowOptions { bands: vec![2, 1, 2], overview: Some(0) }).unwrap();
            assert_eq!(read.raster.data.to_f64_vec(), vec![11.; 12]);
        }
        assert_eq!(pixels.load(Ordering::Relaxed), 36);
    }

    /// Copied overviews are held in strips of the size of the full resolution's.
    #[test]
    fn copied_overviews_are_read_in_strips_of_32_mb() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overviews.tif").to_string_lossy().into_owned();
        let cfg = crate::RasterConfig { cols: 256, rows: 256, bands: 1, data_type: DataType::U16, nodata: 0.0, ..Default::default() };
        let ds = RasterDataset::new(crate::Raster::from_data(cfg, vec![1.0; 256 * 256]).unwrap(), true);
        let options =
            crate::RasterWriteOptions { tile_size: Some(64), creation_options: vec![("TILED".into(), "YES".into())], ..Default::default() };
        crate::write_raster_dataset(&ds, &path, &options).unwrap();
        let levels = crate::ops::overview::OverviewOptions { levels: vec![2], ..Default::default() };
        crate::ops::overview::add_overviews(&path, &levels).unwrap();
        let r = LazyRaster::open(&path).unwrap();
        // As wide as a 65536-pixel-wide source's first overview: 64 KB a row. A memory limit may lower it.
        let (rows, aligned) = r.overview_strip_rows(0, 32768);
        assert!(aligned && rows <= 512, "{rows} rows of 64 KB");
    }

    /// A masked input larger than one strip must never be requested whole, for pixels or masks.
    #[test]
    fn masked_geotiff_writes_keep_pixel_and_mask_reads_windowed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct MaskedSource(Arc<AtomicUsize>);
        const WIDTH: usize = 128;
        const HEIGHT: usize = 65537;
        impl WindowSource for MaskedSource {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn block_size(&self) -> Option<(usize, usize)> {
                Some((WIDTH, 16))
            }
            fn has_mask(&self) -> bool {
                true
            }
            fn input_paths(&self) -> Result<Vec<String>> {
                Ok(Vec::new())
            }
            fn read_mask(&mut self, _: usize, window: Window) -> Result<Option<Vec<u8>>> {
                assert!(window.height < HEIGHT, "the source mask must stay windowed");
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(Some(
                    (0..window.width * window.height).map(|i| if (window.x + i % window.width) < WIDTH / 2 { 0 } else { 255 }).collect(),
                ))
            }
            fn read(&mut self, _: usize, window: Window, _: &[usize]) -> Result<RasterData> {
                assert!(window.height < HEIGHT, "the source pixels must stay windowed");
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(RasterData::F64(vec![100.; window.width * window.height]))
            }
        }
        let grid = crate::ops::Grid { width: WIDTH, height: HEIGHT, geo_transform: [0., 1., 0., HEIGHT as f64, 0., -1.] };
        let header = crate::ops::raster_header(grid, DataType::F64, 1, None, &crate::crs::SpatialRef::parse("EPSG:3857").unwrap()).unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let mut source = LazyRaster::from_source(header, Box::new(MaskedSource(reads.clone())));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("masked.tif");
        source
            .write(path.to_str().unwrap(), &crate::RasterWriteOptions { compression: Some("DEFLATE".into()), ..Default::default() })
            .unwrap();
        // A pixel read and a mask read per strip (three strips of 32 MiB; more under a memory limit).
        let strips = HEIGHT.div_ceil(crate::ops::strips::strip_rows_of_blocks(WIDTH, 1, 8, Some(16), None));
        assert_eq!(reads.load(Ordering::Relaxed), 2 * strips);
        let mut output = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        let window = Window::new(WIDTH / 2 - 1, HEIGHT - 2, 2, 2);
        assert_eq!(output.read_mask(window, None).unwrap(), Some(vec![0, 255, 0, 255]));
        assert_eq!(output.read_window(window, &Default::default()).unwrap().raster.data.to_f64_vec(), vec![100.; 4]);
    }

    /// A source that cannot list the files it reads is still written as a tile archive (read
    /// whole), the archive the raster in memory gives.
    #[cfg(all(feature = "tiles", not(target_family = "wasm")))]
    #[test]
    fn writes_a_tile_archive_from_a_source_without_an_inventory() {
        struct Uninventoried(RasterDataset);
        impl WindowSource for Uninventoried {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                assert_eq!(level, 0);
                let (cols, rows) = (self.0.raster.cols, self.0.raster.rows);
                let all = self.0.raster.data.to_f64_vec();
                let mut v = Vec::with_capacity(window.width * window.height * bands.len());
                for &b in bands {
                    for y in window.y..window.y + window.height {
                        let row = ((b - 1) * rows + y) * cols;
                        v.extend_from_slice(&all[row + window.x..row + window.x + window.width]);
                    }
                }
                Ok(RasterData::from_f64_vec(DataType::U8, v))
            }
        }
        let res = 2.0 * 6378137.0 * std::f64::consts::PI / 256.0 / 1024.0;
        let cfg = crate::raster::RasterConfig {
            cols: 300,
            rows: 200,
            bands: 1,
            x_min: 1000.0 * res,
            y_min: 2000.0 * res,
            cell_size: res,
            data_type: DataType::U8,
            crs: crate::crs::SpatialRef::from_epsg(3857).unwrap().to_crs_info(),
            ..Default::default()
        };
        let data = RasterData::from_f64_vec(DataType::U8, (0..300 * 200).map(|i| (i % 251) as f64).collect());
        let ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, data).unwrap(), false);
        let mut lazy = LazyRaster::from_source(LazyRaster::from(ds.clone()).header(), Box::new(Uninventoried(ds.clone())));
        assert!(lazy.input_paths().is_err());
        let dir = tempfile::tempdir().unwrap();
        let options = crate::RasterWriteOptions { creation_options: vec![("MAXZOOM".into(), "10".into())], ..Default::default() };
        for name in ["tiles.pmtiles", "tiles.mbtiles"] {
            let (lazy_dir, memory_dir) = (dir.path().join("lazy"), dir.path().join("memory"));
            std::fs::create_dir_all(&lazy_dir).unwrap();
            std::fs::create_dir_all(&memory_dir).unwrap();
            let (written, expected) = (lazy_dir.join(name), memory_dir.join(name));
            lazy.write(written.to_str().unwrap(), &options).unwrap();
            crate::write_raster_dataset(&ds, expected.to_str().unwrap(), &options).unwrap();
            assert!(std::fs::read(&written).unwrap() == std::fs::read(&expected).unwrap(), "{name}");
        }
    }

    #[test]
    fn window_fits() {
        assert!(Window::new(0, 0, 10, 10).fits(10, 10));
        assert!(!Window::new(1, 0, 10, 10).fits(10, 10));
        assert!(!Window::new(0, 0, 0, 10).fits(10, 10));
        assert!(!Window::new(usize::MAX, 0, 2, 1).fits(10, 10));
    }

    #[test]
    fn places_chunk_parts() {
        // A 4x3 chunk (padded to 5 columns) of 2 samples at (4, 2), cropped to 3x2 at the image edge.
        let vals: Vec<u16> = (0..5 * 3 * 2).collect();
        let g = ChunkGeom { x0: 4, y0: 2, dw: 3, dh: 2, spp: 2 };
        let w = Window::new(5, 3, 4, 2);
        let mut out = vec![0u16; 2 * 4 * 2];
        // Sample 1 to band 0, sample 0 to band 1.
        place(&mut out, &vals[..5 * 2 * 2], &g, w, &[(1, 0), (0, 1)]);
        // The window's row 0 is the chunk's row 1; its columns 0-1 are the chunk's columns 1-2.
        let src = |r: usize, c: usize, s: usize| ((r * 5 + c) * 2 + s) as u16;
        assert_eq!(&out[0..4], &[src(1, 1, 1), src(1, 2, 1), 0, 0]);
        assert_eq!(&out[4..8], &[0; 4]);
        assert_eq!(&out[8..12], &[src(1, 1, 0), src(1, 2, 0), 0, 0]);
    }

    #[test]
    fn cuts_windows_in_memory() {
        let cfg = crate::raster::RasterConfig { cols: 4, rows: 3, bands: 2, data_type: DataType::I32, ..Default::default() };
        let data = RasterData::I32((0..24).collect());
        let r = crate::raster::Raster::from_data_native(cfg, data).unwrap();
        let RasterData::I32(v) = cut(&r, Window::new(1, 1, 2, 2), &[2]) else { panic!() };
        assert_eq!(v, vec![17, 18, 21, 22]);
    }

    /// A local VRT named `.tif` (or without an extension) opens as a VRT, as GDAL's VRT
    /// driver identifies it by its content.
    #[test]
    fn a_local_vrt_opens_whatever_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.tif").to_str().unwrap().to_string();
        let cfg = crate::raster::RasterConfig { cols: 8, rows: 8, bands: 1, data_type: DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, RasterData::U8((0..64).collect())).unwrap();
        let options = crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() };
        crate::write_raster_dataset(&RasterDataset::with_driver(r, RasterDriver::GTiff, false), &src, &options).unwrap();
        let vrt = format!(
            "<VRTDataset rasterXSize=\"8\" rasterYSize=\"8\"><VRTRasterBand dataType=\"Byte\" band=\"1\"><SimpleSource>\
<SourceFilename relativeToVRT=\"0\">{src}</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>"
        );
        for name in ["pointer.vrt", "disguised.tif", "no_extension"] {
            let path = dir.path().join(name).to_str().unwrap().to_string();
            std::fs::write(&path, &vrt).unwrap();
            let mut r = LazyRaster::open(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            let RasterData::U8(v) = r.read().unwrap().raster.data else { panic!("{name}") };
            assert_eq!(v, (0..64).collect::<Vec<u8>>(), "{name}");
        }
    }

    /// 8-bit CMYK reads as GDAL reads it through libtiff's RGBA interface: RGBA, by libtiff's
    /// integer formula, alpha 255; 16-bit CMYK is left as stored.
    #[test]
    fn cmyk_reads_as_rgba() {
        // libtiff: k = 255 - K; R = k * (255 - C) / 255 (integer division).
        let n = 3;
        let cmyk = [121u8, 0, 255, 229, 0, 255, 158, 0, 255, 159, 0, 255];
        let RasterData::U8(rgba) = cmyk_to_rgba(&cmyk, n, &[1, 2, 3, 4]).unwrap() else { panic!() };
        assert_eq!(rgba, [50, 255, 0, 9, 255, 0, 36, 255, 0, 255, 255, 255]);
        let RasterData::U8(b) = cmyk_to_rgba(&cmyk, n, &[3, 1]).unwrap() else { panic!() };
        assert_eq!(b, [36, 255, 0, 50, 255, 0]);
        // A 2 x 1 strip of CMYK, 8 and 16 bits.
        for (bits, as_rgba) in [(8u16, true), (16, false)] {
            let samples: Vec<u16> = vec![121, 229, 158, 159, 0, 0, 0, 0];
            let data: Vec<u8> =
                if bits == 8 { samples.iter().map(|v| *v as u8).collect() } else { samples.iter().flat_map(|v| v.to_le_bytes()).collect() };
            let tags: [(u16, u16, u32); 9] = [
                (256, 3, 2),
                (257, 3, 1),
                (258, 3, u32::from(bits)),
                (259, 3, 1),
                (262, 3, 5),
                (273, 4, 0),
                (277, 3, 4),
                (278, 3, 1),
                (279, 4, data.len() as u32),
            ];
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
            b.extend(&data);
            let mut r = LazyRaster::from_tiff_bytes(b).unwrap().unwrap();
            assert_eq!(r.band_count(), 4);
            let got = r.read().unwrap().raster.data;
            match (as_rgba, got) {
                (true, RasterData::U8(v)) => assert_eq!(v, [50, 255, 9, 255, 36, 255, 255, 255], "{bits} bits"),
                (false, RasterData::U16(v)) => assert_eq!(v, [121, 0, 229, 0, 158, 0, 159, 0], "{bits} bits"),
                (_, other) => panic!("{bits} bits: {:?}", other.data_type()),
            }
        }
    }

    /// A GeoTIFF whose own transform is `(1, 0, 0, 0, -1, H)`, H its height, has a geotransform;
    /// one without georeferencing tags has none, though both read `(0, 1, 0, H, 0, -1)`.
    #[test]
    fn says_whether_a_geotiff_has_a_geotransform() {
        let dir = tempfile::tempdir().unwrap();
        for (name, georeferenced) in [("flipped.tif", true), ("plain.tif", false)] {
            let path = dir.path().join(name).to_str().unwrap().to_string();
            let cfg = crate::raster::RasterConfig {
                cols: 8,
                rows: 6,
                bands: 1,
                data_type: DataType::U8,
                x_min: 0.0,
                y_min: 0.0,
                cell_size: 1.0,
                ..Default::default()
            };
            let r = crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![1; 48])).unwrap();
            let options = crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() };
            let mut ds = RasterDataset::with_driver(r, RasterDriver::GTiff, false);
            let bytes = if georeferenced {
                ds.affine = Some([0.0, 1.0, 0.0, 6.0, 0.0, -1.0]);
                crate::write_raster_dataset(&ds, &path, &options).unwrap();
                std::fs::read(&path).unwrap()
            } else {
                // The same strip, without its georeferencing tags.
                crate::write_raster_dataset(&ds, &path, &options).unwrap();
                strip_georeferencing(std::fs::read(&path).unwrap())
            };
            let r = LazyRaster::from_tiff_bytes(bytes).unwrap().unwrap();
            assert_eq!(r.geo_transform(), [0.0, 1.0, 0.0, 6.0, 0.0, -1.0], "{name}");
            assert_eq!(r.geotiff_has_geo_transform(), Some(georeferenced), "{name}");
        }
    }

    /// A little-endian classic TIFF with its ModelPixelScale, ModelTiepoint and
    /// ModelTransformation entries renamed to an unknown private tag.
    fn strip_georeferencing(mut b: Vec<u8>) -> Vec<u8> {
        assert_eq!(&b[..4], b"II*\0");
        let ifd = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
        let n = u16::from_le_bytes(b[ifd..ifd + 2].try_into().unwrap()) as usize;
        for i in 0..n {
            let at = ifd + 2 + 12 * i;
            if matches!(u16::from_le_bytes(b[at..at + 2].try_into().unwrap()), 33550 | 33922 | 34264) {
                b[at..at + 2].copy_from_slice(&65000u16.to_le_bytes());
            }
        }
        b
    }

    /// A `.msk` sidecar (#201) is read as the per-dataset mask, except under
    /// `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, where GDAL 3.12.1 reads no sidecar and the mask
    /// is all valid (`test_empty_dir_ignores_msk_sidecars` compares with GDAL).
    #[test]
    fn msk_sidecars_are_not_read_under_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("m.tif").to_str().unwrap().to_string();
        let write = |path: &str, data: RasterData| {
            let cfg = crate::raster::RasterConfig { cols: 8, rows: 8, bands: 1, data_type: DataType::U8, ..Default::default() };
            let r = crate::raster::Raster::from_data_native(cfg, data).unwrap();
            let options = crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() };
            crate::write_raster_dataset(&RasterDataset::with_driver(r, RasterDriver::GTiff, false), path, &options).unwrap();
        };
        write(&tif, RasterData::U8(vec![7; 64]));
        write(&format!("{tif}.msk"), RasterData::U8((0..64).map(|i| if i < 32 { 0 } else { 255 }).collect()));
        let mut r = LazyRaster::open(&tif).unwrap();
        assert!(r.has_mask());
        let mask = r.read_mask(Window::full(8, 8), None).unwrap().unwrap();
        assert_eq!(mask.iter().filter(|v| **v == 0).count(), 32);
        crate::config::push_scope(std::collections::HashMap::from([(
            "GDAL_DISABLE_READDIR_ON_OPEN".to_string(),
            Some("EMPTY_DIR".to_string()),
        )]));
        let opened = LazyRaster::open(&tif);
        crate::config::pop_scope();
        assert!(!opened.unwrap().has_mask(), "EMPTY_DIR: no sidecar is read");
    }

    /// A GeoTIFF or COG written whole over a file, as `write_raster_dataset` does, removes the `.msk`
    /// sidecar of the file it replaces (matching GDAL 3.13.3): it would mask the new file's pixels.
    /// An orphan `.msk` beside no existing file, or a write with `keep_mask_sidecar`, keeps it.
    #[test]
    fn a_whole_write_removes_the_stale_msk_sidecar() {
        for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
            let dir = tempfile::tempdir().unwrap();
            let tif = dir.path().join("w.tif").to_str().unwrap().to_string();
            let msk = format!("{tif}.msk");
            let write = |path: &str, value: u8, keep_mask_sidecar: bool| {
                let cfg = crate::raster::RasterConfig { cols: 8, rows: 8, bands: 1, data_type: DataType::U8, ..Default::default() };
                let r = crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![value; 64])).unwrap();
                let options = crate::RasterWriteOptions { driver: Some(driver), keep_mask_sidecar, ..Default::default() };
                crate::write_raster_dataset(&RasterDataset::with_driver(r, driver, false), path, &options).unwrap();
            };
            // Orphan .msk with no existing output file stays, as in GDAL 3.13.3.
            write(&msk, 0, false);
            write(&tif, 7, false);
            assert!(std::path::Path::new(&msk).exists(), "{driver:?}: orphan .msk stays");
            assert!(LazyRaster::open(&tif).unwrap().has_mask());
            // Overwriting with keep_mask_sidecar keeps the sidecar.
            write(&tif, 8, true);
            assert!(std::path::Path::new(&msk).exists(), "{driver:?}: keep_mask_sidecar preserves .msk");
            // Overwriting an existing file without keep_mask_sidecar removes its stale .msk.
            write(&tif, 9, false);
            assert!(!std::path::Path::new(&msk).exists(), "{driver:?}");
            let mut r = LazyRaster::open(&tif).unwrap();
            assert!(!r.has_mask(), "{driver:?}");
            assert_eq!(r.read().unwrap().raster.data.to_f64_vec(), vec![9.0; 64]);
        }
    }

    /// A GeoTIFF or COG written whole over a file removes the `.ovr` (and `.msk.ovr`) sidecar of the
    /// file it replaces (GDAL 3.13.3 deletes them): the old overviews would be served for the new
    /// file. An orphan `.ovr` beside no existing file, or one that is a source of the write, stays.
    #[test]
    fn a_whole_write_removes_the_stale_ovr_sidecar() {
        for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
            let dir = tempfile::tempdir().unwrap();
            let tif = dir.path().join("w.tif").to_str().unwrap().to_string();
            let (ovr, msk_ovr) = (format!("{tif}.ovr"), format!("{tif}.msk.ovr"));
            let write = |path: &str, size: usize, value: u8, keep_mask_sidecar: bool| {
                let cfg = crate::raster::RasterConfig { cols: size, rows: size, bands: 1, data_type: DataType::U8, ..Default::default() };
                let r = crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![value; size * size])).unwrap();
                let options = crate::RasterWriteOptions { driver: Some(driver), keep_mask_sidecar, ..Default::default() };
                crate::write_raster_dataset(&RasterDataset::with_driver(r, driver, false), path, &options).unwrap();
            };
            let overview = |path: &str| {
                let mut r = LazyRaster::open(path).unwrap();
                let opts = crate::WindowOptions { overview: Some(0), ..Default::default() };
                (r.overviews().len(), r.read_window(crate::Window::full(8, 8), &opts).map(|d| d.raster.data.to_f64_vec()))
            };
            // Orphan .ovr with no existing output file stays, and the new file reads it.
            write(&ovr, 8, 7, false);
            write(&msk_ovr, 8, 7, false);
            write(&tif, 16, 7, false);
            assert!(std::path::Path::new(&ovr).exists(), "{driver:?}: orphan .ovr stays");
            assert_eq!(overview(&tif).1.unwrap(), vec![7.0; 64]);
            // Overwriting with a sidecar as a source keeps them.
            for source in [&ovr, &msk_ovr] {
                let mut options = crate::RasterWriteOptions { driver: Some(driver), ..Default::default() };
                LazyRaster::open(source).unwrap().keep_source_mask(&mut options, &tif);
                assert!(options.keep_mask_sidecar, "{driver:?}: {source} is a source");
                let mut by_path = crate::RasterWriteOptions { driver: Some(driver), ..Default::default() };
                by_path.keep_source_mask(&tif, &[source.as_str()]);
                assert!(by_path.keep_mask_sidecar, "{driver:?}: {source} is a path source");
            }
            write(&tif, 16, 8, true);
            assert!(std::path::Path::new(&ovr).exists(), "{driver:?}: keep_mask_sidecar preserves .ovr");
            // Overwriting an existing file removes the stale .ovr: the overview is not the old one.
            write(&tif, 16, 9, false);
            assert!(!std::path::Path::new(&ovr).exists(), "{driver:?}");
            assert!(!std::path::Path::new(&msk_ovr).exists(), "{driver:?}");
            let mut r = LazyRaster::open(&tif).unwrap();
            assert_eq!(r.overviews().len(), 0, "{driver:?}");
            assert_eq!(r.read().unwrap().raster.data.to_f64_vec(), vec![9.0; 256]);
        }
    }

    /// Samples of `data_type`, `n` of them, from a deterministic sequence of `seed`.
    fn sequence(data_type: DataType, n: usize, seed: usize) -> RasterData {
        let at = |i: usize| (i * 7 + seed * 13) % 251;
        match data_type {
            DataType::U8 => RasterData::U8((0..n).map(|i| at(i) as u8).collect()),
            DataType::I16 => RasterData::I16((0..n).map(|i| at(i) as i16 * 100 - 9000).collect()),
            DataType::U16 => RasterData::U16((0..n).map(|i| at(i) as u16 * 200).collect()),
            _ => RasterData::F32((0..n).map(|i| at(i) as f32 * 0.25 - 10.0).collect()),
        }
    }

    /// Writes a tiled LZW GeoTIFF of 16-pixel tiles at `path`.
    fn write_tiled_tiff(path: &std::path::Path, (cols, rows, bands): (usize, usize, usize), data: RasterData, options: &[(&str, &str)]) {
        let cfg = crate::raster::RasterConfig { cols, rows, bands, data_type: data.data_type(), ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, data).unwrap();
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::GTiff),
            compression: Some("LZW".into()),
            tile_size: Some(16),
            creation_options: options.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            ..Default::default()
        };
        crate::write_raster_dataset(&RasterDataset::with_driver(r, RasterDriver::GTiff, false), path.to_str().unwrap(), &options).unwrap();
    }

    /// The windows of a pseudo-random sequence within an image.
    fn some_windows(width: usize, height: usize, n: usize) -> Vec<Window> {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |bound: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((state >> 33) as usize) % bound
        };
        (0..n)
            .map(|_| {
                let (x, y) = (next(width), next(height));
                Window::new(x, y, 1 + next(width - x), 1 + next(height - y))
            })
            .collect()
    }

    /// A window of `bands` read as `f64`, band after band.
    fn read_f64(r: &mut LazyRaster, w: Window, bands: &[usize], overview: Option<usize>) -> Vec<f64> {
        r.read_window(w, &WindowOptions { bands: bands.to_vec(), overview }).unwrap().raster.data.to_f64_vec()
    }

    /// A window read again finds every chunk in the cache: no chunk is decoded, and the values are
    /// the same.
    #[test]
    fn a_repeated_window_read_decodes_no_chunk() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (70, 50, 1), sequence(DataType::U16, 70 * 50, 1), &[]);
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let w = Window::new(5, 3, 50, 40);
        let first = read_f64(&mut r, w, &[1], None);
        let (hits, misses) = crate::block_cache::tests::take_lookups();
        assert_eq!((hits, misses), (0, 4 * 3), "the first read decodes the 12 tiles it covers");
        let second = read_f64(&mut r, w, &[1], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (12, 0), "the second read decodes no tile");
        assert_eq!(first, second);
        // A window over some of the same tiles and a new one decodes only the new one.
        let edge = Window::new(40, 0, 30, 10);
        read_f64(&mut r, edge, &[1], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (2, 1));
        read_f64(&mut r, edge, &[1], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (3, 0));
    }

    /// A read of a whole image's samples, all of them, leaves its chunks out of the cache, as
    /// GDAL's multi-threaded read of a whole image skips its block cache: the output holds them.
    /// A read of some samples of a pixel-interleaved image, as a window read, still fills it; a
    /// whole read of one band stored in its own plane does not; a whole read of one chunk does.
    #[test]
    fn a_whole_image_read_leaves_its_chunks_out_of_the_cache() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (70, 50, 2), sequence(DataType::U16, 2 * 70 * 50, 1), &[("INTERLEAVE", "PIXEL")]);
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let whole = Window::full(70, 50);
        let first = read_f64(&mut r, whole, &[1, 2], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 5 * 4));
        assert_eq!(read_f64(&mut r, whole, &[1, 2], None), first);
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 5 * 4), "the second whole read decodes every tile again");
        read_f64(&mut r, whole, &[2], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 5 * 4));
        read_f64(&mut r, whole, &[2], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (5 * 4, 0), "one sample of two is cached");
        // Each band in its own plane: a whole read of one keeps none either.
        let planar = dir.path().join("planar.tif");
        write_tiled_tiff(&planar, (70, 50, 2), sequence(DataType::U16, 2 * 70 * 50, 1), &[("INTERLEAVE", "BAND")]);
        let mut r = LazyRaster::open(planar.to_str().unwrap()).unwrap();
        assert_eq!(read_f64(&mut r, whole, &[2], None), first[70 * 50..]);
        read_f64(&mut r, whole, &[2], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 2 * 5 * 4));
        // An image of one tile: GDAL reads one block through its cache, and so does terrio.
        let small = dir.path().join("small.tif");
        write_tiled_tiff(&small, (16, 16, 1), sequence(DataType::U16, 16 * 16, 1), &[]);
        let mut r = LazyRaster::open(small.to_str().unwrap()).unwrap();
        read_f64(&mut r, Window::full(16, 16), &[1], None);
        read_f64(&mut r, Window::full(16, 16), &[1], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (1, 1));
        // One tile per plane, a band asked twice: still one chunk, kept.
        let planar_small = dir.path().join("planar_small.tif");
        write_tiled_tiff(&planar_small, (16, 16, 2), sequence(DataType::U16, 2 * 16 * 16, 1), &[("INTERLEAVE", "BAND")]);
        let mut r = LazyRaster::open(planar_small.to_str().unwrap()).unwrap();
        read_f64(&mut r, Window::full(16, 16), &[1, 1], None);
        read_f64(&mut r, Window::full(16, 16), &[1, 1], None);
        assert_eq!(crate::block_cache::tests::take_lookups(), (1, 1), "a one-chunk read of a band asked twice is cached");
    }

    /// A window read in `block_cache::read_once` (a strip of a streamed copy) leaves the chunks it
    /// decodes out of the cache, and still takes those the cache holds; the next read keeps them.
    #[test]
    fn a_window_read_once_leaves_its_chunks_out_of_the_cache() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (70, 50, 1), sequence(DataType::U16, 70 * 50, 1), &[]);
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let strip = Window::new(0, 0, 70, 32);
        let first = crate::block_cache::read_once(|| read_f64(&mut r, strip, &[1], None));
        assert!(!crate::block_cache::reading_once(), "the scope ends with the call");
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 5 * 2));
        assert_eq!(read_f64(&mut r, strip, &[1], None), first);
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 5 * 2), "read once: none of its tiles was kept");
        crate::block_cache::read_once(|| read_f64(&mut r, strip, &[1], None));
        assert_eq!(crate::block_cache::tests::take_lookups(), (5 * 2, 0), "the tiles the cache holds are taken");
    }

    /// `approx_min_max` returns the range stored in a PAM sidecar without decoding a chunk.
    #[test]
    fn approx_min_max_returns_the_stored_range_without_reading_pixels() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (70, 50, 1), sequence(DataType::U16, 70 * 50, 1), &[]);
        std::fs::write(
            dir.path().join("tiled.tif.aux.xml"),
            r#"<PAMDataset><PAMRasterBand band="1"><Metadata><MDI key="STATISTICS_MINIMUM">-5</MDI><MDI key="STATISTICS_MAXIMUM">42</MDI></Metadata></PAMRasterBand></PAMDataset>"#,
        )
        .unwrap();
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(r.approx_min_max(1).unwrap(), Some((-5.0, 42.0)));
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 0), "no chunk decoded for a stored range");
    }

    /// With an overview of more than 2500 pixels, `approx_min_max` reads that overview's pixels
    /// only (GDAL's `GetRasterSampleOverview(2500)`), not the full-resolution ones.
    #[test]
    fn approx_min_max_reads_only_the_sample_overview() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        let (cols, rows) = (160, 144);
        let cfg = crate::raster::RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, sequence(DataType::U8, cols * rows, 3)).unwrap();
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::GTiff),
            compression: Some("LZW".into()),
            tile_size: Some(16),
            overviews: vec![2],
            ..Default::default()
        };
        crate::write_raster_dataset(&RasterDataset::with_driver(r, RasterDriver::GTiff, false), path.to_str().unwrap(), &options).unwrap();
        let path = path.to_str().unwrap();
        let mut r = LazyRaster::open(path).unwrap();
        assert_eq!(r.overviews(), vec![(80, 72)]);
        let got = r.approx_min_max(1).unwrap();
        // The 80 x 72 overview read whole: its 5 x 5 tiles, not the 10 x 9 of full resolution.
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 25));
        let mut fresh = LazyRaster::open(path).unwrap();
        let ov = read_f64(&mut fresh, Window::full(80, 72), &[1], Some(0));
        let (lo, hi) = ov.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
        assert_eq!(got, Some((lo, hi)));
    }

    /// Without an overview, `approx_min_max` reads one block in every `nSampleRate` (GDAL's
    /// `ComputeStatistics(bApproxOK=TRUE)`), not the whole raster.
    #[test]
    fn approx_min_max_samples_blocks_when_there_is_no_overview() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        let (cols, rows) = (160, 144);
        write_tiled_tiff(&path, (cols, rows, 1), sequence(DataType::U16, cols * rows, 5), &[]);
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert!(r.overviews().is_empty());
        let got = r.approx_min_max(1).unwrap();
        // 10 x 9 blocks sampled every 9th: 10 tiles decoded of the 90.
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 10));
        // The same pixels GDAL samples: blocks 0, 9, 18, ... of the 90, read independently.
        let mut fresh = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for i in (0..90usize).step_by(9) {
            let w = Window::new((i % 10) * 16, (i / 10) * 16, 16, 16);
            for v in read_f64(&mut fresh, w, &[1], None) {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
        assert_eq!(got, Some((lo, hi)));
    }

    /// `approx_min_max` skips nodata pixels and rejects a band number out of range.
    #[test]
    fn approx_min_max_skips_nodata_and_rejects_a_bad_band() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        let (cols, rows) = (64, 8);
        let mut values = match sequence(DataType::F32, cols * rows, 7) {
            RasterData::F32(v) => v,
            _ => unreachable!(),
        };
        // Nodata everywhere except one pixel in block 2, one of the two of four blocks sampled.
        values.fill(-9999.0);
        values[32] = 12.5;
        let cfg = crate::raster::RasterConfig { cols, rows, bands: 1, data_type: DataType::F32, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, RasterData::F32(values)).unwrap();
        let mut ds = RasterDataset::with_driver(r, RasterDriver::GTiff, false);
        ds.band_nodata = vec![Some(-9999.0)];
        let options = crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), tile_size: Some(16), ..Default::default() };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(r.band_nodata(1), Some(-9999.0));
        assert!(r.approx_min_max(0).is_err());
        assert!(r.approx_min_max(2).is_err());
        assert_eq!(r.approx_min_max(1).unwrap(), Some((12.5, 12.5)));
    }

    /// A VRT's or catalog's file list names its sources, not the dataset: a source file's sidecar
    /// statistics are not this raster's, so `approx_min_max` samples the source's own pixels.
    #[test]
    fn approx_min_max_ignores_the_sidecar_of_a_sources_first_file() {
        let dir = tempfile::tempdir().unwrap();
        let tile = dir.path().join("tile.tif");
        write_tiled_tiff(&tile, (16, 16, 1), sequence(DataType::U16, 16 * 16, 1), &[]);
        std::fs::write(
            dir.path().join("tile.tif.aux.xml"),
            r#"<PAMDataset><PAMRasterBand band="1"><Metadata><MDI key="STATISTICS_MINIMUM">-5</MDI><MDI key="STATISTICS_MAXIMUM">42</MDI></Metadata></PAMRasterBand></PAMDataset>"#,
        )
        .unwrap();
        struct FirstFile(String);
        impl WindowSource for FirstFile {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn block_size(&self) -> Option<(usize, usize)> {
                Some((16, 16))
            }
            fn input_paths(&self) -> Result<Vec<String>> {
                Ok(vec![self.0.clone()])
            }
            fn read(&mut self, _level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                Ok(RasterData::U16(vec![100; window.width * window.height * bands.len()]))
            }
        }
        let cfg = crate::raster::RasterConfig { cols: 64, rows: 64, bands: 1, data_type: DataType::U16, ..Default::default() };
        let header = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U16(vec![0; 64 * 64])).unwrap(), false);
        let mut r = LazyRaster::from_source(header, Box::new(FirstFile(tile.to_str().unwrap().to_string())));
        assert_eq!(r.file_list().unwrap(), vec![tile.to_str().unwrap().to_string()]);
        assert_eq!(r.approx_min_max(1).unwrap(), Some((100.0, 100.0)), "not the source tile's stored (-5, 42)");
    }

    /// A complex raster's stored statistics describe a complex band, not one of its components:
    /// `approx_min_max` samples the component's own pixels rather than return them.
    #[test]
    fn approx_min_max_ignores_stored_statistics_of_a_complex_raster() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("complex.tif");
        let cfg = crate::raster::RasterConfig { cols: 16, rows: 16, bands: 2, data_type: DataType::I16, ..Default::default() };
        let values: Vec<i16> = (0..512).map(|i| if i < 256 { 3 } else { 9 }).collect();
        let mut ds = RasterDataset::with_driver(
            crate::raster::Raster::from_data_native(cfg, RasterData::I16(values)).unwrap(),
            RasterDriver::GTiff,
            false,
        );
        ds.complex = true;
        let options = crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
        std::fs::write(
            dir.path().join("complex.tif.aux.xml"),
            r#"<PAMDataset><PAMRasterBand band="1"><Metadata><MDI key="STATISTICS_MINIMUM">-5</MDI><MDI key="STATISTICS_MAXIMUM">42</MDI></Metadata></PAMRasterBand><PAMRasterBand band="2"><Metadata><MDI key="STATISTICS_MINIMUM">-6</MDI><MDI key="STATISTICS_MAXIMUM">43</MDI></Metadata></PAMRasterBand></PAMDataset>"#,
        )
        .unwrap();
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert!(r.is_complex());
        assert_eq!(r.approx_min_max(1).unwrap(), Some((3.0, 3.0)));
        assert_eq!(r.approx_min_max(2).unwrap(), Some((9.0, 9.0)), "not complex band 2's stored (-6, 43)");
    }

    /// A raster held in memory is one block of the whole image (unless its driver reads by
    /// scanline), so `approx_min_max` over it is exact.
    #[test]
    fn approx_min_max_of_an_in_memory_raster_is_exact() {
        let (cols, rows) = (40, 30);
        let cfg = crate::raster::RasterConfig { cols, rows, bands: 1, data_type: DataType::F32, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, sequence(DataType::F32, cols * rows, 9)).unwrap();
        let mut lazy = LazyRaster::from(RasterDataset::new(r, false));
        let all = read_f64(&mut lazy, Window::full(cols, rows), &[1], None);
        let (lo, hi) = all.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
        assert_eq!(lazy.approx_min_max(1).unwrap(), Some((lo, hi)));
    }

    /// Overview pixels are filtered with the overview level's own nodata — an external `.ovr`'s
    /// — not the full-resolution one (fixture: `tests/data/approx_min_max_external_ovr_nodata`).
    #[test]
    fn approx_min_max_filters_overview_pixels_with_the_overview_nodata() {
        let dir = tempfile::tempdir().unwrap();
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/approx_min_max_external_ovr_nodata");
        for ext in ["tif", "tif.ovr"] {
            std::fs::copy(data.with_extension(ext), dir.path().join(format!("r.{ext}"))).unwrap();
        }
        let mut r = LazyRaster::open(dir.path().join("r.tif").to_str().unwrap()).unwrap();
        assert_eq!(r.overviews(), vec![(64, 64)]);
        // The 64 x 64 overview holds 12.5, 500 and its own nodata -32768 (the base's is -9999):
        // the range covers the valid overview pixels only, as `gdalinfo -approx_stats` reports.
        assert_eq!(r.approx_min_max(1).unwrap(), Some((12.5, 500.0)));
    }

    /// A band without nodata whose dataset has a mask leaves the masked-out pixels of the sampled
    /// blocks out of its range, as GDAL's `ComputeRasterMinMax(bApproxOK=TRUE)` does through
    /// `GetMaskBand()`. Fixture `tests/data/approx_min_max_mask_blocks.tif`: 128 x 128 Float32,
    /// 16 x 16 tiles, an internal mask hiding -1000 and 1000 in block 0. Reference: GDAL 3.12.1
    /// reports (20, 80).
    #[test]
    fn approx_min_max_leaves_masked_pixels_of_sampled_blocks_out() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/approx_min_max_mask_blocks.tif");
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert!(r.has_mask());
        assert_eq!(r.band_nodata(1), None);
        assert_eq!(r.approx_min_max(1).unwrap(), Some((20.0, 80.0)));
    }

    /// A raster read into memory holds what [`crate::open_raster`] reads, and the file's mask.
    #[test]
    fn rasters_read_into_memory_keep_their_mask() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/approx_min_max_mask_blocks.tif");
        let path = path.to_str().unwrap();
        let mut lazy = LazyRaster::open(path).unwrap();
        let full = Window::full(lazy.width(), lazy.height());
        let mask = lazy.read_mask(full, None).unwrap().unwrap();
        assert!(mask.contains(&0));
        let mut whole = lazy.shared().into_memory().unwrap();
        assert!(!whole.is_lazy() && whole.has_mask());
        assert_eq!(whole.read_mask(full, None).unwrap().unwrap(), mask);
        let (read, eager) = (whole.dataset().unwrap(), crate::open_raster(path).unwrap());
        let values = |ds: &RasterDataset| ds.raster.data.to_f64_vec();
        assert_eq!((values(read), read.geo_transform()), (values(&eager), eager.geo_transform()));
        assert_eq!((&read.raster.metadata, &read.metadata_domains), (&eager.raster.metadata, &eager.metadata_domains));
        let mut opened = LazyRaster::open_whole(path).unwrap();
        assert_eq!(opened.read_mask(full, None).unwrap().unwrap(), mask);
        assert_eq!(values(opened.dataset().unwrap()), values(read));
        let crate::WholeDataset::Raster(mut either) = crate::open_whole(path).unwrap() else { panic!("a raster") };
        assert_eq!(either.read_mask(full, None).unwrap().unwrap(), mask);
        // Already in memory: kept, with its mask.
        assert_eq!(whole.into_memory().unwrap().read_mask(full, None).unwrap().unwrap(), mask);
        let window = Window::new(1, 2, 20, 10);
        let mut part = lazy.read_window_masked(window, &WindowOptions::default()).unwrap();
        assert_eq!(part.read_mask(Window::full(20, 10), None).unwrap(), lazy.read_mask(window, None).unwrap());
        assert_eq!(values(&part.read().unwrap()), values(&lazy.read_window(window, &WindowOptions::default()).unwrap()));
        assert!(!LazyRaster::from(eager).into_memory().unwrap().has_mask());

        // Named dataset and band metadata domains from a PAM sidecar survive `into_memory()` and `open_whole()`.
        let dir = tempfile::tempdir().unwrap();
        let dom_path = dir.path().join("domains.tif");
        let dom_str = dom_path.to_str().unwrap();
        std::fs::copy(path, &dom_path).unwrap();
        std::fs::write(
            format!("{dom_str}.aux.xml"),
            r#"<PAMDataset><Metadata domain="DOM"><MDI key="DK">dv</MDI></Metadata><PAMRasterBand band="1"><Metadata domain="BDOM"><MDI key="BDK">bv</MDI></Metadata></PAMRasterBand></PAMDataset>"#,
        )
        .unwrap();
        let eager_dom = crate::open_raster(dom_str).unwrap();
        assert!(eager_dom.metadata_domains.iter().any(|(b, d, _)| b.is_none() && d == "DOM"));
        assert!(eager_dom.metadata_domains.iter().any(|(b, d, _)| *b == Some(0) && d == "BDOM"));
        let mem_dom = LazyRaster::open(dom_str).unwrap().into_memory().unwrap();
        assert_eq!(mem_dom.dataset().unwrap().metadata_domains, eager_dom.metadata_domains);
        let shared_dom = LazyRaster::open(dom_str).unwrap().shared().into_memory().unwrap();
        assert_eq!(shared_dom.dataset().unwrap().metadata_domains, eager_dom.metadata_domains);
        let whole_dom = LazyRaster::open_whole(dom_str).unwrap();
        assert_eq!(whole_dom.dataset().unwrap().metadata_domains, eager_dom.metadata_domains);
    }

    /// The sample overview's pixels are filtered with that overview's own mask (GDAL's overview
    /// band `GetMaskBand()`). Fixture `tests/data/approx_min_max_mask_overview.tif`: 256 x 256
    /// Float32 of 50 with an internal 128 x 128 overview holding 30, 90 and, masked out by the
    /// overview's internal mask, -1000 and 1000. Reference: GDAL 3.12.1 reports (30, 90).
    #[test]
    fn approx_min_max_filters_overview_pixels_with_the_overview_mask() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/approx_min_max_mask_overview.tif");
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(r.overviews(), vec![(128, 128)]);
        assert_eq!(r.approx_min_max(1).unwrap(), Some((30.0, 90.0)));
    }

    #[test]
    fn window_geo_transform_offsets_origin_at_full_resolution() {
        let cfg = crate::raster::RasterConfig { cols: 8, rows: 6, bands: 1, data_type: DataType::U8, ..Default::default() };
        let mut ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![0; 48])).unwrap(), false);
        ds.set_geo_transform([100.0, 2.0, 0.5, 200.0, 0.25, -3.0]);
        let lazy = LazyRaster::from(ds);
        let gt = lazy.window_geo_transform(Window::new(3, 2, 2, 2), None).unwrap();
        assert_eq!(gt, [100.0 + 6.0 + 1.0, 2.0, 0.5, 200.0 + 0.75 - 6.0, 0.25, -3.0]);
        assert_eq!(lazy.window_geo_transform(Window::full(8, 6), None).unwrap(), lazy.level_geo_transform(None).unwrap());
    }

    /// Fixture `approx_min_max_mask_overview.tif`: 256 x 256 with one 128 x 128 overview.
    #[test]
    fn window_geo_transform_scales_with_overview() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/approx_min_max_mask_overview.tif");
        let lazy = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let lvl = lazy.level_geo_transform(Some(0)).unwrap();
        let gt = lazy.window_geo_transform(Window::new(10, 20, 4, 4), Some(0)).unwrap();
        assert_eq!(gt, [lvl[0] + 10.0 * lvl[1] + 20.0 * lvl[2], lvl[1], lvl[2], lvl[3] + 10.0 * lvl[4] + 20.0 * lvl[5], lvl[4], lvl[5]]);
        assert_eq!(lvl[1], lazy.geo_transform()[1] * 2.0);
    }

    #[test]
    fn window_geo_transform_rejects_window_outside_level() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/approx_min_max_mask_overview.tif");
        let lazy = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert!(matches!(lazy.window_geo_transform(Window::new(126, 0, 4, 4), Some(0)), Err(Error::InvalidArgument(_))));
        assert!(matches!(lazy.window_geo_transform(Window::new(0, 0, 0, 4), None), Err(Error::InvalidArgument(_))));
        assert!(matches!(lazy.window_geo_transform(Window::new(0, 0, 4, 4), Some(5)), Err(Error::InvalidArgument(_))));
        assert!(lazy.window_geo_transform(Window::new(124, 124, 4, 4), Some(0)).is_ok());
    }

    /// The `approx_min_max_mask_blocks` layout with an unmasked -5 at (1,1) and nodata -5: a
    /// Float32 band with nodata is filtered by both nodata and mask (`ComputeFloatNoDataValue`
    /// leaves GDAL no double nodata, so it reads the mask), a Float64 band by nodata only.
    /// Reference: GDAL 3.12.1 reports (20, 80) and (-1000, 1000).
    #[test]
    fn approx_min_max_masks_float32_nodata_bands_but_not_float64_ones() {
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        for (name, want) in
            [("approx_min_max_mask_nodata_f32.tif", (20.0, 80.0)), ("approx_min_max_mask_nodata_f64.tif", (-1000.0, 1000.0))]
        {
            let mut r = LazyRaster::open(data.join(name).to_str().unwrap()).unwrap();
            assert!(r.has_mask(), "{name}");
            assert_eq!(r.band_nodata(1), Some(-5.0), "{name}");
            assert_eq!(r.approx_min_max(1).unwrap(), Some(want), "{name}");
        }
    }

    /// The mask rule for nodata, unit-level: a Float32 band with nodata -inf, +inf or NaN reads the
    /// mask, one with nodata 1e39 outside the float range does not (nor 1e-9 above `f32::MAX`,
    /// while 5e-11 above it does), nor does a Float64 band with nodata. The Float32 cases are the GDAL 3.12.1 run in the third script of
    /// `tests/data/approx_min_max_mask.provenance.md` ((50, 50) when the mask is read, (50, 1000)
    /// when not); the Float64 case is the `approx_min_max_mask_nodata_f64` fixture.
    #[test]
    fn gdal_min_max_reads_the_mask_of_float32_bands_with_nodata_in_the_float_range() {
        for v in [f64::NEG_INFINITY, f64::INFINITY, f64::NAN, -5.0, f32::MAX as f64] {
            assert!(gdal_min_max_reads_mask(Some(v), DataType::F32), "{v}");
        }
        assert!(!gdal_min_max_reads_mask(Some(1e39), DataType::F32));
        // Within 1e-10 * f32::MAX of the float maximum, GDAL clamps the nodata into the range.
        let max = f32::MAX as f64;
        assert!(gdal_min_max_reads_mask(Some(max * (1.0 + 5e-11)), DataType::F32));
        assert!(gdal_min_max_reads_mask(Some(-max * (1.0 + 5e-11)), DataType::F32));
        assert!(!gdal_min_max_reads_mask(Some(max * (1.0 + 1e-9)), DataType::F32));
        assert!(gdal_min_max_reads_mask(None, DataType::F64));
        assert!(gdal_min_max_reads_mask(Some(f64::NAN), DataType::F64));
        assert!(!gdal_min_max_reads_mask(Some(-5.0), DataType::F64));
        assert!(!gdal_min_max_reads_mask(Some(0.0), DataType::U8));
    }

    /// A `.msk` sidecar masks the sampled blocks as an internal mask does (fixture
    /// `tests/data/approx_min_max_mask_sidecar.tif` + `.tif.msk`: the blocks layout with an unmasked
    /// -5 and no nodata). Reference: GDAL 3.12.1 reports (-5, 80).
    #[test]
    fn approx_min_max_leaves_pixels_masked_by_a_msk_sidecar_out() {
        let dir = tempfile::tempdir().unwrap();
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/approx_min_max_mask_sidecar");
        for ext in ["tif", "tif.msk"] {
            std::fs::copy(data.with_extension(ext), dir.path().join(format!("r.{ext}"))).unwrap();
        }
        let mut r = LazyRaster::open(dir.path().join("r.tif").to_str().unwrap()).unwrap();
        assert!(r.has_sidecar_mask());
        assert_eq!(r.approx_min_max(1).unwrap(), Some((-5.0, 80.0)));
    }

    /// An overview without a mask of its own is all valid (GDAL's overview band reports
    /// `GMF_ALL_VALID`), so the full-resolution mask is not sampled for it. Fixture
    /// `tests/data/approx_min_max_mask_ovr_unmasked.tif` + `.tif.ovr`: 256 x 256 of 50 whose
    /// masked-out 1000 corner survives in an external 128 x 128 overview built without a mask.
    /// Reference: GDAL 3.12.1 reports (50, 1000).
    #[test]
    fn approx_min_max_does_not_mask_an_overview_without_its_own_mask() {
        let dir = tempfile::tempdir().unwrap();
        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/approx_min_max_mask_ovr_unmasked");
        for ext in ["tif", "tif.ovr"] {
            std::fs::copy(data.with_extension(ext), dir.path().join(format!("r.{ext}"))).unwrap();
        }
        let mut r = LazyRaster::open(dir.path().join("r.tif").to_str().unwrap()).unwrap();
        assert!(r.has_mask());
        assert_eq!(r.overviews(), vec![(128, 128)]);
        assert_eq!(r.approx_min_max(1).unwrap(), Some((50.0, 1000.0)));
    }

    /// The sample overview is read in windows of at most 512 x 512 whose ranges are folded, not in
    /// one window of the whole overview: the result is the whole overview's range all the same.
    #[test]
    fn approx_min_max_reads_the_sample_overview_in_bounded_windows() {
        use std::sync::Mutex;
        struct Pyramid(Arc<Mutex<Vec<(usize, Window)>>>);
        impl WindowSource for Pyramid {
            fn overviews(&self) -> Vec<(usize, usize)> {
                vec![(1200, 700)]
            }
            fn block_size(&self) -> Option<(usize, usize)> {
                Some((256, 256))
            }
            fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                self.0.lock().unwrap().push((level, window));
                // Each pixel holds its overview column plus its row: 0 at the origin, 1898 at the
                // far corner.
                let v = (0..window.height).flat_map(|r| (0..window.width).map(move |c| (window.x + c + window.y + r) as u16));
                assert_eq!(bands.len(), 1);
                Ok(RasterData::U16(v.collect()))
            }
        }
        let (cols, rows) = (4800, 2800);
        let cfg = crate::raster::RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, ..Default::default() };
        let header =
            RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U16(vec![0; cols * rows])).unwrap(), false);
        let reads = Arc::new(Mutex::new(Vec::new()));
        let mut r = LazyRaster::from_source(header, Box::new(Pyramid(reads.clone())));
        assert_eq!(r.approx_min_max(1).unwrap(), Some((0.0, 1898.0)));
        let reads = reads.lock().unwrap();
        // 3 x 2 windows over the 1200 x 700 overview, none of them larger than 512 x 512.
        assert_eq!(reads.len(), 6, "{reads:?}");
        assert!(reads.iter().all(|(level, w)| *level == 1 && w.width <= 512 && w.height <= 512), "{reads:?}");
        assert_eq!(reads.iter().map(|(_, w)| w.width * w.height).sum::<usize>(), 1200 * 700);
    }

    /// Statistics stored in a GeoTIFF's `GDAL_METADATA` are taken from the open reader's tags,
    /// not by opening its path again: they are found when the path is no longer a local file (as
    /// for a remote raster), with no pixel read.
    #[test]
    fn approx_min_max_takes_in_file_statistics_from_the_open_reader() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stats.tif");
        let cfg = crate::raster::RasterConfig { cols: 32, rows: 32, bands: 1, data_type: DataType::U16, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, sequence(DataType::U16, 32 * 32, 1)).unwrap();
        let mut ds = RasterDataset::with_driver(r, RasterDriver::GTiff, false);
        ds.band_metadata = vec![crate::BandMetadata {
            items: vec![("STATISTICS_MINIMUM".into(), "-7".into()), ("STATISTICS_MAXIMUM".into(), "99".into())],
            ..Default::default()
        }];
        let options = crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), tile_size: Some(16), ..Default::default() };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(r.approx_min_max(1).unwrap(), Some((-7.0, 99.0)));
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 0), "no chunk decoded for a stored range");
    }

    /// A source without a block size is sampled in bounded tiles, not read whole: a large remote
    /// raster never comes into memory at once.
    #[test]
    fn approx_min_max_samples_a_blockless_source_in_bounded_tiles() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct NoBlock(Arc<AtomicUsize>, Arc<Mutex<usize>>);
        impl WindowSource for NoBlock {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn read(&mut self, _level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                let n = window.width * window.height * bands.len();
                self.0.fetch_add(n, Ordering::Relaxed);
                let mut widest = self.1.lock().unwrap();
                *widest = (*widest).max(n);
                Ok(RasterData::U16(vec![7; n]))
            }
        }
        let (cols, rows) = (1024, 1024);
        let cfg = crate::raster::RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, ..Default::default() };
        let header =
            RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U16(vec![0; cols * rows])).unwrap(), false);
        let read = Arc::new(AtomicUsize::new(0));
        let widest = Arc::new(Mutex::new(0usize));
        let mut r = LazyRaster::from_source(header, Box::new(NoBlock(read.clone(), widest.clone())));
        assert_eq!(r.block_size(), None);
        assert_eq!(r.approx_min_max(1).unwrap(), Some((7.0, 7.0)));
        let n = read.load(Ordering::Relaxed);
        assert!(n < cols * rows, "only sampled tiles are read: {n} of {}", cols * rows);
        assert_eq!(n, 2 * 512 * 512, "blocks 0 and 3 of the 2 x 2 tile grid");
        assert_eq!(*widest.lock().unwrap(), 512 * 512, "no window is larger than one tile");
    }

    /// With sidecar discovery disabled (`GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`), the PAM
    /// sidecar is not consulted: the range comes from the sampled pixels, as GDAL's.
    #[test]
    fn approx_min_max_skips_the_pam_sidecar_when_sidecars_are_disabled() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (70, 50, 1), sequence(DataType::U16, 70 * 50, 1), &[]);
        std::fs::write(
            dir.path().join("tiled.tif.aux.xml"),
            r#"<PAMDataset><PAMRasterBand band="1"><Metadata><MDI key="STATISTICS_MINIMUM">-5</MDI><MDI key="STATISTICS_MAXIMUM">42</MDI></Metadata></PAMRasterBand></PAMDataset>"#,
        )
        .unwrap();
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        crate::config::with_options(&[("GDAL_DISABLE_READDIR_ON_OPEN", "EMPTY_DIR")], || {
            let got = r.approx_min_max(1).unwrap();
            assert!(got != Some((-5.0, 42.0)), "the sidecar's range is not read under EMPTY_DIR: {got:?}");
            assert!(crate::block_cache::tests::take_lookups().1 > 0, "the pixels are sampled instead");
        });
        assert_eq!(r.approx_min_max(1).unwrap(), Some((-5.0, 42.0)), "without the option, the stored range is used");
    }

    /// Multi-chunk window reads reuse the worker decoders that earlier reads opened, at full
    /// resolution and on overviews, rather than open (and read the chunk tables of) one decoder
    /// per worker each time: however many reads, no more decoders are opened than there are
    /// threads. The values are those of a reader opened for each read. With a single thread there
    /// are no workers, and no decoder is opened.
    #[test]
    fn window_reads_reuse_the_worker_decoders_of_earlier_reads() {
        // Off, so that every read decodes its chunks and needs the workers.
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        let (cols, rows, bands) = (160, 144, 3);
        let cfg = crate::raster::RasterConfig { cols, rows, bands, data_type: DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, sequence(DataType::U8, cols * rows * bands, 3)).unwrap();
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::GTiff),
            compression: Some("DEFLATE".into()),
            tile_size: Some(16),
            overviews: vec![2],
            ..Default::default()
        };
        crate::write_raster_dataset(&RasterDataset::with_driver(r, RasterDriver::GTiff, false), path.to_str().unwrap(), &options).unwrap();
        let path = path.to_str().unwrap();
        // Windows of 4 x 4 to 9 x 9 tiles, full resolution and overview mixed.
        let reads: Vec<(Window, Option<usize>)> = vec![
            (Window::new(3, 5, 120, 100), None),
            (Window::new(17, 9, 64, 64), None),
            (Window::new(0, 0, 70, 66), Some(0)),
            (Window::new(40, 33, 100, 90), None),
            (Window::new(8, 4, 60, 60), Some(0)),
            (Window::new(3, 5, 120, 100), None),
        ];
        let mut reader = LazyRaster::open(path).unwrap();
        // A budget of its own: the readers of the tests running alongside close none of its decoders.
        match &mut reader.inner {
            Inner::Tiff(t) => {
                t.workers = Arc::new(crate::geotiff::DecoderPool::sharing(Box::leak(Box::new(crate::geotiff::SpareDecoders::new(1 << 20)))))
            }
            _ => panic!("a GeoTIFF reader"),
        }
        let opened = |r: &LazyRaster| match &r.inner {
            Inner::Tiff(t) => t.workers.opened.load(std::sync::atomic::Ordering::Relaxed),
            _ => panic!("a GeoTIFF reader"),
        };
        let threads = crate::par::threads();
        let first = read_f64(&mut reader, reads[0].0, &[1, 2, 3], reads[0].1);
        for _ in 0..3 {
            for (w, overview) in &reads {
                let fresh = read_f64(&mut LazyRaster::open(path).unwrap(), *w, &[3, 1], *overview);
                assert_eq!(read_f64(&mut reader, *w, &[3, 1], *overview), fresh, "{w:?} on {overview:?}");
            }
        }
        assert_eq!(read_f64(&mut reader, reads[0].0, &[1, 2, 3], reads[0].1), first);
        // A decoder is opened only when the pool has none to spare, whatever order the workers run
        // in; opening one per worker would open one per thread on every one of these 20 reads.
        let most = if threads > 1 { threads } else { 0 };
        assert!(opened(&reader) <= most, "{} decoders opened on {threads} threads", opened(&reader));
        // No lower bound with several threads: the decode workers are shared by the whole process,
        // so reads of tests running alongside can hold them all and every read here then decodes
        // alone, which opens none.
        if threads == 1 {
            assert_eq!(opened(&reader), 0, "a single thread decodes with the reader's own decoder");
        }
        match &reader.inner {
            Inner::Tiff(t) => assert!(t.workers.len() <= most),
            _ => unreachable!(),
        }
    }

    /// The open rasters keep the spare decoders of their workers within one budget. With a budget
    /// that holds no complete decoder, only the raster read last keeps its own: the others open theirs again on
    /// their next read, and read the same values. A raster that is closed gives up its share.
    #[test]
    fn open_rasters_keep_their_spare_decoders_within_one_budget() {
        // Off, so that every read decodes its chunks and needs the workers.
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (96, 96, 1), sequence(DataType::U8, 96 * 96, 5), &[]);
        let path = path.to_str().unwrap();
        // A budget of their own, apart from the rasters of the tests running alongside.
        let spares: &'static crate::geotiff::SpareDecoders = Box::leak(Box::new(crate::geotiff::SpareDecoders::new(1)));
        let mut readers: Vec<LazyRaster> = (0..3)
            .map(|_| {
                let mut r = LazyRaster::open(path).unwrap();
                match &mut r.inner {
                    Inner::Tiff(t) => t.workers = Arc::new(crate::geotiff::DecoderPool::sharing(spares)),
                    _ => panic!("a GeoTIFF reader"),
                }
                r
            })
            .collect();
        let kept = |readers: &[LazyRaster]| -> Vec<usize> {
            let of = |r: &LazyRaster| match &r.inner {
                Inner::Tiff(t) => t.workers.len(),
                _ => unreachable!(),
            };
            readers.iter().map(of).collect()
        };
        // What one spare decoder counts for: the fixed part, its 32 KiB local NearSeek read
        // buffer, and the tables of 6 x 6 tiles.
        let each = crate::geotiff::SPARE_DECODER_OVERHEAD + crate::geotiff::LOCAL_TILE_BUFFER_BYTES as u64 + 16 * 36;
        let w = Window::new(1, 2, 90, 90);
        let fresh = read_f64(&mut LazyRaster::open(path).unwrap(), w, &[1], None);
        for _ in 0..3 {
            for i in 0..readers.len() {
                assert_eq!(read_f64(&mut readers[i], w, &[1], None), fresh);
                // The decoders this read gave back closed those of the other rasters. No lower
                // bound on how many it gave back: the decode workers are shared by the whole
                // process, and a read that finds none free decodes alone.
                let kept = kept(&readers);
                assert!(kept.iter().filter(|&&n| n > 0).count() <= 1, "{kept:?} after reading raster {i}");
                assert!(kept[i] <= crate::par::threads(), "{kept:?}");
                assert_eq!(spares.bytes(), kept.iter().sum::<usize>() as u64 * each);
            }
        }
        while let Some(reader) = readers.pop() {
            drop(reader);
            assert_eq!(spares.bytes(), kept(&readers).iter().sum::<usize>() as u64 * each);
        }
        assert_eq!(spares.bytes(), 0);
    }

    /// Window reads on several threads at once share one budget of decode workers: never more
    /// worker threads at a time than [`crate::geotiff::decode_worker_limit`] (the cores, or the
    /// thread count when higher), however many reads start them, with the values of a read alone.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn concurrent_window_reads_share_the_decode_workers() {
        // Off, so that every read decodes its chunks and needs the workers.
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        let (cols, rows, bands) = (480, 480, 3);
        let cfg = crate::raster::RasterConfig { cols, rows, bands, data_type: DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, sequence(DataType::U8, cols * rows * bands, 3)).unwrap();
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::GTiff),
            compression: Some("DEFLATE".into()),
            tile_size: Some(16),
            ..Default::default()
        };
        crate::write_raster_dataset(&RasterDataset::with_driver(r, RasterDriver::GTiff, false), path.to_str().unwrap(), &options).unwrap();
        let path = path.to_str().unwrap();
        // 30 x 30 tiles: enough that every read keeps its workers busy at once
        let w = Window::new(3, 5, 470, 460);
        let alone = read_f64(&mut LazyRaster::open(path).unwrap(), w, &[1, 2, 3], None);
        crate::geotiff::PEAK_WORKERS.store(0, std::sync::atomic::Ordering::Relaxed);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let mut r = LazyRaster::open(path).unwrap();
                    for _ in 0..5 {
                        assert_eq!(read_f64(&mut r, w, &[1, 2, 3], None), alone);
                    }
                });
            }
        });
        let peak = crate::geotiff::PEAK_WORKERS.load(std::sync::atomic::Ordering::Relaxed);
        let limit = crate::geotiff::decode_worker_limit(crate::par::threads());
        assert!(peak <= limit, "{peak} decode workers at once, over the {limit} allowed");
    }

    /// A remote file read through a `SparseFile` (terrio-js's `openUrl`) decodes its tiles on the
    /// workers, as a local file does, and reads the same values. With the TIFF's header dropped
    /// from the sparse cache after a read, the next read still returns the same values.
    #[test]
    fn sparse_window_reads_decode_on_the_workers() {
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (160, 144, 3), sequence(DataType::U8, 160 * 144 * 3, 5), &[]);
        let bytes = std::fs::read(&path).unwrap();
        // Keep header and window data in different blocks so prefetch cannot restore
        // the header incidentally after trimming.
        let file = crate::sparse::SparseFile::with_block_size(bytes.len() as u64, 256);
        let header_fetches = std::cell::Cell::new(0usize);
        let fetch = |o: u64, n: u64| -> std::io::Result<Vec<u8>> {
            if o == 0 {
                header_fetches.set(header_fetches.get() + 1);
            }
            Ok(bytes[o as usize..(o + n) as usize].to_vec())
        };
        let open = || crate::sparse::read_with(&file, 32, fetch, || Ok(LazyRaster::from_sparse(file.clone())?.unwrap())).unwrap();
        let w = Window::new(20, 20, 120, 100);
        let want = read_f64(&mut LazyRaster::open(path.to_str().unwrap()).unwrap(), w, &[1, 2, 3], None);
        let opts = WindowOptions { bands: vec![1, 2, 3], overview: None };
        let read = |r: &mut LazyRaster| {
            crate::sparse::read_with(&file, 32, fetch, || Ok(r.read_window(w, &opts)?.raster.data.to_f64_vec())).unwrap()
        };
        let opened = |r: &LazyRaster| match &r.inner {
            Inner::Tiff(t) => t.workers.opened.load(std::sync::atomic::Ordering::Relaxed),
            _ => panic!("a GeoTIFF reader"),
        };
        // Tests running alongside may hold the process's decode workers: a read then decodes on
        // its own thread. Fresh readers until one gets workers (20 at most).
        let mut r = open();
        assert_eq!(read(&mut r), want);
        for _ in 0..20 {
            if crate::par::threads() < 2 || opened(&r) >= 1 {
                break;
            }
            r = open();
            assert_eq!(read(&mut r), want);
        }
        if crate::par::threads() > 1 {
            assert!(opened(&r) >= 1, "no read opened decoders for its workers over the sparse file");
        }
        // Force the next read to reopen workers rather than reuse cached decoders.
        static SPARES: crate::geotiff::SpareDecoders = crate::geotiff::SpareDecoders::new(0);
        if let Inner::Tiff(t) = &mut r.inner {
            t.workers = Arc::new(crate::geotiff::DecoderPool::sharing(&SPARES));
        }
        file.trim(0);
        let before = header_fetches.get();
        assert!(before > 0, "the opening read must fetch the TIFF header");
        assert_eq!(read(&mut r), want);
        assert_eq!(header_fetches.get(), before, "worker reopening must not refetch the trimmed header");
    }

    /// A GeoTIFF read over HTTP decodes its tiles on the workers, as a local file does, reading the
    /// same values: the workers' decoders read the blocks the window's prefetch fetched, and send
    /// no request of their own.
    #[cfg(remote)]
    #[test]
    fn http_window_reads_decode_on_the_workers() {
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (160, 144, 3), sequence(DataType::U8, 160 * 144 * 3, 5), &[]);
        let (url, seen) = crate::http::test_server(std::fs::read(&path).unwrap());
        let w = Window::new(20, 20, 120, 100);
        let want = read_f64(&mut LazyRaster::open(path.to_str().unwrap()).unwrap(), w, &[1, 2, 3], None);
        let opened = |r: &LazyRaster| match &r.inner {
            Inner::Tiff(t) => t.workers.opened.load(std::sync::atomic::Ordering::Relaxed),
            _ => panic!("a GeoTIFF reader"),
        };
        // Tests running alongside may hold the process's decode workers: a read then decodes on
        // its own thread. Fresh readers (of a file new to the process-wide cache) until one gets
        // workers, for up to 10 s.
        let mut workers = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        for i in 0.. {
            let mut r = LazyRaster::open(&format!("{url}/tiled.tif?reader={i}")).unwrap();
            let before = seen.lock().unwrap().len();
            assert_eq!(read_f64(&mut r, w, &[1, 2, 3], None), want);
            let requests = seen.lock().unwrap().len() - before;
            assert_eq!(requests, 1, "the window's tiles are fetched by its prefetch alone");
            workers = opened(&r);
            if crate::par::threads() < 2 || workers >= 1 || std::time::Instant::now() > deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if crate::par::threads() > 1 {
            assert!(workers >= 1, "no read opened decoders for its workers over HTTP");
        }
    }

    /// A read over HTTP of more tiles than the reader's block cache holds, under options set for
    /// the reading thread only: its prefetch's batches are fetched as its reads reach them, each
    /// byte once (no block is evicted before it is read), and the values are the file's.
    #[cfg(remote)]
    #[test]
    fn http_reads_larger_than_the_block_cache_fetch_each_byte_once() {
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        let (cols, rows) = (320, 288);
        write_tiled_tiff(&path, (cols, rows, 3), sequence(DataType::U8, cols * rows * 3, 9), &[]);
        let bytes = std::fs::read(&path).unwrap();
        let (url, seen) = crate::http::test_server(bytes.clone());
        let w = Window::full(cols, rows);
        let want = read_f64(&mut LazyRaster::open(path.to_str().unwrap()).unwrap(), w, &[1, 2, 3], None);
        // Blocks of 1 KiB, 16 of them cached: the tiles take several batches.
        let options = [("TERRIO_HTTP_BLOCK_SIZE", "1024"), ("TERRIO_HTTP_CACHE_SIZE", "16384")];
        assert!(bytes.len() > 4 * 16384, "the file must span several batches");
        let got = crate::config::with_options(&options, || {
            let mut r = LazyRaster::open(&format!("{url}/tiled.tif?over-cache")).unwrap();
            read_f64(&mut r, w, &[1, 2, 3], None)
        });
        assert_eq!(got, want);
        // Each read's requests apart: a block fetched again at any point of a read is caught.
        let first = seen.lock().unwrap().len();
        // A window within the cache, of a file new to the process-wide cache, decoded by workers.
        let small = Window::new(150, 40, 40, 30);
        let got = crate::config::with_options(&options, || {
            let mut r = LazyRaster::open(&format!("{url}/tiled.tif?within-cache")).unwrap();
            read_f64(&mut r, small, &[1, 2, 3], None)
        });
        assert_eq!(got, read_f64(&mut LazyRaster::open(path.to_str().unwrap()).unwrap(), small, &[1, 2, 3], None));
        let seen = seen.lock().unwrap();
        for part in [&seen[..first], &seen[first..]] {
            let mut ranges: Vec<(usize, usize)> = part
                .iter()
                .map(|r| {
                    let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    (a.parse().unwrap(), b.parse().unwrap())
                })
                .collect();
            ranges.sort_unstable();
            assert!(ranges.windows(2).all(|p| p[0].1 < p[1].0), "a byte was fetched twice: {ranges:?}");
        }
    }

    /// `place` matches a pixel-by-pixel copy of each sample of pixel-interleaved chunks, over:
    /// samples sent to any bands, chunks cropped by the window on every side, a chunk not reaching
    /// the window, and a truncated chunk, whose missing samples leave the output as it was.
    #[test]
    fn interleaved_chunks_are_placed_sample_by_sample() {
        fn by_pixel(out: &mut [u16], vals: &[u16], g: &ChunkGeom, w: Window, map: &[(usize, usize)]) {
            let stride = vals.len() / (g.dh * g.spp);
            for row in g.y0.max(w.y)..(g.y0 + g.dh).min(w.y + w.height) {
                for col in g.x0.max(w.x)..(g.x0 + g.dw).min(w.x + w.width) {
                    let src = ((row - g.y0) * stride + col - g.x0) * g.spp;
                    for &(sample, band) in map {
                        if let Some(v) = vals.get(src + sample) {
                            out[band * w.width * w.height + (row - w.y) * w.width + col - w.x] = *v;
                        }
                    }
                }
            }
        }
        let (dw, dh) = (16, 12);
        let maps: [&[(usize, usize)]; 3] = [&[(0, 0), (1, 1)], &[(1, 0), (0, 1)], &[(1, 1)]];
        let windows = [Window::new(0, 0, 16, 12), Window::new(5, 3, 20, 20), Window::new(10, 7, 4, 3), Window::new(18, 0, 4, 4)];
        // Pixels of 2 to 4 samples (copied as arrays) and of 5 (sample by sample).
        for spp in 2..=5 {
            let full: Vec<u16> = (0..(dw * dh * spp) as u16).collect();
            let all: Vec<(usize, usize)> = (0..spp).map(|s| (s, s % 3)).collect();
            let g = ChunkGeom { x0: 2, y0: 1, dw, dh, spp };
            for vals in [&full[..], &full[..full.len() - 50], &full[..full.len() - 1]] {
                for map in maps.iter().copied().chain([&all[..]]) {
                    for w in windows {
                        let mut want = vec![u16::MAX; w.width * w.height * 3];
                        let mut got = want.clone();
                        by_pixel(&mut want, vals, &g, w, map);
                        place(&mut got, vals, &g, w, map);
                        assert_eq!(got, want, "{w:?} {map:?} {} samples of {spp}", vals.len());
                    }
                }
            }
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn check_interleaved_cpu_budget(cap: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        crate::set_max_threads(cap).unwrap();
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("interleaved.tif");
        let (cols, rows, bands) = (160, 160, 12);
        let data = sequence(DataType::U16, cols * rows * bands, 3);
        write_tiled_tiff(&path, (cols, rows, bands), data.clone(), &[("INTERLEAVE", "PIXEL")]);
        let check = || {
            let mut reader = LazyRaster::open(path.to_str().unwrap()).unwrap();
            let got = reader.read_window(Window::full(cols, rows), &Default::default()).unwrap();
            assert_eq!(got.raster.data.to_f64_vec(), data.to_f64_vec());
        };
        assert_eq!(copy_groups(bands, 100), if cap >= 16 { 3 } else { 1 });
        crate::geotiff::PEAK_CPU_WORKERS.store(0, Relaxed);
        check();
        let peak = crate::geotiff::PEAK_CPU_WORKERS.load(Relaxed);
        assert!(peak < cap);
        if cap > 1 {
            assert!(peak > 0, "the read must exercise CPU workers");
        }
        assert_eq!(crate::geotiff::LIVE_CPU_WORKERS.load(Relaxed), 0);
        crate::geotiff::PEAK_CPU_WORKERS.store(0, Relaxed);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..3 {
                        check();
                    }
                });
            }
        });
        assert!(crate::geotiff::PEAK_CPU_WORKERS.load(Relaxed) < cap);
        assert_eq!(crate::geotiff::LIVE_CPU_WORKERS.load(Relaxed), 0);
        #[cfg(target_os = "linux")]
        assert_eq!(
            crate::par::in_child(15, || {
                assert_eq!(crate::geotiff::decode_workers_free(), cap - 1);
                check();
                assert_eq!(crate::geotiff::decode_workers_free(), cap - 1);
                true
            }),
            Some(0)
        );
        true
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn one_cpu_interleaved_reads_include_copy_workers() {
        crate::par::alone(60, || check_interleaved_cpu_budget(1));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn two_cpu_interleaved_reads_include_copy_workers() {
        crate::par::alone(60, || check_interleaved_cpu_budget(2));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn sixteen_cpu_interleaved_reads_include_copy_workers() {
        crate::par::alone(60, || check_interleaved_cpu_budget(16));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn scoped_thread_limit_bounds_interleaved_copy_and_overviews() {
        crate::par::alone(60, || {
            use std::sync::atomic::Ordering::Relaxed;
            let _serial = crate::block_cache::tests::cache_test_guard(0);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scoped_interleaved.tif");
            let (cols, rows, bands) = (160, 160, 12);
            let data = sequence(DataType::U16, cols * rows * bands, 3);
            write_tiled_tiff(&path, (cols, rows, bands), data.clone(), &[("INTERLEAVE", "PIXEL")]);

            for cap in [1usize, 2] {
                crate::geotiff::PEAK_CPU_WORKERS.store(0, Relaxed);
                crate::with_thread_limit(cap, || {
                    let mut reader = LazyRaster::open(path.to_str().unwrap()).unwrap();
                    let got = reader.read_window(Window::full(cols, rows), &Default::default()).unwrap();
                    assert_eq!(got.raster.data.to_f64_vec(), data.to_f64_vec());
                });
                assert!(crate::geotiff::PEAK_CPU_WORKERS.load(Relaxed) < cap);
                assert_eq!(crate::geotiff::LIVE_CPU_WORKERS.load(Relaxed), 0);
            }

            // Overview building under a scoped limit matches unconstrained overviews exactly.
            let base = dir.path().join("ovr_base.tif");
            let scoped = dir.path().join("ovr_scoped.tif");
            let src_data = sequence(DataType::U16, 128 * 128, 11);
            write_tiled_tiff(&base, (128, 128, 1), src_data.clone(), &[]);
            write_tiled_tiff(&scoped, (128, 128, 1), src_data, &[]);
            let opts = crate::ops::overview::OverviewOptions {
                levels: vec![2, 4],
                resampling: crate::ops::Resampling::Average,
                ..Default::default()
            };
            crate::ops::overview::add_overviews(base.to_str().unwrap(), &opts).unwrap();
            crate::with_thread_limit(2, || crate::ops::overview::add_overviews(scoped.to_str().unwrap(), &opts)).unwrap();
            let mut r_base = LazyRaster::open(base.to_str().unwrap()).unwrap();
            let mut r_scoped = LazyRaster::open(scoped.to_str().unwrap()).unwrap();
            assert_eq!(r_base.overviews(), r_scoped.overviews());
            for ovr in 0..r_base.overviews().len() {
                let (ow, oh) = r_base.overviews()[ovr];
                let wo = WindowOptions { bands: vec![1], overview: Some(ovr) };
                let a = r_base.read_window(Window::full(ow, oh), &wo).unwrap();
                let b = r_scoped.read_window(Window::full(ow, oh), &wo).unwrap();
                assert_eq!(a.raster.data.to_f64_vec(), b.raster.data.to_f64_vec());
            }
            true
        });
    }

    /// [`LazyRaster::read_window_with_threads`] on a real DEM (`usgs_dem.tif` of
    /// `scripts/fetch_test_data.sh`, a 3612 x 3612 Float32 COG with LZW and the floating-point
    /// predictor, in `TERRIO_TEST_DATA`; skipped without it): the whole raster and a window across
    /// tiles equal [`LazyRaster::read_window`]'s for any budget, decoded by fewer workers than it.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn reads_with_threads_of_a_real_dem_match_unbounded_reads() {
        let Some(path) = std::env::var_os("TERRIO_TEST_DATA").map(|d| std::path::PathBuf::from(d).join("usgs_dem.tif")) else { return };
        if !path.exists() {
            return;
        }
        crate::par::alone(300, || {
            use std::sync::atomic::Ordering::Relaxed;
            let mut reader = LazyRaster::open(path.to_str().unwrap()).unwrap();
            let options = WindowOptions::default();
            let windows = [Window::full(reader.width(), reader.height()), Window::new(700, 900, 1500, 1100)];
            for window in windows {
                let expected = reader.read_window(window, &options).unwrap();
                for cap in [1usize, 2, 8] {
                    crate::geotiff::PEAK_CPU_WORKERS.store(0, Relaxed);
                    let got = reader.read_window_with_threads(window, &options, cap).unwrap();
                    assert!(crate::geotiff::PEAK_CPU_WORKERS.load(Relaxed) < cap, "max_threads {cap}");
                    let (RasterData::F32(got_values), RasterData::F32(expected_values)) = (&got.raster.data, &expected.raster.data) else {
                        panic!("Float32 samples")
                    };
                    assert!(
                        got_values.iter().zip(expected_values).all(|(a, b)| a.to_bits() == b.to_bits()),
                        "max_threads {cap}, {window:?}"
                    );
                    assert_eq!(got.geo_transform(), expected.geo_transform());
                }
            }
            true
        });
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn reads_with_threads_bound_workers_and_match_unbounded_reads() {
        crate::par::alone(60, || {
            use std::sync::atomic::Ordering::Relaxed;
            let _serial = crate::block_cache::tests::cache_test_guard(0);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("with_threads.tif");
            let (cols, rows, bands) = (160, 160, 3);
            let data = sequence(DataType::U16, cols * rows * bands, 5);
            write_tiled_tiff(&path, (cols, rows, bands), data.clone(), &[("INTERLEAVE", "PIXEL")]);
            let mut reader = LazyRaster::open(path.to_str().unwrap()).unwrap();
            let full = Window::full(cols, rows);
            let options = WindowOptions::default();
            assert!(matches!(reader.read_window_with_threads(full, &options, 0), Err(Error::InvalidArgument(_))));
            assert!(matches!(reader.read_geotiff_samples_with_threads(full, &options, 0), Err(Error::InvalidArgument(_))));

            let window = Window::new(10, 20, 130, 90);
            let banded = WindowOptions { bands: vec![3, 1], overview: None };
            let expected = reader.read_window(window, &banded).unwrap();
            for cap in [1usize, 2, 4] {
                crate::geotiff::PEAK_CPU_WORKERS.store(0, Relaxed);
                let got = reader.read_window_with_threads(full, &options, cap).unwrap();
                assert_eq!(got.raster.data.to_f64_vec(), data.to_f64_vec());
                assert!(crate::geotiff::PEAK_CPU_WORKERS.load(Relaxed) < cap, "max_threads {cap}");
                let got = reader.read_window_with_threads(window, &banded, cap).unwrap();
                assert_eq!(got.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
                assert_eq!(got.geo_transform(), expected.geo_transform());
                let samples = reader.read_geotiff_samples_with_threads(window, &banded, cap).unwrap();
                assert_eq!(samples.to_f64_vec(), expected.raster.data.to_f64_vec());
                assert_eq!(crate::geotiff::LIVE_CPU_WORKERS.load(Relaxed), 0);
            }
            // The cap ends with the call.
            assert_eq!(crate::par::scoped_thread_limit(), None);
            true
        });
    }

    #[cfg(all(feature = "jxl", not(target_family = "wasm")))]
    fn check_pool_codec_budget(cap: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        crate::set_max_threads(cap).unwrap();
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows, bands) = (160, 160, 3);
        let data = sequence(DataType::U8, cols * rows * bands, 7);
        let config = crate::raster::RasterConfig { cols, rows, bands, data_type: DataType::U8, ..Default::default() };
        let ds =
            RasterDataset::with_driver(crate::raster::Raster::from_data_native(config, data.clone()).unwrap(), RasterDriver::GTiff, false);
        let path = dir.path().join("JXL.tif");
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::GTiff),
            compression: Some("JXL".into()),
            tile_size: Some(16),
            creation_options: vec![("INTERLEAVE".into(), "PIXEL".into())],
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
        let expected = crate::open_raster(path.to_str().unwrap()).unwrap().raster.data.to_f64_vec();
        assert_eq!(expected, data.to_f64_vec());
        crate::geotiff::PEAK_CPU_WORKERS.store(0, Relaxed);
        let mut reader = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let actual = reader.read_window(Window::full(cols, rows), &Default::default()).unwrap();
        assert_eq!(actual.raster.data.to_f64_vec(), expected);
        assert_eq!(crate::geotiff::PEAK_CPU_WORKERS.load(Relaxed), 0, "JPEG XL, a pool codec, has no scoped decoders or copiers");
        true
    }

    /// A thread limit of `cap` decodes JPEG tiles on workers beside the caller, as
    /// `RAYON_NUM_THREADS=cap` does, and not on the calling thread alone, and the decode workers
    /// and the band copy threads together stay within it. (A JPEG tile of a TIFF is decoded by
    /// terrio's own decoder, which runs on whichever thread decodes the chunk and never enters the
    /// pool: only `jpeg::decode_file`, which TIFF chunks do not use, falls back to
    /// `jpeg-decoder`.)
    #[cfg(not(target_family = "wasm"))]
    fn check_jpeg_budget(cap: usize, copy_groups_expected: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        crate::set_max_threads(cap).unwrap();
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows, bands) = (160, 160, 3);
        let data = sequence(DataType::U8, cols * rows * bands, 7);
        let config = crate::raster::RasterConfig { cols, rows, bands, data_type: DataType::U8, ..Default::default() };
        let ds = RasterDataset::with_driver(crate::raster::Raster::from_data_native(config, data).unwrap(), RasterDriver::GTiff, false);
        let path = dir.path().join("jpeg.tif");
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::GTiff),
            compression: Some("JPEG".into()),
            tile_size: Some(16),
            creation_options: vec![("INTERLEAVE".into(), "PIXEL".into())],
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
        let path = path.to_str().unwrap();
        // With 100 tiles of 3 bands, a limit of 16 or more also copies the bands on threads of their own.
        assert_eq!(copy_groups(bands, 100), copy_groups_expected);
        let read = || LazyRaster::open(path).unwrap().read_window(Window::full(cols, rows), &Default::default()).unwrap();
        let serial = crate::with_thread_limit(1, read).raster.data.to_f64_vec();
        // The workers reserved depend on the copy threads, so the count is bounded, not exact: at
        // least one decoder runs, and all the threads fit in the limit.
        for whole in [false, true] {
            crate::geotiff::PEAK_WORKERS.store(0, Relaxed);
            crate::geotiff::PEAK_CPU_WORKERS.store(0, Relaxed);
            let got = if whole { crate::open_raster(path).unwrap() } else { read() };
            assert_eq!(got.raster.data.to_f64_vec(), serial);
            let (decoders, cpu) = (crate::geotiff::PEAK_WORKERS.load(Relaxed), crate::geotiff::PEAK_CPU_WORKERS.load(Relaxed));
            assert!((1..cap).contains(&decoders), "whole {whole}: {decoders} decode workers under a limit of {cap}");
            assert!(cpu < cap, "whole {whole}: {cpu} decode and copy workers under a limit of {cap}");
            if copy_groups_expected > 1 && !whole {
                assert!(cpu > decoders, "the read ran no band copy threads: {cpu} CPU workers, {decoders} decoders");
            }
            assert_eq!(crate::geotiff::LIVE_WORKERS.load(Relaxed), 0);
            assert_eq!(crate::geotiff::LIVE_CPU_WORKERS.load(Relaxed), 0);
        }
        true
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn strip_rows_read_leaves_max_threads_configurable() {
        crate::par::alone(30, || {
            let mut buf = std::io::Cursor::new(Vec::new());
            {
                let mut enc = tiff::encoder::TiffEncoder::new(&mut buf).unwrap();
                let mut img = enc.new_image::<tiff::encoder::colortype::Gray8>(1, 4096).unwrap();
                img.rows_per_strip(2048).unwrap();
                let data: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
                img.write_data(&data).unwrap();
            }
            let mut reader =
                LazyRaster::from_tiff_bytes_with_limits(buf.into_inner(), TiffReadLimits { chunk_bytes: 1024 }).unwrap().unwrap();
            let win = reader.read_window(Window::new(0, 2047, 1, 2), &Default::default()).unwrap();
            assert_eq!(win.raster.data.to_f64_vec(), vec![(2047 % 251) as f64, (2048 % 251) as f64]);
            crate::set_max_threads(2).unwrap();
            crate::max_threads() == Some(2)
        });
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_thread_limit_decodes_jpeg_tiles_in_parallel() {
        crate::par::alone(60, || check_jpeg_budget(4, 1));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_thread_limit_bounds_jpeg_decoders_and_band_copiers_together() {
        crate::par::alone(60, || check_jpeg_budget(16, 3));
    }

    #[cfg(all(feature = "jxl", not(target_family = "wasm")))]
    #[test]
    fn one_cpu_pool_codecs_do_not_overlap_scoped_workers() {
        crate::par::alone(60, || check_pool_codec_budget(1));
    }

    #[cfg(all(feature = "jxl", not(target_family = "wasm")))]
    #[test]
    fn two_cpu_pool_codecs_do_not_overlap_scoped_workers() {
        crate::par::alone(60, || check_pool_codec_budget(2));
    }

    #[cfg(all(feature = "jxl", not(target_family = "wasm")))]
    #[test]
    fn sixteen_cpu_pool_codecs_do_not_overlap_scoped_workers() {
        crate::par::alone(60, || check_pool_codec_budget(16));
    }

    #[cfg(all(unix, not(target_family = "wasm")))]
    #[test]
    fn grouped_copy_falls_back_before_starting_workers_during_a_fork() {
        crate::par::alone(30, || {
            crate::set_max_threads(16).unwrap();
            let _fork = crate::par::ForkInProgress::begin();
            let map = vec![(0, 0), (1, 1)];
            let targets = std::collections::HashMap::from([(0, vec![(0, 0, &map)])]);
            let mut out = [0u8; 2];
            let mut decode = |_: &mut PlaceChunk| -> Result<()> { panic!("fallback must not decode") };
            !place_in_groups(&mut out, 2, &map, &targets, Window::full(1, 1), 2, None, &mut decode).unwrap()
        });
    }

    #[cfg(all(unix, not(target_family = "wasm")))]
    #[test]
    fn capped_copy_falls_back_during_a_fork_with_the_pool_waiting_on_the_reader() {
        crate::par::alone(60, || {
            crate::set_max_threads(16).unwrap();
            let map = vec![(0, 0), (1, 1)];
            let targets = std::collections::HashMap::from([(0, vec![(0, 0, &map)])]);
            let lock = std::sync::Mutex::new(());
            let held = lock.lock().unwrap();
            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| crate::par::map_range(64, |_| drop(lock.lock())));
                std::thread::sleep(std::time::Duration::from_millis(200));
                let fork = crate::par::ForkInProgress::begin();
                let mut out = [0u8; 2];
                let mut decode = |_: &mut PlaceChunk| -> Result<()> { panic!("pending fork must fall back") };
                let fallback = place_in_groups(&mut out, 2, &map, &targets, Window::full(1, 1), 2, None, &mut decode);
                drop(fork);
                let mut decode = |place: &mut PlaceChunk| place((0, DecodingResult::U8(vec![3, 7]), (1, 1)));
                let placed = place_in_groups(&mut out, 2, &map, &targets, Window::full(1, 1), 2, None, &mut decode);
                drop(held);
                waiting.join().unwrap();
                !fallback.unwrap() && placed.unwrap() && out == [3, 7]
            })
        });
    }

    /// Pixel-interleaved chunks copied in groups of bands, each on a thread, fill the window as one
    /// thread copying them does: any bands, reordered or repeated, cropped windows, a chunk left
    /// out (sparse) and a truncated one, half floats; and the chunks are kept in the cache.
    #[test]
    fn bands_copied_in_groups_equal_those_copied_by_one_thread() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (width, height, cw, ch) = (40, 30, 16, 16);
        // Chunk 1 is truncated, chunk 4 left out.
        let chunk = |idx: u32, spp: usize| -> Vec<u16> {
            let n = if idx == 1 { cw * ch * spp - 7 } else { cw * ch * spp };
            (0..n).map(|i| (idx as usize * 7919 + i * 13) as u16).collect()
        };
        let windows = [Window::full(width, height), Window::new(5, 3, 30, 20), Window::new(17, 16, 9, 9)];
        for spp in [5, 12] {
            let maps: [Vec<(usize, usize)>; 3] =
                [(0..spp).map(|s| (s, s)).collect(), vec![(4, 0), (0, 1), (2, 2), (2, 3), (1, 4)], vec![(3, 0), (spp - 1, 1)]];
            for map in &maps {
                let bands = map.len();
                for w in windows {
                    let mut targets: std::collections::HashMap<u32, Vec<ChunkTarget>> = std::collections::HashMap::new();
                    let mut chunks = Vec::new();
                    for ty in w.y / ch..=(w.y + w.height - 1) / ch {
                        for tx in w.x / cw..=(w.x + w.width - 1) / cw {
                            let idx = (ty * width.div_ceil(cw) + tx) as u32;
                            if idx != 4 {
                                targets.entry(idx).or_default().push((tx * cw, ty * ch, map));
                                chunks.push((idx, (cw.min(width - tx * cw), ch.min(height - ty * ch))));
                            }
                        }
                    }
                    let n = bands * w.width * w.height;
                    let mut want = RasterData::U16(vec![u16::MAX; n]);
                    for &(idx, dims) in &chunks {
                        place_decoded(&mut want, &DecodingResult::U16(chunk(idx, spp)), dims, &targets[&idx], w, spp).unwrap();
                    }
                    let RasterData::U16(want) = want else { unreachable!() };
                    for groups in [2, 3, bands] {
                        let handle = crate::block_cache::new_handle();
                        let mut decode = |place: &mut PlaceChunk| {
                            chunks.iter().try_for_each(|&(idx, dims)| place((idx, DecodingResult::U16(chunk(idx, spp)), dims)))
                        };
                        let mut got = vec![u16::MAX; n];
                        assert!(place_in_groups(&mut got, groups, map, &targets, w, spp, Some((handle, 0)), &mut decode).unwrap());
                        assert_eq!(got, want, "{w:?} {map:?} {groups} groups of {spp} samples");
                        assert!(chunks.iter().all(|&(idx, _)| crate::block_cache::get(handle, 0, idx).is_some()));
                    }
                }
            }
        }
        // Half floats, as `f32`.
        let w = Window::new(5, 3, 30, 20);
        let map: Vec<(usize, usize)> = (0..5).map(|s| (s, 4 - s)).collect();
        let halves =
            |idx: u32| -> Vec<half::f16> { (0..cw * ch * 5).map(|i| half::f16::from_f32((idx as usize * 31 + i) as f32 * 0.25)).collect() };
        let targets: std::collections::HashMap<u32, Vec<ChunkTarget>> =
            (0..6).map(|i| (i, vec![((i as usize % 3) * cw, (i as usize / 3) * ch, &map)])).collect();
        let dims = |i: u32| (cw.min(width - (i as usize % 3) * cw), ch.min(height - (i as usize / 3) * ch));
        let mut want = RasterData::F32(vec![-1.0; 5 * w.width * w.height]);
        for i in 0..6 {
            place_decoded(&mut want, &DecodingResult::F16(halves(i)), dims(i), &targets[&i], w, 5).unwrap();
        }
        let mut got = vec![-1.0f32; 5 * w.width * w.height];
        let mut decode = |place: &mut PlaceChunk| (0..6).try_for_each(|i| place((i, DecodingResult::F16(halves(i)), dims(i))));
        assert!(place_in_groups(&mut got, 2, &map, &targets, w, 5, None, &mut decode).unwrap());
        let RasterData::F32(want) = want else { unreachable!() };
        assert_eq!(got, want);
    }

    /// Chunks copied in stripes of rows, each on a thread, fill the window as one thread copying
    /// them does: one band, or planes of bands (reordered or repeated), strips and tiles, cropped
    /// windows whose first rows start inside a row of chunks, a chunk left out (sparse) and one
    /// truncated, in any order; and the chunks are kept in the cache.
    #[test]
    fn chunks_copied_in_stripes_equal_those_copied_by_one_thread() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (width, height) = (40, 30);
        let chunk = |idx: u32, n: usize| -> Vec<u16> {
            let n = if idx == 1 { n - 7 } else { n };
            (0..n).map(|i| (idx as usize * 7919 + i * 13) as u16).collect()
        };
        let windows = [Window::full(width, height), Window::new(5, 3, 30, 20), Window::new(17, 16, 9, 9), Window::new(0, 29, 40, 1)];
        // (chunk width, chunk rows, planes of bands read, as (plane, output band) pairs)
        let layouts: [(usize, usize, &[usize]); 4] = [(16, 16, &[0]), (40, 4, &[0]), (16, 16, &[0, 1, 1]), (40, 7, &[1, 0])];
        for (cw, ch, planes) in layouts {
            let maps: Vec<Vec<(usize, usize)>> = (0..planes.len()).map(|k| vec![(0, k)]).collect();
            let (across, down) = (width.div_ceil(cw), height.div_ceil(ch));
            for w in windows {
                let mut targets: std::collections::HashMap<u32, Vec<ChunkTarget>> = std::collections::HashMap::new();
                let mut chunks = Vec::new();
                for (k, &plane) in planes.iter().enumerate() {
                    for ty in w.y / ch..=(w.y + w.height - 1) / ch {
                        for tx in w.x / cw..=(w.x + w.width - 1) / cw {
                            let idx = (plane * across * down + ty * across + tx) as u32;
                            // Chunk 4 is left out; a chunk asked twice is decoded once.
                            if idx != 4 {
                                targets.entry(idx).or_default().push((tx * cw, ty * ch, &maps[k]));
                                let dims = (cw.min(width - tx * cw), ch.min(height - ty * ch));
                                if !chunks.iter().any(|c: &(u32, (usize, usize))| c.0 == idx) {
                                    chunks.push((idx, dims));
                                }
                            }
                        }
                    }
                }
                let n = planes.len() * w.width * w.height;
                let mut want = RasterData::U16(vec![u16::MAX; n]);
                for &(idx, dims) in &chunks {
                    place_decoded(&mut want, &DecodingResult::U16(chunk(idx, dims.0 * dims.1)), dims, &targets[&idx], w, 1).unwrap();
                }
                let RasterData::U16(want) = want else { unreachable!() };
                for stripes in [2, 3, 5] {
                    let handle = crate::block_cache::new_handle();
                    let mut decode = |place: &mut PlaceChunk| {
                        chunks
                            .iter()
                            .rev()
                            .try_for_each(|&(idx, dims)| place((idx, DecodingResult::U16(chunk(idx, dims.0 * dims.1)), dims)))
                    };
                    let mut got = vec![u16::MAX; n];
                    assert!(place_in_stripes(&mut got, stripes, &targets, (w, ch), 1, Some((handle, 0)), &mut decode).unwrap());
                    assert_eq!(got, want, "{w:?} {cw}x{ch} chunks of planes {planes:?} in {stripes} stripes");
                    assert!(chunks.iter().all(|&(idx, _)| crate::block_cache::get(handle, 0, idx).is_some()));
                }
            }
        }
    }

    /// Bands are copied in groups while every thread of the pool waits for a lock that the reading
    /// thread holds (a raster shared with the pool's tasks): the copy does not wait for the pool.
    #[cfg(unix)]
    #[test]
    fn bands_are_copied_in_groups_while_the_pool_waits_for_the_readers_lock() {
        crate::par::alone(60, || {
            let (dw, dh, spp) = (256, 256, 8);
            let vals: Vec<u32> = (0..(dw * dh * spp) as u32).collect();
            let map: Vec<(usize, usize)> = (0..spp).map(|s| (s, s)).collect();
            let targets: std::collections::HashMap<u32, Vec<ChunkTarget>> = std::collections::HashMap::from([(0, vec![(0, 0, &map)])]);
            let lock = std::sync::Mutex::new(());
            let held = lock.lock().unwrap();
            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| crate::par::map_range(4 * crate::par::threads(), |_| drop(lock.lock())));
                std::thread::sleep(std::time::Duration::from_millis(200));
                let mut out = vec![0u32; dw * dh * spp];
                let mut decode = |place: &mut PlaceChunk| place((0, DecodingResult::U32(vals.clone()), (dw, dh)));
                let placed = place_in_groups(&mut out, 4, &map, &targets, Window::new(0, 0, dw, dh), spp, None, &mut decode);
                // Released before the result is checked, so that a failure fails the test rather
                // than leaving the waiting thread blocked.
                drop(held);
                waiting.join().unwrap();
                placed.unwrap() && (0..spp).all(|b| (0..dw * dh).all(|p| out[b * dw * dh + p] == vals[p * spp + b]))
            })
        });
    }

    /// A read whose bands are copied in groups returns the error of a chunk that fails to decode,
    /// or that differs in sample type, rather than waiting for its copy threads.
    #[test]
    fn bands_copied_in_groups_return_a_chunks_error() {
        let map: Vec<(usize, usize)> = (0..4).map(|s| (s, s)).collect();
        let targets: std::collections::HashMap<u32, Vec<ChunkTarget>> = (0..8).map(|i| (i, vec![(0, 0, &map)])).collect();
        let w = Window::full(8, 8);
        let mut out = vec![0u8; 4 * 64];
        let mut failing = |place: &mut PlaceChunk| {
            place((0, DecodingResult::U8(vec![1; 256]), (8, 8)))?;
            Err(Error::InvalidData("a chunk that does not decode".into()))
        };
        let e = place_in_groups(&mut out, 2, &map, &targets, w, 4, None, &mut failing).unwrap_err();
        assert!(e.to_string().contains("does not decode"), "{e}");
        let mut mixed = |place: &mut PlaceChunk| {
            (0..8u32).try_for_each(|i| {
                place((i, if i == 2 { DecodingResult::U16(vec![1; 256]) } else { DecodingResult::U8(vec![1; 256]) }, (8, 8)))
            })
        };
        let e = place_in_groups(&mut out, 2, &map, &targets, w, 4, None, &mut mixed).unwrap_err();
        assert!(e.to_string().contains("differ in sample type"), "{e}");
    }

    /// A copy thread's panic (a chunk the window has no place for) reaches the reading thread,
    /// rather than leaving it waiting for the thread.
    #[test]
    fn a_panic_copying_bands_in_groups_reaches_the_reader() {
        let map: Vec<(usize, usize)> = (0..4).map(|s| (s, s)).collect();
        let targets: std::collections::HashMap<u32, Vec<ChunkTarget>> = (0..8).map(|i| (i, vec![(0, 0, &map)])).collect();
        let mut out = vec![0u8; 4 * 64];
        let mut unplaced = |place: &mut PlaceChunk| (0..16u32).try_for_each(|i| place((i, DecodingResult::U8(vec![1; 256]), (8, 8))));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            place_in_groups(&mut out, 2, &map, &targets, Window::full(8, 8), 4, None, &mut unplaced)
        }));
        assert!(panicked.is_err());
    }

    /// With the cache off, reads decode every time and look nothing up.
    #[test]
    fn a_disabled_cache_decodes_every_read() {
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (40, 40, 1), sequence(DataType::U8, 1600, 2), &[]);
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let first = read_f64(&mut r, Window::full(40, 40), &[1], None);
        assert_eq!(first, read_f64(&mut r, Window::full(40, 40), &[1], None));
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 0));
    }

    /// Random windows read the same values with the cache on (twice, the second time from it) as
    /// with it off, for several sample types, and for pixel-interleaved, band-interleaved and
    /// multi-band images.
    #[test]
    fn random_windows_read_the_same_with_the_cache_on_and_off() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        type Case<'a> = (DataType, usize, &'a [(&'a str, &'a str)]);
        let cases: [Case; 6] = [
            (DataType::U8, 1, &[]),
            (DataType::U16, 3, &[]),
            (DataType::I16, 3, &[("INTERLEAVE", "BAND")]),
            (DataType::F32, 1, &[]),
            (DataType::F32, 2, &[("INTERLEAVE", "BAND")]),
            (DataType::U8, 3, &[("INTERLEAVE", "PIXEL")]),
        ];
        for (k, (data_type, bands, options)) in cases.iter().enumerate() {
            let (cols, rows) = (83, 57);
            let path = dir.path().join(format!("case{k}.tif"));
            write_tiled_tiff(&path, (cols, rows, *bands), sequence(*data_type, cols * rows * bands, k), options);
            let windows = some_windows(cols, rows, 25);
            let band_sets: [Vec<usize>; 2] = [(1..=*bands).collect(), vec![*bands, 1]];
            let read_all = |r: &mut LazyRaster| -> Vec<Vec<f64>> {
                windows.iter().enumerate().map(|(i, w)| read_f64(r, *w, &band_sets[i % 2], None)).collect()
            };
            crate::block_cache::set_max_bytes(0);
            let off = read_all(&mut LazyRaster::open(path.to_str().unwrap()).unwrap());
            crate::block_cache::set_max_bytes(64 << 20);
            let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
            assert_eq!(read_all(&mut r), off, "case {k}: the first pass");
            let (_, misses) = crate::block_cache::tests::take_lookups();
            assert!(misses > 0);
            assert_eq!(read_all(&mut r), off, "case {k}: the second pass");
            assert_eq!(crate::block_cache::tests::take_lookups().1, 0, "case {k}: the second pass decodes nothing");
        }
    }

    /// A cache too small for a read's chunks still reads the right values.
    #[test]
    fn a_small_cache_still_reads_the_same_values() {
        let _serial = crate::block_cache::tests::cache_test_guard(3000);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (96, 96, 1), sequence(DataType::U16, 96 * 96, 3), &[]);
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let expected = sequence(DataType::U16, 96 * 96, 3).to_f64_vec();
        for w in some_windows(96, 96, 20) {
            let got = read_f64(&mut r, w, &[1], None);
            let want: Vec<f64> =
                (w.y..w.y + w.height).flat_map(|y| (w.x..w.x + w.width).map(move |x| (y, x))).map(|(y, x)| expected[y * 96 + x]).collect();
            assert_eq!(got, want, "{w:?}");
        }
    }

    /// Half-float chunks are cached as decoded and converted to `f32` when placed.
    #[test]
    fn half_float_chunks_are_read_from_the_cache() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let values: Vec<half::f16> = (0..8).map(|i| half::f16::from_f32(i as f32 * 0.5 - 1.0)).collect();
        let data: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let tags: [(u16, u16, u32); 10] = [
            (256, 3, 4),
            (257, 3, 2),
            (258, 3, 16),
            (259, 3, 1),
            (262, 3, 1),
            (273, 4, 0),
            (277, 3, 1),
            (278, 3, 2),
            (279, 4, 16),
            (339, 3, 3),
        ];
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
        b.extend(&data);
        let mut r = LazyRaster::from_tiff_bytes(b).unwrap().unwrap();
        assert_eq!(r.data_type(), DataType::F32);
        let want: Vec<f64> = values.iter().map(|v| f64::from(v.to_f32())).collect();
        let w = Window::new(1, 0, 3, 2);
        let sub: Vec<f64> = [1, 2, 3, 5, 6, 7].iter().map(|&i| want[i]).collect();
        assert_eq!(read_f64(&mut r, w, &[1], None), sub);
        assert_eq!(crate::block_cache::tests::take_lookups(), (0, 1));
        assert_eq!(read_f64(&mut r, w, &[1], None), sub);
        assert_eq!(read_f64(&mut r, Window::full(4, 2), &[1], None), want);
        assert_eq!(crate::block_cache::tests::take_lookups(), (2, 0));
    }

    /// The chunks of an external `.ovr` level are cached too, apart from the TIFF's own.
    #[test]
    fn external_overview_windows_read_the_same_from_the_cache() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("img.tif");
        write_tiled_tiff(&tif, (80, 64, 1), sequence(DataType::U8, 80 * 64, 4), &[]);
        let ovr = dir.path().join("ovr.tif");
        write_tiled_tiff(&ovr, (40, 32, 1), sequence(DataType::U8, 40 * 32, 5), &[]);
        std::fs::rename(&ovr, dir.path().join("img.tif.ovr")).unwrap();
        let mut r = LazyRaster::open(tif.to_str().unwrap()).unwrap();
        assert_eq!(r.overviews(), [(40, 32)]);
        let w = Window::new(3, 2, 30, 25);
        let first = read_f64(&mut r, w, &[1], Some(0));
        let (hits, misses) = crate::block_cache::tests::take_lookups();
        assert_eq!((hits, misses), (0, 6));
        assert_eq!(read_f64(&mut r, w, &[1], Some(0)), first);
        assert_eq!(crate::block_cache::tests::take_lookups(), (6, 0));
        // The full-resolution level has chunks of its own, not the overview's.
        let full = read_f64(&mut r, Window::new(3, 2, 30, 25), &[1], None);
        assert_eq!(crate::block_cache::tests::take_lookups().0, 0);
        let expected = sequence(DataType::U8, 80 * 64, 4).to_f64_vec();
        assert_eq!(full[0], expected[2 * 80 + 3]);
    }

    /// GDAL 3.13.3 treats an external overview as its own TIFF, even at the base size.
    #[test]
    fn equal_sized_external_overview_does_not_claim_the_base_internal_mask() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.tif");
        let cfg = crate::raster::RasterConfig { cols: 16, rows: 16, bands: 1, data_type: DataType::U8, ..Default::default() };
        let dataset = RasterDataset::with_driver(
            crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![7; 256])).unwrap(),
            RasterDriver::GTiff,
            false,
        );
        crate::write_raster_dataset(
            &dataset,
            path.to_str().unwrap(),
            &crate::RasterWriteOptions { mask: Some(vec![0; 256]), ..Default::default() },
        )
        .unwrap();
        {
            let mut output = std::fs::File::create(dir.path().join("image.tif.ovr")).unwrap();
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut output).unwrap();
            let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(16, 16).unwrap();
            image.encoder().write_tag(Tag::NewSubfileType, 1u32).unwrap();
            image.write_data(&[9u8; 256]).unwrap();
        }
        let mut source = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(source.overviews(), [(16, 16)]);
        assert_eq!(source.read_mask(Window::full(16, 16), None).unwrap(), Some(vec![0; 256]));
        assert!(!source.has_overview_mask(0));
        assert!(!source.level_has_own_mask(0));
        assert_eq!(source.read_mask(Window::full(16, 16), Some(0)).unwrap(), None);
    }

    /// Readers of different files never share chunks, though their chunks have the same indexes.
    #[test]
    fn readers_of_different_files_never_share_chunks() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.tif"), dir.path().join("b.tif"));
        write_tiled_tiff(&a, (64, 64, 1), sequence(DataType::U8, 64 * 64, 1), &[]);
        write_tiled_tiff(&b, (64, 64, 1), sequence(DataType::U8, 64 * 64, 2), &[]);
        let (mut ra, mut rb) = (LazyRaster::open(a.to_str().unwrap()).unwrap(), LazyRaster::open(b.to_str().unwrap()).unwrap());
        let w = Window::full(64, 64);
        let (va, vb) = (read_f64(&mut ra, w, &[1], None), read_f64(&mut rb, w, &[1], None));
        assert_ne!(va, vb);
        assert_eq!(va, sequence(DataType::U8, 64 * 64, 1).to_f64_vec());
        assert_eq!(read_f64(&mut ra, w, &[1], None), va);
        assert_eq!(read_f64(&mut rb, w, &[1], None), vb);
    }

    /// A file replaced by a rename under an open reader (#432): the reader keeps reading the
    /// original, as GDAL does, and a reader opened after the rename reads the new file, never
    /// the old file's cached chunks.
    #[test]
    fn a_file_replaced_under_an_open_reader_keeps_reading_the_original() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("img.tif");
        let (old, new) = (sequence(DataType::U8, 64 * 64, 1), sequence(DataType::U8, 64 * 64, 2));
        write_tiled_tiff(&path, (64, 64, 1), old.clone(), &[]);
        let w = Window::full(64, 64);
        let mut first = LazyRaster::open(path.to_str().unwrap()).unwrap();
        // Part of the file is read, and cached, before the replacement.
        let corner = read_f64(&mut first, Window::new(0, 0, 20, 20), &[1], None);
        assert_eq!(corner[0], old.to_f64_vec()[0]);
        let replacement = dir.path().join("replacement.tif");
        write_tiled_tiff(&replacement, (64, 64, 1), new.clone(), &[]);
        std::fs::rename(&replacement, &path).unwrap();
        let mut second = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(read_f64(&mut second, w, &[1], None), new.to_f64_vec());
        assert_eq!(read_f64(&mut first, w, &[1], None), old.to_f64_vec());
        assert_eq!(read_f64(&mut first, w, &[1], None), old.to_f64_vec());
    }

    /// A reader that is closed gives back its chunks.
    #[test]
    fn a_closed_reader_drops_its_cached_chunks() {
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        write_tiled_tiff(&path, (64, 64, 1), sequence(DataType::U8, 64 * 64, 1), &[]);
        let file = std::fs::File::open(&path).unwrap();
        let source = Source::File(crate::vfs::NearSeek::with_capacity(
            crate::geotiff::LOCAL_READ_BUFFER_BYTES,
            crate::geotiff::FileCursor::new(file),
        ));
        let mut r = TiffRaster::new::<true>(source, None, TiffReadLimits::default()).unwrap();
        // A window: a whole read would keep no chunk.
        r.read_samples(0, Window::new(0, 0, 16, 16), &[1], true, None).unwrap();
        let handle = r.cache_handle;
        assert!(crate::block_cache::get(handle, 0, 0).is_some());
        drop(r);
        assert!(crate::block_cache::get(handle, 0, 0).is_none());
    }

    /// Each level keeps the storage (planar or not, compression) of its own image: a full
    /// resolution image of pixel-interleaved LZW tiles and an external overview of
    /// band-interleaved Deflate ones, read in alternation and repeatedly, decode as they are
    /// stored, never as the other level was.
    #[test]
    fn levels_of_different_storage_are_each_decoded_as_stored() {
        // No cached chunk: every read decodes, so a wrong cached storage would show.
        let _serial = crate::block_cache::tests::cache_test_guard(0);
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("img.tif");
        write_tiled_tiff(&tif, (64, 48, 3), sequence(DataType::U8, 64 * 48 * 3, 6), &[("INTERLEAVE", "PIXEL")]);
        let ovr = dir.path().join("img.tif.ovr");
        let small = sequence(DataType::U8, 32 * 24 * 3, 8);
        let cfg = crate::raster::RasterConfig { cols: 32, rows: 24, bands: 3, data_type: DataType::U8, ..Default::default() };
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::GTiff),
            compression: Some("DEFLATE".into()),
            tile_size: Some(16),
            creation_options: vec![("INTERLEAVE".into(), "BAND".into())],
            ..Default::default()
        };
        let dataset =
            RasterDataset::with_driver(crate::raster::Raster::from_data_native(cfg, small.clone()).unwrap(), RasterDriver::GTiff, false);
        crate::write_raster_dataset(&dataset, ovr.to_str().unwrap(), &options).unwrap();

        // What each file's tags say, read independently of the reader under test.
        let stored = |path: &std::path::Path| {
            let mut dec = Decoder::new(BufReader::new(std::fs::File::open(path).unwrap())).unwrap();
            let planar = dec.find_tag_unsigned::<u16>(Tag::PlanarConfiguration).unwrap() == Some(2);
            Storage { planar, compression: dec.find_tag_unsigned::<u16>(Tag::Compression).unwrap().unwrap() }
        };
        let (full_storage, small_storage) = (stored(&tif), stored(&ovr));
        assert_eq!(full_storage, Storage { planar: false, compression: 5 }, "LZW tiles, pixel-interleaved");
        assert!(small_storage.planar && small_storage.compression != 5, "Deflate tiles, band-interleaved: {small_storage:?}");

        let mut r = LazyRaster::open(tif.to_str().unwrap()).unwrap();
        assert_eq!(r.overviews(), [(32, 24)]);
        let expected = |data: &RasterData, (width, height): (usize, usize), w: Window| -> Vec<f64> {
            let data = data.to_f64_vec();
            (0..3)
                .flat_map(|b| (w.y..w.y + w.height).flat_map(move |y| (w.x..w.x + w.width).map(move |x| (b, y, x))))
                .map(|(b, y, x)| data[(b * height + y) * width + x])
                .collect()
        };
        let full = sequence(DataType::U8, 64 * 48 * 3, 6);
        let (wf, ws) = (Window::new(5, 3, 40, 30), Window::new(2, 1, 25, 20));
        for pass in 0..2 {
            assert_eq!(read_f64(&mut r, wf, &[1, 2, 3], None), expected(&full, (64, 48), wf), "full resolution, pass {pass}");
            assert_eq!(read_f64(&mut r, ws, &[1, 2, 3], Some(0)), expected(&small, (32, 24), ws), "overview, pass {pass}");
        }
        let Inner::Tiff(tiff) = &r.inner else { panic!("not a TIFF reader") };
        assert_eq!(tiff.levels[0].storage, Some(full_storage));
        let own = tiff.ovr.as_ref().expect("the external overview is attached");
        assert_eq!(own.levels[0].storage, Some(small_storage));
    }

    /// Float16 samples of a pixel-interleaved image under the floating-point predictor, stored in
    /// strips that the windows cross, read lazily as the values written. The strips are built here
    /// with the predictor applied by hand (byte planes of each row, differenced by sample), apart
    /// from terrio's decoding of it, compressed with Deflate (left to the `tiff` crate) and with
    /// Zstandard (decoded by terrio's own chunk codec).
    #[test]
    fn pixel_interleaved_float16_multiband_windows_undo_the_floating_point_predictor() {
        use std::io::Write;
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (width, height, spp, rows_per_strip) = (6usize, 5usize, 3usize, 2usize);
        let values: Vec<half::f16> = (0..width * height * spp)
            .map(|i| half::f16::from_f32((i as f32 * 0.37 - 20.0) * if i % 4 == 0 { -1.0 } else { 1.0 }))
            .collect();
        // Deflate strips are decoded by the `tiff` crate, Zstandard ones by terrio's `ChunkCodec`.
        for compression in [8u16, 50000] {
            let mut strips: Vec<Vec<u8>> = Vec::new();
            for strip in values.chunks(rows_per_strip * width * spp) {
                let mut stored = Vec::new();
                for row in strip.chunks(width * spp) {
                    // Most significant bytes of every sample first, then the next ones; then each byte
                    // less the one a pixel's samples before it.
                    let planes: Vec<u8> = (0..2).flat_map(|b| row.iter().map(move |v| v.to_be_bytes()[b])).collect();
                    stored.extend((0..planes.len()).map(|i| if i < spp { planes[i] } else { planes[i].wrapping_sub(planes[i - spp]) }));
                }
                strips.push(if compression == 8 {
                    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                    z.write_all(&stored).unwrap();
                    z.finish().unwrap()
                } else {
                    crate::zstandard::compress(&stored, 9).unwrap()
                });
            }
            // A classic little-endian TIFF: the directory, the arrays it points to, then the strips.
            let n = strips.len();
            let entries: u32 = 12;
            let arrays = 8 + 2 + entries * 12 + 4;
            let (bits_at, format_at, offsets_at, counts_at) = (arrays, arrays + 6, arrays + 12, arrays + 12 + 4 * n as u32);
            let mut at = counts_at + 4 * n as u32;
            let offsets: Vec<u32> = strips
                .iter()
                .map(|s| {
                    at += s.len() as u32;
                    at - s.len() as u32
                })
                .collect();
            let shorts = |v: u32| (3u16, 1u32, v);
            let tags: [(u16, (u16, u32, u32)); 12] = [
                (256, shorts(width as u32)),
                (257, shorts(height as u32)),
                (258, (3, 3, bits_at)),
                (259, shorts(u32::from(compression))),
                (262, shorts(2)),
                (273, (4, n as u32, offsets_at)),
                (277, shorts(spp as u32)),
                (278, shorts(rows_per_strip as u32)),
                (279, (4, n as u32, counts_at)),
                (284, shorts(1)),
                (317, shorts(3)),
                (339, (3, 3, format_at)),
            ];
            let mut b = b"II*\0".to_vec();
            b.extend(8u32.to_le_bytes());
            b.extend((tags.len() as u16).to_le_bytes());
            for (tag, (typ, count, value)) in tags {
                b.extend(tag.to_le_bytes());
                b.extend(typ.to_le_bytes());
                b.extend(count.to_le_bytes());
                b.extend(value.to_le_bytes());
            }
            b.extend(0u32.to_le_bytes());
            b.extend([16u16, 16, 16, 3, 3, 3].iter().flat_map(|v| v.to_le_bytes()));
            b.extend(offsets.iter().flat_map(|v| v.to_le_bytes()));
            b.extend(strips.iter().flat_map(|s| (s.len() as u32).to_le_bytes()));
            for s in &strips {
                b.extend(s);
            }
            let mut r = LazyRaster::from_tiff_bytes(b).unwrap().unwrap();
            assert_eq!((r.data_type(), r.band_count()), (DataType::F32, 3));
            let expected = |w: Window, bands: &[usize]| -> Vec<f64> {
                bands
                    .iter()
                    .flat_map(|&b| (w.y..w.y + w.height).flat_map(move |y| (w.x..w.x + w.width).map(move |x| (b, y, x))))
                    .map(|(b, y, x)| f64::from(values[(y * width + x) * spp + b - 1].to_f32()))
                    .collect()
            };
            // Windows inside a strip, across strips, and of single bands.
            for (w, bands) in [
                (Window::full(width, height), vec![1, 2, 3]),
                (Window::new(1, 1, 4, 3), vec![1, 2, 3]),
                (Window::new(2, 0, 3, 5), vec![3, 1]),
                (Window::new(0, 4, 6, 1), vec![2]),
            ] {
                assert_eq!(read_f64(&mut r, w, &bands, None), expected(w, &bands), "compression {compression}, {w:?} bands {bands:?}");
            }
            // Whose decoder read them: terrio's for Zstandard, the `tiff` crate's for Deflate.
            let Inner::Tiff(tiff) = &r.inner else { panic!("not a TIFF reader") };
            assert_eq!(tiff.levels[0].codec.as_ref().map(Option::is_some), Some(compression != 8), "compression {compression}");
        }
    }

    /// `metadata_item`/`band_metadata_item` cover the default, `IMAGE_STRUCTURE` and `RPC`
    /// domains of a written GeoTIFF, as GDAL's `GetMetadataItem` reports them (GDAL 3.13.3),
    /// and of the same raster in memory.
    #[test]
    fn metadata_items_cover_default_image_structure_and_rpc_domains() {
        let ds = RasterDataset::new(
            crate::raster::Raster::from_data_native(
                crate::raster::RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::U16, ..Default::default() },
                RasterData::from_f64_vec(DataType::U16, vec![7.0; 16]),
            )
            .unwrap(),
            false,
        );
        let mut rpc = vec![0.0; 92];
        rpc[2] = 50.5;
        rpc[6] = 100.0;
        rpc[12] = 1.0;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meta.tif");
        crate::write_raster_dataset(
            &ds,
            path.to_str().unwrap(),
            &crate::RasterWriteOptions {
                compression: Some("DEFLATE".into()),
                creation_options: vec![("NBITS".into(), "12".into())],
                rpc,
                metadata: vec![("STATISTICS_MINIMUM".into(), "3".into()), ("software".into(), "terrio-test".into())],
                band_metadata: vec![crate::BandMetadata {
                    description: Some("height".into()),
                    items: vec![("BAND_1_EXTRA".into(), "x".into())],
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();
        let r = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        // Default domain: keys match case-insensitively, from the GDAL_METADATA tag.
        assert_eq!(r.metadata_item("STATISTICS_MINIMUM", ""), Some("3".to_string()));
        assert_eq!(r.metadata_item("Software", ""), Some("terrio-test".to_string()));
        assert_eq!(r.metadata_item("MISSING", ""), None);
        // IMAGE_STRUCTURE: the stored image's compression and interleave.
        assert_eq!(r.metadata_item("COMPRESSION", "IMAGE_STRUCTURE"), Some("DEFLATE".to_string()));
        assert_eq!(r.metadata_item("interleave", "image_structure"), Some("BAND".to_string()), "single band, as GDAL reports");
        // RPC domain: from the RPCCoefficientTag, formatted as GDAL formats it.
        assert_eq!(r.metadata_item("HEIGHT_OFF", "RPC"), Some("100".to_string()));
        assert_eq!(r.metadata_item("line_off", "rpc"), Some("50.5".to_string()));
        let coeffs = r.metadata_item("LINE_NUM_COEFF", "RPC").unwrap();
        assert_eq!(coeffs.split_whitespace().count(), 20);
        assert!(coeffs.starts_with("1 "));
        // Band-level: default-domain items, the description, and NBITS narrower than the type.
        assert_eq!(r.band_metadata_item(1, "band_1_extra", ""), Some("x".to_string()));
        assert_eq!(r.band_metadata_item(2, "BAND_1_EXTRA", ""), None, "out of range");
        assert_eq!(r.band_metadata()[0].description.as_deref(), Some("height"));
        assert_eq!(r.band_metadata_item(1, "NBITS", "IMAGE_STRUCTURE"), Some("12".to_string()));
        assert_eq!(r.sample_bits(), Some(12));
        assert_eq!(r.band_data_type(1), DataType::U16);

        let mut retained = r;
        let shared = retained.shared();
        for handle in [&retained, &shared] {
            assert_eq!(handle.metadata_item("COMPRESSION", "IMAGE_STRUCTURE"), Some("DEFLATE".into()));
            assert_eq!(handle.metadata_item("HEIGHT_OFF", "RPC"), Some("100".into()));
            assert_eq!(handle.metadata_item("Software", ""), Some("terrio-test".into()));
        }
        crate::config::push_scope(std::collections::HashMap::from([("TERRIO_DISABLE_READDIR_ON_OPEN".into(), Some("EMPTY_DIR".into()))]));
        assert_eq!(retained.metadata_item("HEIGHT_OFF", "RPC"), Some("100".into()));
        assert_eq!(shared.metadata_item("HEIGHT_OFF", "RPC"), Some("100".into()));
        let mut restricted = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        crate::config::pop_scope();
        assert!(restricted.rpc().unwrap().is_some());
        let worker = restricted.shared();
        std::thread::spawn(move || {
            assert_eq!(restricted.metadata_item("HEIGHT_OFF", "RPC"), Some("100".into()));
            assert_eq!(worker.metadata_item("HEIGHT_OFF", "RPC"), Some("100".into()));
        })
        .join()
        .unwrap();

        // The same dataset in memory: default-domain items, and NBITS from its IMAGE_STRUCTURE
        // domain (set_sample_bits keeps only widths narrower than the unsigned type).
        let mut mem = ds.clone();
        mem.raster.metadata = vec![("STATISTICS_MINIMUM".into(), "3".into())];
        mem.set_sample_bits(9);
        let m = LazyRaster::from(mem);
        assert_eq!(m.metadata_item("statistics_minimum", ""), Some("3".to_string()));
        assert_eq!(m.metadata_item("COMPRESSION", "IMAGE_STRUCTURE"), None);
        assert_eq!(m.band_metadata_item(1, "NBITS", "IMAGE_STRUCTURE"), Some("9".to_string()));
        assert_eq!(m.sample_bits(), Some(9));
        assert_eq!(m.band_data_type(1), DataType::U16);
    }

    /// An uncompressed GeoTIFF reports no `COMPRESSION` item (as GDAL does), and 8-bit signed
    /// samples report neither `PIXELTYPE` nor `NBITS`, since Int8 is already explicit.
    #[test]
    fn tiff_image_structure_omits_compression_and_redundant_signed_byte_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let write = |data_type: DataType| {
            let ds = RasterDataset::new(
                crate::raster::Raster::from_data_native(
                    crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type, ..Default::default() },
                    RasterData::from_f64_vec(data_type, vec![0.0; 4]),
                )
                .unwrap(),
                false,
            );
            let path = dir.path().join(format!("{data_type:?}.tif"));
            crate::write_raster_dataset(&ds, path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
            crate::open_raster_lazy(path.to_str().unwrap()).unwrap()
        };
        let r = write(DataType::U8);
        assert_eq!(r.data_type(), DataType::U8);
        assert_eq!(r.metadata_item("COMPRESSION", "IMAGE_STRUCTURE"), None, "uncompressed, as GDAL reports none");
        assert_eq!(r.metadata_item("INTERLEAVE", "IMAGE_STRUCTURE"), Some("BAND".to_string()), "single band, as GDAL reports");
        assert_eq!(r.band_metadata_item(1, "NBITS", "IMAGE_STRUCTURE"), None, "full type width: no NBITS");
        let r = write(DataType::I8);
        assert_eq!(r.data_type(), DataType::I8);
        assert_eq!(r.band_data_type(1), DataType::I8);
        assert_eq!(r.band_metadata_item(1, "PIXELTYPE", "IMAGE_STRUCTURE"), None);
        assert_eq!(r.band_metadata_item(1, "NBITS", "IMAGE_STRUCTURE"), None);
    }

    /// An in-memory raster's `NBITS` now reaches the existing stored-width callers on purpose
    /// (as GDAL reports it for in-memory datasets too): `sample_bits`, `copy_sample_bits`/
    /// `widest_sample_bits`, and a translate of the raster emits `NBITS` in its output.
    #[test]
    fn in_memory_nbits_propagates_to_stored_width_callers_and_translate() {
        let mut ds = RasterDataset::new(
            crate::raster::Raster::from_data_native(
                crate::raster::RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::U16, ..Default::default() },
                RasterData::from_f64_vec(DataType::U16, vec![7.0; 16]),
            )
            .unwrap(),
            false,
        );
        ds.set_sample_bits(12);
        let mut lazy = LazyRaster::from(ds);
        assert_eq!(lazy.sample_bits(), Some(12));
        assert_eq!(lazy.level_sample_bits(None), Some(12));
        assert_eq!(lazy.widest_sample_bits(), Some(12));
        let out = crate::ops::translate::translate_lazy(
            &mut lazy,
            &crate::ops::translate::TranslateOptions::default(),
            crate::ops::overview::OverviewSelection::Auto,
        )
        .unwrap();
        let nbits = out
            .metadata_domains
            .iter()
            .find(|(b, d, _)| *b == Some(0) && d == "IMAGE_STRUCTURE")
            .and_then(|(_, _, items)| items.iter().find(|(k, _)| k == "NBITS"))
            .map(|(_, v)| v.clone());
        assert_eq!(nbits.as_deref(), Some("12"), "{:?}", out.metadata_domains);
    }

    #[test]
    fn memory_windows_preserve_each_selected_bands_nbits() {
        let cfg = crate::raster::RasterConfig { cols: 2, rows: 1, bands: 2, data_type: DataType::U16, ..Default::default() };
        let mut ds =
            RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U16(vec![1, 2, 3000, 3001])).unwrap(), false);
        ds.metadata_domains = vec![
            (Some(0), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "9".into())]),
            (Some(1), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "12".into())]),
        ];
        let mut original = LazyRaster::from(ds);
        assert_eq!(original.sample_bits(), None, "heterogeneous widths have no single sample width");
        let shared = original.shared();
        for mut source in [original, shared] {
            let out = source.read_window(Window::full(2, 1), &WindowOptions { bands: vec![2], ..Default::default() }).unwrap();
            assert_eq!(out.band_sample_bits(0), Some(12));
            assert_eq!(out.raster.data.to_f64_vec(), [3000.0, 3001.0]);
        }
    }

    #[test]
    fn complex_components_use_their_owning_band_metadata() {
        let cfg = crate::raster::RasterConfig { cols: 1, rows: 1, bands: 4, data_type: DataType::I16, ..Default::default() };
        let mut ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::I16(vec![1, 2, 3, 4])).unwrap(), false);
        ds.complex = true;
        ds.band_metadata =
            ["first", "second"].map(|name| crate::BandMetadata { items: vec![("OWNER".into(), name.into())], ..Default::default() }).into();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("complex-metadata.tif");
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        for mut source in [LazyRaster::from(ds), crate::open_raster_lazy(path.to_str().unwrap()).unwrap()] {
            let shared = source.shared();
            for handle in [&source, &shared] {
                for (band, owner) in ["first", "first", "second", "second"].iter().enumerate() {
                    assert_eq!(handle.band_metadata_item(band + 1, "OWNER", ""), Some((*owner).into()));
                }
            }
        }
    }

    #[test]
    fn rpc_metadata_uses_a_local_sidecar_without_an_embedded_tag() {
        let cfg = crate::raster::RasterConfig { cols: 1, rows: 1, bands: 1, data_type: DataType::U8, ..Default::default() };
        let ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![1])).unwrap(), false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sidecar.tif");
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        let mut text = "LINE_OFF: 50\nSAMP_OFF: 50\nLAT_OFF: 45\nLONG_OFF: 10\nHEIGHT_OFF: 123\n".to_string();
        for name in ["LINE_NUM_COEFF", "LINE_DEN_COEFF", "SAMP_NUM_COEFF", "SAMP_DEN_COEFF"] {
            for index in 1..=20 {
                text.push_str(&format!("{name}_{index}: {}\n", u8::from(index == 1)));
            }
        }
        std::fs::write(dir.path().join("sidecar_RPC.TXT"), text).unwrap();
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        let shared = source.shared();
        for handle in [&source, &shared] {
            assert_eq!(handle.metadata_item("HEIGHT_OFF", "RPC"), Some("123".into()));
        }
        for option in ["TERRIO_DISABLE_READDIR_ON_OPEN", "GDAL_DISABLE_READDIR_ON_OPEN"] {
            crate::config::push_scope(std::collections::HashMap::from([(option.into(), Some("EMPTY_DIR".into()))]));
            for handle in [&source, &shared] {
                assert_eq!(handle.metadata_item("HEIGHT_OFF", "RPC"), None);
            }
            let mut restricted = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            crate::config::pop_scope();
            assert!(restricted.rpc().unwrap().is_none());
            let worker = restricted.shared();
            std::thread::spawn(move || {
                assert_eq!(restricted.metadata_item("HEIGHT_OFF", "RPC"), None);
                assert_eq!(worker.metadata_item("HEIGHT_OFF", "RPC"), None);
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn compression_metadata_distinguishes_ycbcr_jpeg() {
        let cfg = crate::raster::RasterConfig { cols: 16, rows: 16, bands: 3, data_type: DataType::U8, ..Default::default() };
        let ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![100; 16 * 16 * 3])).unwrap(), false);
        let dir = tempfile::tempdir().unwrap();
        for (photometric, expected) in [("RGB", "JPEG"), ("YCBCR", "YCbCr JPEG")] {
            let path = dir.path().join(format!("{photometric}.tif"));
            let options = crate::RasterWriteOptions {
                compression: Some("JPEG".into()),
                creation_options: vec![("PHOTOMETRIC".into(), photometric.into())],
                ..Default::default()
            };
            crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
            let source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            assert_eq!(source.metadata_item("COMPRESSION", "IMAGE_STRUCTURE"), Some(expected.into()));
        }
    }

    /// One shared NBITS rule for reading and writing: only the unsigned Byte/UInt16/UInt32
    /// containers report it, so a UInt64 raster never does, in memory or in a file.
    #[test]
    fn nbits_is_reported_only_for_byte_u16_u32() {
        assert!(!crate::dataset::nbits_capable(DataType::U64));
        assert!(crate::dataset::nbits_capable(DataType::U8));
        assert!(crate::dataset::nbits_capable(DataType::U16));
        assert!(crate::dataset::nbits_capable(DataType::U32));
        // In memory: set_sample_bits keeps the same rule, so no NBITS domain appears.
        let mut ds = RasterDataset::new(
            crate::raster::Raster::from_data_native(
                crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::U64, ..Default::default() },
                RasterData::from_f64_vec(DataType::U64, vec![1.0; 4]),
            )
            .unwrap(),
            false,
        );
        ds.set_sample_bits(12);
        let m = LazyRaster::from(ds);
        assert_eq!(m.band_metadata_item(1, "NBITS", "IMAGE_STRUCTURE"), None);
        assert_eq!(m.sample_bits(), None);
        // In a file: a UInt64 GeoTIFF reports no NBITS either.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("u64.tif");
        let ds = RasterDataset::new(
            crate::raster::Raster::from_data_native(
                crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::U64, ..Default::default() },
                RasterData::from_f64_vec(DataType::U64, vec![1.0; 4]),
            )
            .unwrap(),
            false,
        );
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        let r = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        assert_eq!(r.data_type(), DataType::U64);
        assert_eq!(r.band_metadata_item(1, "NBITS", "IMAGE_STRUCTURE"), None);
    }

    /// Issue #1377: opening any local raster without a `.ovr` sidecar costs at most one extra file
    /// check (`is_file`), and zero when sidecars are disabled or `GTiff` is not allowed. Opening a
    /// VRT without `.ovr` does not eagerly open its source files either.
    #[test]
    fn open_without_ovr_probes_at_most_once() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::raster::RasterConfig { cols: 8, rows: 6, bands: 1, data_type: DataType::U8, ..Default::default() };
        let mut ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![5; 48])).unwrap(), false);
        ds.set_geo_transform([0.0, 1.0, 0.0, 6.0, 0.0, -1.0]);

        let tif = dir.path().join("a.tif");
        let png = dir.path().join("a.png");
        let jpg = dir.path().join("a.jpg");
        let asc = dir.path().join("a.asc");
        let vrt = dir.path().join("a.vrt");
        for p in [&tif, &png, &jpg, &asc] {
            crate::write_raster_dataset(&ds, p.to_str().unwrap(), &Default::default()).unwrap();
        }
        // VRT pointing to a missing source: proves `LazyRaster::open` stays lazy and does not open
        // VRT sources while checking for `a.vrt.ovr`.
        std::fs::write(
            &vrt,
            r#"<VRTDataset rasterXSize="8" rasterYSize="6"><GeoTransform>0,1,0,6,0,-1</GeoTransform><VRTRasterBand dataType="Byte" band="1"><SimpleSource><SourceFilename relativeToVRT="1">missing.tif</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff="0" yOff="0" xSize="8" ySize="6"/><DstRect xOff="0" yOff="0" xSize="8" ySize="6"/></SimpleSource></VRTRasterBand></VRTDataset>"#,
        )
        .unwrap();

        let count_open = |p: &std::path::Path| -> usize {
            OVR_PROBES.with(|c| c.set(0));
            let r = LazyRaster::open(p.to_str().unwrap()).unwrap();
            let probes = OVR_PROBES.with(std::cell::Cell::get);
            if p != vrt {
                assert!(r.overviews().is_empty());
            }
            probes
        };
        for p in [&tif, &png, &jpg, &asc, &vrt] {
            assert_eq!(count_open(p), 1, "{} without .ovr should probe at most once", p.display());
        }
        // Under EMPTY_DIR or an allow-list without GTiff, zero `.ovr` probes occur.
        for (key, val) in [
            ("TERRIO_DISABLE_READDIR_ON_OPEN", "EMPTY_DIR"),
            ("GDAL_DISABLE_READDIR_ON_OPEN", "EMPTY_DIR"),
            ("TERRIO_ALLOWED_DRIVERS", "PNG"),
        ] {
            crate::config::push_scope(std::collections::HashMap::from([(key.to_string(), Some(val.to_string()))]));
            OVR_PROBES.with(|c| c.set(0));
            let r = LazyRaster::open(png.to_str().unwrap()).unwrap();
            let probes = OVR_PROBES.with(std::cell::Cell::get);
            crate::config::pop_scope();
            assert!(r.overviews().is_empty());
            assert_eq!(probes, 0, "{key}={val} should not probe .ovr");
        }
    }

    #[test]
    fn whole_copy_bytes_counts_base_overviews_and_masks() {
        // 1024x1024 1-band U16 with base mask and two halved levels whose masks are generated:
        // base = 1024*1024*(2+1) = 3_145_728
        // lvl0 =  512*512*(2+1)  =   786_432
        // lvl1 =  256*256*(2+1)  =   196_608
        let total = super::whole_copy_bytes((1024, 1024), 1, 2, true, &[(512, 512), (256, 256)], |_| true).unwrap();
        assert_eq!(total, 1024 * 1024 * 3 + 512 * 512 * 3 + 256 * 256 * 3);
        let base_only = 1024 * 1024 * 2;
        assert!(total > base_only);

        // No base mask, only level 0 has an own mask (preserved mask pyramid):
        let partial = super::whole_copy_bytes((1024, 1024), 3, 1, false, &[(512, 512), (256, 256)], |i| i == 0).unwrap();
        assert_eq!(partial, 1024 * 1024 * 3 + 512 * 512 * 4 + 256 * 256 * 3);

        // Overflow in either base or overview levels returns None (refused by check_usable).
        assert_eq!(super::whole_copy_bytes((usize::MAX, 2), 1, 1, false, &[], |_| false), None);
        assert_eq!(super::whole_copy_bytes((16, 16), 1, 1, true, &[(usize::MAX, 2)], |_| true), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_local_and_whole_read_overview_copies_are_bounded_by_usable_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big_zero.tif");
        // 7168 x 4096 U16 = 56 MiB base; 1/2 overview = 14 MiB; combined = 70 MiB > 64 MiB.
        let cfg = crate::RasterConfig { cols: 7168, rows: 4096, bands: 1, data_type: DataType::U16, ..Default::default() };
        let base = crate::Raster::from_data_native(cfg, crate::raster::RasterData::U16(vec![0; 7168 * 4096])).unwrap();
        let ds = RasterDataset::new(base, false);
        let write_opts = crate::RasterWriteOptions {
            driver: Some(RasterDriver::Cog),
            compression: Some("DEFLATE".into()),
            creation_options: vec![("OVERVIEW_COUNT".into(), "1".into())],
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &write_opts).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        drop(ds);

        let src_str = path.to_str().unwrap().to_string();
        let other_str = dir.path().join("other.tif").to_str().unwrap().to_string();
        crate::par::alone(120, move || {
            let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            // SAFETY: `limit` is a valid rlimit, written by the first call and read by the second.
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_RSS, &mut limit) }, 0);
            limit.rlim_cur = 64 << 20;
            // SAFETY: as above.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_RSS, &limit) }, 0);
            assert_eq!(crate::dataset::fallible::usable_memory(), Some(64 << 20));

            let cog_auto = crate::RasterWriteOptions { driver: Some(RasterDriver::Cog), ..Default::default() };
            let cog_force = crate::RasterWriteOptions {
                driver: Some(RasterDriver::Cog),
                creation_options: vec![("OVERVIEWS".into(), "FORCE_USE_EXISTING".into())],
                ..Default::default()
            };

            // Non-local (in-memory/remote, `t.file` and `t.zip` both `None`): declined cleanly
            // without reading any overview level when base + overviews exceed usable memory.
            let mut non_local = LazyRaster::from_tiff_bytes(bytes).unwrap().expect("TIFF");
            let _ = crate::warnings::take();
            assert!(non_local.overviews_to_copy(&other_str, &cog_auto).unwrap().is_none());
            let warns = crate::warnings::take();
            assert!(warns.iter().any(|w| w.contains("too large to hold in memory")), "{warns:?}");
            let err = non_local.overviews_to_copy(&other_str, &cog_force).unwrap_err();
            assert!(err.to_string().contains("too large to hold in memory"), "{err}");

            // Local file written in-place (`!by_rows`): also declined cleanly.
            let mut local = LazyRaster::open(&src_str).unwrap();
            let _ = crate::warnings::take();
            assert!(local.overviews_to_copy(&src_str, &cog_auto).unwrap().is_none());
            let warns = crate::warnings::take();
            assert!(warns.iter().any(|w| w.contains("too large to hold in memory")), "{warns:?}");
            assert!(local.overviews_to_copy(&src_str, &cog_force).is_err());

            // Local file via `with_copied_overviews` (always whole-read): also declined cleanly.
            let _ = crate::warnings::take();
            assert!(local.with_copied_overviews(&other_str, &cog_auto).unwrap().overview_data.is_empty());
            let warns = crate::warnings::take();
            assert!(warns.iter().any(|w| w.contains("too large to hold in memory")), "{warns:?}");
            assert!(local.with_copied_overviews(&other_str, &cog_force).is_err());

            // Local file streamed to another path (`by_rows`): still accepted for streaming copy.
            assert!(local.overviews_to_copy(&other_str, &cog_auto).unwrap().is_some());
            true
        });
    }

    /// A COG written from a COG under a memory limit, with the threads and the rows of tiles it
    /// holds, is the file written without the limit: its pixels and its copied overviews.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn a_cog_copied_under_a_memory_limit_is_the_file_copied_without() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.tif");
        let (cols, rows) = (2048usize, 2048usize);
        let values: Vec<u16> = (0..cols * rows).map(|i| ((i * 31 + i / cols * 7) % 4099) as u16).collect();
        let cfg = crate::RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, ..Default::default() };
        let ds = RasterDataset::new(crate::Raster::from_data_native(cfg, crate::raster::RasterData::U16(values)).unwrap(), false);
        let options =
            crate::RasterWriteOptions { driver: Some(RasterDriver::Cog), compression: Some("DEFLATE".into()), ..Default::default() };
        crate::write_raster_dataset(&ds, src.to_str().unwrap(), &options).unwrap();
        let src = src.to_str().unwrap().to_string();
        let (free, capped) = (dir.path().join("free.tif"), dir.path().join("capped.tif"));
        let (free_path, capped_path) = (free.to_str().unwrap().to_string(), capped.to_str().unwrap().to_string());
        crate::par::alone_on(4, 120, move || {
            LazyRaster::open(&src).unwrap().write(&free_path, &options).unwrap();
            let written = {
                let _limit = crate::vsi::tests::RssLimit::set(64 << 20);
                LazyRaster::open(&src).unwrap().write(&capped_path, &options)
            };
            written.unwrap();
            assert_eq!(std::fs::read(&free_path).unwrap(), std::fs::read(&capped_path).unwrap());
            assert!(crate::open_raster_lazy(&capped_path).unwrap().overviews().len() >= 2, "the overviews are copied");
            true
        });
    }

    fn typed_nodata_grid(width: usize, height: usize) -> crate::ops::Grid {
        crate::ops::Grid { width, height, geo_transform: [0., 1., 0., 4., 0., -1.] }
    }

    fn typed_nodata_raster(width: usize, height: usize, bands: usize, dt: DataType, nodata: Option<f64>, fill: f64) -> RasterDataset {
        let srs = crate::crs::SpatialRef::default();
        crate::ops::build_raster(
            typed_nodata_grid(width, height),
            vec![vec![fill; width * height]; bands],
            dt,
            nodata,
            &srs,
            crate::ops::convert_value,
        )
        .unwrap()
    }

    #[test]
    fn band_nodata_for_type_rounds_float32_to_the_value_its_pixels_hold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("float32.tif");
        let ds = typed_nodata_raster(4, 4, 1, DataType::F32, Some(-9999.9), -9999.9);
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let held = f64::from(-9999.9_f32);
        assert_eq!(r.band_nodata(1), Some(-9999.9));
        assert_eq!(r.band_nodata_for_type(1, None), Some(held));
        assert_eq!(r.band_nodata_f32(1, None), Some(-9999.9_f32));
        assert_eq!(r.level_band_nodata_for_type(&[1, 2], None), vec![Some(held), None]);
        assert_eq!((r.band_nodata_for_type(0, None), r.band_nodata_for_type(2, None)), (None, None));
        let pixels = r.read_window(Window::full(4, 4), &WindowOptions::default()).unwrap().raster.data.to_f64_vec();
        assert!(pixels.iter().all(|&v| v == held), "the pixels hold the rounded value");
    }

    /// terrio's writer keeps a Float32 nodata beyond the Float32 range in the `.aux.xml` (PAM), so
    /// the declaration is kept.
    #[test]
    fn band_nodata_for_type_is_none_for_a_written_float32_nodata_beyond_float32() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beyond.tif");
        let ds = typed_nodata_raster(2, 1, 1, DataType::F32, Some(1e39), 1.);
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        let r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(r.band_nodata(1), Some(1e39), "the declaration is kept");
        assert_eq!(r.band_nodata_for_type(1, None), None, "not the infinity it would round to");
        assert_eq!(r.level_band_nodata_for_type(&[1], None), vec![None]);
        assert_eq!(r.band_nodata_f32(1, None), None);
    }

    /// A one-row, two-pixel float TIFF of `bits`-bit samples `pixels` (little-endian bytes) with a
    /// `GDAL_NODATA` tag `nodata` and no `.aux.xml`.
    fn float_tiff_with_nodata_tag(bits: u32, pixels: &[u8], nodata: &str) -> LazyRaster {
        let nodata = format!("{nodata}\0");
        // (tag, type, count, value); 273 and 42113 point past the IFD.
        let tags: [(u16, u16, u32, u32); 11] = [
            (256, 3, 1, 2),
            (257, 3, 1, 1),
            (258, 3, 1, bits),
            (259, 3, 1, 1),
            (262, 3, 1, 1),
            (273, 4, 1, 0),
            (277, 3, 1, 1),
            (278, 3, 1, 1),
            (279, 4, 1, pixels.len() as u32),
            (339, 3, 1, 3),
            (42113, 2, nodata.len() as u32, 0),
        ];
        let data_offset = 8 + 2 + tags.len() as u32 * 12 + 4;
        let mut b = b"II*\0".to_vec();
        b.extend(8u32.to_le_bytes());
        b.extend((tags.len() as u16).to_le_bytes());
        for (tag, typ, count, value) in tags {
            b.extend(tag.to_le_bytes());
            b.extend(typ.to_le_bytes());
            b.extend(count.to_le_bytes());
            let value = match tag {
                273 => data_offset,
                42113 => data_offset + pixels.len() as u32,
                _ => value,
            };
            b.extend(value.to_le_bytes());
        }
        b.extend(0u32.to_le_bytes());
        b.extend(pixels);
        b.extend(nodata.as_bytes());
        LazyRaster::from_tiff_bytes(b).unwrap().unwrap()
    }

    /// A Float16 band, read as Float32, holds its nodata rounded to Float16: `-9999.9` is `-10000`.
    #[test]
    fn band_nodata_for_type_rounds_float16_to_the_value_its_pixels_hold() {
        let held = half::f16::from_f64(-9999.9);
        assert_eq!(held.to_f64(), -10000.);
        let pixels: Vec<u8> = [held, half::f16::from_f32(1.)].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut r = float_tiff_with_nodata_tag(16, &pixels, "-9999.9");
        assert_eq!((r.data_type(), r.sample_bits()), (DataType::F32, Some(16)));
        assert_eq!(r.band_nodata(1), Some(-9999.9));
        assert_eq!(r.band_nodata_for_type(1, None), Some(-10000.));
        assert_eq!(r.band_nodata_f32(1, None), Some(-10000.));
        let pixels = r.read_window(Window::full(2, 1), &WindowOptions::default()).unwrap().raster.data.to_f64_vec();
        assert_eq!(pixels[0], -10000., "the pixel holds the Float16 value");
    }

    /// A native Float32 `GDAL_NODATA` tag beyond the Float32 range, without a PAM override, is read
    /// as the infinity it rounds to when the file is opened (`geotiff.rs` rounds the tag), and stays that
    /// infinity: the declaration is not kept.
    #[test]
    fn a_native_float32_tag_beyond_float32_is_read_as_an_infinity() {
        let pixels: Vec<u8> = [f32::INFINITY, 1.].iter().flat_map(|v| v.to_le_bytes()).collect();
        let r = float_tiff_with_nodata_tag(32, &pixels, "1e39");
        assert_eq!(r.band_nodata(1), Some(f64::INFINITY));
        assert_eq!(r.band_nodata_for_type(1, None), Some(f64::INFINITY));
        assert_eq!(r.band_nodata_f32(1, None), Some(f32::INFINITY));
    }

    #[test]
    fn band_nodata_for_type_rounds_an_overviews_float32_nodata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("float32_overviews.tif");
        let ds = typed_nodata_raster(32, 32, 1, DataType::F32, Some(-9999.9), -9999.9);
        let options = crate::RasterWriteOptions { tile_size: Some(16), overviews: vec![2], ..Default::default() };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let (held, (w, h)) = (f64::from(-9999.9_f32), r.overviews()[0]);
        assert_eq!(r.band_nodata_for_type(1, Some(0)), Some(held), "an overview's nodata as its samples hold it");
        assert_eq!(r.level_band_nodata_for_type(&[1], Some(0)), vec![Some(held)]);
        assert_eq!(r.band_nodata_f32(1, Some(0)), Some(-9999.9_f32));
        let pixels =
            r.read_window(Window::full(w, h), &WindowOptions { bands: vec![], overview: Some(0) }).unwrap().raster.data.to_f64_vec();
        assert!(pixels.iter().all(|&v| v == held), "the overview's pixels hold the rounded value");
    }

    #[test]
    fn band_nodata_for_type_keeps_only_integers_an_integer_band_holds() {
        let mut ints = typed_nodata_raster(2, 1, 3, DataType::I16, None, 1.);
        ints.band_nodata = vec![Some(-9999.), Some(1.5), Some(40000.)];
        let r = LazyRaster::from(ints);
        assert_eq!(r.level_band_nodata_for_type(&[1, 2, 3], None), vec![Some(-9999.), None, None]);
        assert_eq!(r.band_nodata_f32(1, None), None, "an Int16 band's nodata is not given as f32");

        let mut wide = typed_nodata_raster(2, 1, 1, DataType::I32, None, 1.);
        wide.band_nodata = vec![Some(16_777_217.)];
        let r = LazyRaster::from(wide);
        assert_eq!(r.band_nodata_for_type(1, None), Some(16_777_217.));
        assert_eq!(r.band_nodata_f32(1, None), None, "an f32 would hold 16777216");
    }

    /// 64-bit tags at the type's maximum, whose `f64` rounds past the type's range. terrio's writer
    /// cannot write these values (it takes an `f64`), so it writes integers of the same length and
    /// the test swaps the `GDAL_NODATA` text in place. This depends on the writer printing 64-bit
    /// nodata as plain integers (`format_nodata_for`); the asserts below fail if it stops.
    #[test]
    fn band_nodata_for_type_holds_64_bit_tags_at_the_types_maximum() {
        let dir = tempfile::tempdir().unwrap();
        for (dt, written, max, max_f64) in [
            (DataType::U64, 10_000_000_000_000_000_000_f64, "18446744073709551615", 18_446_744_073_709_551_616.0),
            (DataType::I64, 1_000_000_000_000_000_000_f64, "9223372036854775807", 9_223_372_036_854_775_808.0),
        ] {
            let path = dir.path().join(format!("{dt:?}.tif"));
            let mut ds = typed_nodata_raster(2, 1, 1, dt, Some(written), 1.);
            // The type's maximum, then the next integer down, whose `f64` is the same as the maximum's.
            ds.raster.data = match dt {
                DataType::U64 => crate::raster::RasterData::U64(vec![u64::MAX, u64::MAX - 1]),
                _ => crate::raster::RasterData::I64(vec![i64::MAX, i64::MAX - 1]),
            };
            crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
            let (mut bytes, text) = (std::fs::read(&path).unwrap(), format!("{}\0", written as u64));
            assert_eq!(text.len(), max.len() + 1);
            let at: Vec<usize> = bytes.windows(text.len()).enumerate().filter(|(_, w)| *w == text.as_bytes()).map(|(i, _)| i).collect();
            assert_eq!(at.len(), 1, "{dt:?}: one GDAL_NODATA tag");
            bytes[at[0]..at[0] + max.len()].copy_from_slice(max.as_bytes());
            std::fs::write(&path, bytes).unwrap();
            let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
            assert_eq!(r.band_integer_nodata(1, None), Some(max.parse::<i128>().unwrap()), "{dt:?}: the patched tag is read");
            assert_eq!(r.band_nodata_for_type(1, None), Some(max_f64), "{dt:?}: the type holds its maximum");
            assert_eq!(r.level_band_nodata_for_type(&[1], None), vec![Some(max_f64)]);
            let mut alias = r.shared();
            for handle in [&r, &alias] {
                assert_eq!(handle.band_nodata_for_type(1, None), Some(max_f64), "{dt:?}: shared handles keep the exact tag");
                assert_eq!(handle.level_band_nodata_for_type(&[1], None), vec![Some(max_f64)]);
            }
            // Masking by nodata through either handle: only the pixel at the maximum is invalid.
            for handle in [&mut r, &mut alias] {
                let values = handle.read_window_f32(Window::full(2, 1), &Default::default()).unwrap();
                assert!(values[0].is_nan() && !values[1].is_nan(), "{dt:?}: {values:?}");
            }
        }
    }

    #[test]
    fn nodata_for_data_type_checks_each_types_range() {
        assert_eq!(nodata_for_data_type(-3.402_823_5e38, DataType::F32), Some(f64::from(f32::MIN)));
        assert_eq!(nodata_for_data_type(1e39, DataType::F32), None, "beyond Float32: no sample holds it");
        assert_eq!(nodata_for_data_type(-1e39, DataType::F32), None);
        assert_eq!(nodata_for_data_type(f64::INFINITY, DataType::F32), Some(f64::INFINITY));
        assert!(nodata_for_data_type(f64::NAN, DataType::F32).is_some_and(f64::is_nan));
        assert_eq!(nodata_for_data_type(-9999.9, DataType::F64), Some(-9999.9));
        assert_eq!(nodata_for_data_type(255., DataType::U8), Some(255.));
        assert_eq!(nodata_for_data_type(256., DataType::U8), None);
        assert_eq!(nodata_for_data_type(-1., DataType::U32), None);
        assert_eq!(nodata_for_data_type(f64::NAN, DataType::I32), None);
        assert_eq!(nodata_for_data_type(18_446_744_073_709_551_616.0, DataType::U64), None);
        assert_eq!(nodata_for_data_type(-9_223_372_036_854_775_808.0, DataType::I64), Some(-9_223_372_036_854_775_808.0));
    }

    #[test]
    fn shared_keeps_whole_write_reads_whole_once_not_strips() {
        struct RecordingWholeSource {
            windows: Arc<Mutex<Vec<Window>>>,
            keeps_whole: bool,
        }
        impl WindowSource for RecordingWholeSource {
            fn overviews(&self) -> Vec<(usize, usize)> {
                Vec::new()
            }
            fn input_paths(&self) -> Result<Vec<String>> {
                Ok(vec!["/virtual/source.nc".into()])
            }
            fn keeps_whole_write(&self) -> bool {
                self.keeps_whole
            }
            fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
                assert_eq!(level, 0);
                self.windows.lock().unwrap().push(window);
                let n = window.width * window.height * bands.len();
                Ok(RasterData::U8(vec![7u8; n]))
            }
        }
        // Zoom-1 Web Mercator grid (512 x 512 = 2x2 tiles = two 256-row tile strips).
        let cols = 512;
        let rows = 512;
        let half = 20_037_508.342_789_244_f64;
        let res = (2.0 * half) / (cols as f64);
        let make_header = || {
            let cfg = crate::RasterConfig {
                cols,
                rows,
                bands: 1,
                data_type: DataType::U8,
                x_min: -half,
                y_min: -half,
                cell_size: res,
                crs: crate::raster::CrsInfo::from_epsg(3857),
                ..Default::default()
            };
            RasterDataset::new(crate::Raster::from_data_native(cfg, RasterData::U8(vec![0u8; cols * rows])).unwrap(), false)
        };
        let windows = Arc::new(Mutex::new(Vec::new()));
        let mut lazy =
            LazyRaster::from_source(make_header(), Box::new(RecordingWholeSource { windows: windows.clone(), keeps_whole: true }));
        let mut alias = lazy.shared();
        let dir = tempfile::tempdir().unwrap();
        let out_tif = dir.path().join("shared_whole.tif");
        let out_pmtiles = dir.path().join("shared_whole.pmtiles");
        assert!(!alias.can_stream_tile_archive(out_pmtiles.to_str().unwrap(), &crate::RasterWriteOptions::default()));
        alias.write(out_tif.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
        assert_eq!(
            windows.lock().unwrap().clone(),
            vec![Window::full(cols, rows)],
            "shared keeps_whole_write source must read whole once, not strips"
        );

        #[cfg(all(feature = "tiles", not(target_family = "wasm")))]
        {
            let tile_opts = crate::RasterWriteOptions {
                driver: Some(RasterDriver::PMTiles),
                creation_options: vec![("MINZOOM".into(), "1".into()), ("MAXZOOM".into(), "1".into())],
                ..Default::default()
            };
            // Control: an aligned streamable source (keeps_whole_write = false) reads multiple
            // tile rows from the source decoder.
            let streamed_windows = Arc::new(Mutex::new(Vec::new()));
            let mut streamed = LazyRaster::from_source(
                make_header(),
                Box::new(RecordingWholeSource { windows: streamed_windows.clone(), keeps_whole: false }),
            );
            let control_pmtiles = dir.path().join("control_streamed.pmtiles");
            assert!(streamed.can_stream_tile_archive(control_pmtiles.to_str().unwrap(), &tile_opts));
            streamed.write(control_pmtiles.to_str().unwrap(), &tile_opts).unwrap();
            assert!(
                streamed_windows.lock().unwrap().len() > 1,
                "aligned zoom-1 grid should stream multiple tile rows when keeps_whole_write is false"
            );

            // Opted-out source (keeps_whole_write = true) materializes once with a single full
            // read instead of issuing per-tile-row reads to the original decoder.
            windows.lock().unwrap().clear();
            alias.write(out_pmtiles.to_str().unwrap(), &tile_opts).unwrap();
            assert_eq!(
                windows.lock().unwrap().clone(),
                vec![Window::full(cols, rows)],
                "aligned tile-archive export of an opted-out source must perform exactly one full read"
            );
        }
    }
}
