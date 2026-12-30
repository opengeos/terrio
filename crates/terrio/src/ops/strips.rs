//! Outputs written a strip of rows at a time, so that operations reading their input by windows
//! never hold the output whole when it is a GeoTIFF or a COG: [`StripWriter`] writes GeoTIFF
//! strips as they come (with [`GeoTiffWriter`], on another thread), compresses those of COGs as
//! they come (with [`CogWriter`]), and gathers those of other formats to write them at the end.

use crate::drivers::gtiff_update::{Staged, persist_with_sidecar, stage_existing};
use crate::drivers::gtiff_write::{CogWriter, TiffOptions};
use crate::formats::RasterDriver;
use crate::raster::RasterData;
use crate::vsi::RemoteFile;
use crate::{Error, GeoTiffWriter, RasterDataset, RasterWriteOptions, Result};

/// About this many bytes of values per strip: a few strips are in flight at once (read ahead,
/// computed, compressed).
const STRIP_BYTES: usize = 64 << 20;

/// The rows of the strips a raster of `width` pixels and `bands` bands of `value_size` bytes is
/// processed in: about 64 MB of values (a sixteenth of the memory the process can use when that
/// is less, at least 1 MB), a multiple of `block` rows (the input's blocks, read whole), at least
/// one block.
pub(crate) fn strip_rows(width: usize, bands: usize, value_size: usize, block: Option<usize>) -> usize {
    rows_of(strip_bytes(crate::usable_memory()), width, bands, value_size, block)
}

/// [`strip_rows`] for a raster read from a GeoTIFF's blocks of `block_width` pixels: when a strip
/// would hold a single block (a 32768-pixel-wide image in strips of 1024 rows), it is decoded on
/// one thread while the others wait for it, so a strip is made of two blocks (up to twice the usual
/// bytes) and a read decodes both at once. A process whose memory limit is under 3 GiB for 64 MiB
/// blocks keeps [`strip_rows`] (the doubled strips in flight must fit an eighth of it;
/// [`strips_in_turn`] reads below 1 GiB in turn), as does WebAssembly, which decodes on one thread.
/// `block_width` is `None` for any other source and for a COG output: their strips hold about 32 MB,
/// half of [`strip_rows`].
pub(crate) fn strip_rows_of_blocks(
    width: usize,
    bands: usize,
    value_size: usize,
    block: Option<usize>,
    block_width: Option<usize>,
) -> usize {
    strip_rows_of_blocks_within(crate::usable_memory(), width, bands, value_size, block, block_width)
}

fn strip_rows_of_blocks_within(
    usable: Option<u64>,
    width: usize,
    bands: usize,
    value_size: usize,
    block: Option<usize>,
    block_width: Option<usize>,
) -> usize {
    // Without a block width, half the usual bytes: a copy of tiles or Zarr chunks takes about the
    // same time with half the pixels in flight.
    let bytes = if block_width.is_some() { strip_bytes(usable) } else { strip_bytes(usable).min(STRIP_BYTES / 2) };
    let rows = rows_of(bytes, width, bands, value_size, block);
    let row = width.saturating_mul(bands.max(1)).saturating_mul(value_size);
    match block.zip(block_width) {
        // About 3 strips are in flight (read, queued, written), twice as big once doubled: they
        // must fit an eighth of the memory a limit leaves. WebAssembly has no threads to decode with.
        Some((h, bw))
            if rows == h
                && width.div_ceil(bw.max(1)) < 2
                && h.saturating_mul(row) <= strip_bytes(usable)
                && usable.is_none_or(|m| (6 * h as u64).saturating_mul(row as u64) <= m / 8)
                && !cfg!(target_family = "wasm") =>
        {
            2 * h
        }
        _ => rows,
    }
}

/// The bytes of values per strip when the process can use `usable` bytes: several strips are in
/// flight at once, so a process under a memory limit (a cgroup's) takes smaller ones.
fn strip_bytes(usable: Option<u64>) -> usize {
    usable.map_or(STRIP_BYTES, |m| usize::try_from(m / 16).unwrap_or(usize::MAX).clamp(1 << 20, STRIP_BYTES))
}

/// About this many bytes of values per strip read by [`read_ahead`], which holds several.
const SMALL_STRIP_BYTES: usize = 8 << 20;

/// The rows of the strips [`read_ahead`] reads: as [`strip_rows`], for about 8 MB of values (a
/// row of blocks when a row of blocks is larger).
pub(crate) fn small_strip_rows(width: usize, bands: usize, value_size: usize, block: Option<usize>) -> usize {
    rows_of(SMALL_STRIP_BYTES, width, bands, value_size, block)
}

/// The bytes a thread takes while it decodes or compresses (a decoded block, the encoder's scratch
/// and its chunks' buffers): about 3.5 MiB measured on 512-pixel DEFLATE tiles, 4 MiB counted.
const THREAD_BYTES: usize = 4 << 20;

/// The most threads a COG write uses when the process can use `usable` bytes: those whose
/// buffers ([`THREAD_BYTES`] each) take an eighth of it, at least 2. `None` when that is no limit
/// on a pool of `pool` threads.
pub(crate) fn memory_threads(usable: Option<u64>, pool: usize) -> Option<usize> {
    let threads = usize::try_from(usable? / 8).unwrap_or(usize::MAX) / THREAD_BYTES;
    Some(threads.max(2)).filter(|&t| t < pool)
}

/// Runs `write`, a COG write, on the threads [`memory_threads`] allows the process (all the pool's
/// when memory is no limit).
pub(crate) fn with_memory_threads<R>(write: impl FnOnce() -> R) -> R {
    match memory_threads(crate::usable_memory(), crate::par::pool_threads()) {
        Some(threads) => crate::par::with_thread_limit(threads, write),
        None => write(),
    }
}

/// Whether a process that can use `usable` bytes reads its strips one at a time, each handed to
/// the writer's thread without another read ahead or queued behind it: strips are then a sixteenth
/// of the memory it can use or less ([`strip_bytes`]), too many in flight.
pub(crate) fn strips_in_turn(usable: Option<u64>) -> bool {
    usable.is_some_and(|m| strip_bytes(Some(m)) < STRIP_BYTES)
}

/// At most this many bytes of values in a row of the input's blocks that strips are aligned to: a
/// taller row of blocks (4096-row blocks of a wide raster) is read in strips of about the usual
/// size, decoding again the blocks a strip edge splits, rather than a whole row of blocks at a time.
const MAX_ALIGNED_STRIP_BYTES: usize = 2 << 30;

/// The block height `block` strips of a raster of `width` pixels and `bands` bands of `value_size`
/// bytes are aligned to, when a row of such blocks holds at most 2 GB of values; `None` otherwise.
pub(crate) fn bounded_alignment(width: usize, bands: usize, value_size: usize, block: Option<usize>) -> Option<usize> {
    let row = width.saturating_mul(bands.max(1)).saturating_mul(value_size);
    block.filter(|&h| h.saturating_mul(row) <= MAX_ALIGNED_STRIP_BYTES)
}

fn rows_of(bytes: usize, width: usize, bands: usize, value_size: usize, block: Option<usize>) -> usize {
    let row = width.saturating_mul(bands.max(1)).saturating_mul(value_size).max(1);
    let block = block.unwrap_or(1).max(1);
    (bytes / row / block).max(1) * block
}

/// Whether writing `output` would overwrite one of `inputs` (the same file, under any name, and on
/// Unix or Windows a hard link to it): those inputs are read whole before the output is written. Callers
/// that would otherwise stream them refuse a memory budget or take none, so a large input is held
/// in full.
pub(crate) fn overwrites(output: &str, inputs: &[String]) -> bool {
    let output_path = std::path::Path::new(output);
    let out = std::fs::canonicalize(output_path).or_else(|error| {
        let Some(parent) = output_path.parent() else { return Err(error) };
        let Some(name) = output_path.file_name() else { return Err(error) };
        let parent = if parent.as_os_str().is_empty() { std::path::Path::new(".") } else { parent };
        std::fs::canonicalize(parent).map(|parent| parent.join(name))
    });
    let Ok(out) = out else { return false };
    inputs.iter().any(|p| {
        // The file that a subdataset is in.
        let p = super::vrt::subdataset_parts(p).ok().flatten().map_or(p.as_str(), |(_, file, _)| file);
        super::same_file(output_path, p) || std::fs::canonicalize(p).is_ok_and(|p| p == out || (p.is_dir() && out.starts_with(&p)))
    })
}

/// The overviews of a source that a COG written by [`StripWriter`] copies, as GDAL's COG driver
/// copies a source's (`OVERVIEWS=AUTO`), instead of computing its own: their sizes, from the
/// largest, and the `RESAMPLING` they carry, which the COG records. Their rows are given to
/// [`StripWriter::write_level`].
#[derive(Debug, Clone)]
pub(crate) struct OverviewCopy {
    pub sizes: Vec<(usize, usize)>,
    pub resampling: Option<String>,
    /// The file the overviews and their masks are copied from by a write of the raster read whole
    /// (`@COPY_SRC_OVERVIEWS`), when their masks cannot be copied in rows: the source has a mask
    /// but its overviews do not all have one, so GDAL generates the mask pyramid from the whole
    /// mask. [`StripWriter`] does not write these.
    pub whole_source: Option<String>,
}

impl OverviewCopy {
    /// `options` for the COG that copies these overviews: `OVERVIEWS=AUTO`, whichever of it and
    /// `FORCE_USE_EXISTING` was asked, since the overviews are there to copy.
    pub fn options(&self, options: &RasterWriteOptions) -> RasterWriteOptions {
        let mut options = options.clone();
        options.creation_options.push(("OVERVIEWS".into(), "AUTO".into()));
        options
    }
}

/// An output raster written a strip of rows at a time, from the top. A GeoTIFF dropped before
/// [`StripWriter::finish`] (an operation failing midway) is removed, unless a file was already
/// there: the strips then go to a temporary file beside it, renamed over it by `finish`, so that a
/// failure leaves the old file and its `.aux.xml` as they were (see [`stage_existing`]). Those of a
/// GeoTIFF for an object store go to a temporary file too, which `finish` sends.
pub(crate) struct StripWriter {
    /// `None` once finished.
    inner: Option<Inner>,
    path: String,
    /// The file the strips are written to in place of `path`, when a file is there.
    staged: Option<Staged>,
    /// The file the strips are written to in place of `path`, when it is in an object store.
    remote: Option<RemoteFile>,
    rows: usize,
    bands: usize,
    width: usize,
    nodata_pam: Option<Vec<Option<f64>>>,
    integer_nodata_pam: Option<Vec<Option<i128>>>,
    band_metadata_pam: Option<Vec<crate::BandMetadata>>,
    band1_color_table_pam: Option<Vec<[u8; 4]>>,
    source_mask: bool,
    /// Whether a local file already existed at `path` before this writer created its output.
    existed: bool,
    /// Keep an existing `{path}.msk` sidecar (for example, when it is one of the inputs).
    keep_mask_sidecar: bool,
    /// The thread cap of a COG written under a memory limit, restored when the writer is dropped.
    _threads: Option<crate::par::ScopedLimitGuard>,
}

enum Inner {
    /// Strips compressed and written on another thread, while the next are computed.
    #[cfg(not(target_family = "wasm"))]
    Thread { tx: std::sync::mpsc::SyncSender<Strip>, handle: Option<std::thread::JoinHandle<ThreadOutput>> },
    #[cfg(target_family = "wasm")]
    Tiff(Tiff),
    /// The output gathered whole, written at the end.
    Whole { ds: Box<RasterDataset>, options: Box<RasterWriteOptions>, done: usize },
}

/// Rows given to the writer thread: of the full resolution (level 0) or of a copied overview, their
/// number and their mask.
#[cfg(not(target_family = "wasm"))]
type Strip = (usize, RasterData, usize, Option<Vec<u8>>);

#[cfg(not(target_family = "wasm"))]
struct ThreadOutput {
    result: Result<()>,
    warnings: Vec<String>,
}

/// Join before reporting worker diagnostics, including failed or abandoned writes.
#[cfg(not(target_family = "wasm"))]
fn join_writer(handle: Option<std::thread::JoinHandle<ThreadOutput>>) -> Result<()> {
    let Some(Ok(output)) = handle.map(|h| h.join()) else {
        return Err(Error::InvalidData("the GeoTIFF writer stopped".into()));
    };
    for warning in output.warnings {
        crate::warnings::warn(warning);
    }
    output.result
}

impl StripWriter {
    /// Prepares to write a raster described by `header` (its data is not read) to `path`.
    pub fn create(header: &RasterDataset, path: &str, options: &RasterWriteOptions) -> Result<Self> {
        Self::create_masked(header, path, options, false)
    }

    /// A source mask is supplied with each strip instead of held in `options.mask`.
    pub fn create_masked(header: &RasterDataset, path: &str, options: &RasterWriteOptions, source_mask: bool) -> Result<Self> {
        // A COG computes its overviews and compresses its tiles on the pool while the caller computes
        // the next strip: a strip queued behind it would only hold memory.
        let cog = options.driver.or_else(|| RasterDriver::for_extension(path)) == Some(RasterDriver::Cog);
        Self::create_copying(header, path, options, source_mask, None, usize::from(!cog))
    }

    /// [`StripWriter::create_masked`], for a COG that copies the overviews `copy` describes
    /// (their rows are given to [`StripWriter::write_level`]). Refused when the output is not a COG
    /// terrio's writer streams. `queued`: the strips given that wait for the writer's thread while
    /// it writes one, 1 for a caller that computes its strips (it goes on to the next while the
    /// thread compresses the last), 0 for one that only reads them (a copy), which then holds one
    /// strip less.
    pub fn create_copying(
        header: &RasterDataset,
        path: &str,
        options: &RasterWriteOptions,
        source_mask: bool,
        copy: Option<&OverviewCopy>,
        queued: usize,
    ) -> Result<Self> {
        Self::create_copying_with_reader_extra(header, path, options, source_mask, copy, queued, 0)
    }

    /// [`StripWriter::create_copying`], also reporting `reader_extra_elem` extra bytes per output
    /// sample held by the caller's reader while converting or scaling the next strip. No strip is `queued`
    /// when the memory limit asks for strips in turn.
    pub(crate) fn create_copying_with_reader_extra(
        header: &RasterDataset,
        path: &str,
        options: &RasterWriteOptions,
        source_mask: bool,
        copy: Option<&OverviewCopy>,
        queued: usize,
        reader_extra_elem: usize,
    ) -> Result<Self> {
        // Under a memory limit none wait for the writer's thread, as [`strips_in_turn`] reads them.
        let queued = if strips_in_turn(crate::usable_memory()) { 0 } else { queued };
        let derived = crate::dataset::color_options(header, path, options);
        let options = derived.as_ref().unwrap_or(options);
        let mut inherited = options.inherited_from(header, options.driver.or_else(|| RasterDriver::for_extension(path)));
        if source_mask {
            inherited.mask = Some(Vec::new());
        }
        let options = &inherited;
        let r = &header.raster;
        let (rows, bands, width) = (r.rows, r.bands, r.cols);
        // The band nodata `finish` writes to the `.aux.xml`, which `SPARSE_OK` is checked against
        // when the writer is created.
        let mut aux = std::ffi::OsString::from(path);
        aux.push(".aux.xml");
        let aux_exists = crate::memfs::exists(std::path::Path::new(&aux));
        let existed = crate::vsi::Node::writable_prefix(path).is_none() && std::path::Path::new(path).exists();
        let needs_pam = crate::dataset::needs_nodata_pam(header);
        // The sidecar of a file this write replaces is not kept (GDAL deletes it): one is written
        // only when the new file needs it. `SPARSE_OK` is checked against the band nodata a sidecar
        // would hold, never against the old file's.
        let pam = needs_pam || (aux_exists && !existed);
        let nodata_pam: Option<Vec<Option<f64>>> = pam.then(|| (1..=bands).map(|b| header.band_nodata(b)).collect());
        let integer_nodata_pam: Option<Vec<Option<i128>>> = pam.then(|| (1..=bands).map(|b| header.band_integer_nodata(b)).collect());
        let sparse_check: Option<Vec<Option<f64>>> =
            (needs_pam || aux_exists).then(|| (1..=bands).map(|b| header.band_nodata(b)).collect());
        let has_categories = options.band_metadata.iter().any(|b| !b.categories.is_empty());
        let band1_color_table_pam = crate::dataset::tiff_pam_band1_color_table(header, options).map(<[[u8; 4]]>::to_vec);
        let band_metadata_pam = (pam || has_categories || band1_color_table_pam.is_some()).then(|| options.band_metadata.clone());
        if band_metadata_pam.is_some()
            && matches!(options.driver.or_else(|| RasterDriver::for_extension(path)), Some(RasterDriver::GTiff | RasterDriver::Cog))
        {
            crate::dataset::refuse_remote_sidecar(path)?;
        }
        let keep_mask_sidecar = options.keep_mask_sidecar;
        let (mut tiff, staged, remote) = match Tiff::create(header, path, options, source_mask, sparse_check.as_deref(), copy)? {
            Some((tiff, staged, remote)) => (Some(tiff), staged, remote),
            None => (None, None, None),
        };
        // The caller reads the next strip while the writer's thread makes the call for this one.
        if let Some(Tiff::Cog(w)) = &mut tiff {
            w.reads_ahead(reader_extra_elem);
        }
        if tiff.is_none() && copy.is_some() {
            return Err(Error::Unsupported("copied overviews are written by the COG writer terrio streams".into()));
        }
        if let Some(tiff) = tiff {
            // A COG compresses (and its caller reads) with a thread's buffers each: under a memory
            // limit, on as many threads as the limit holds until the writer is finished or dropped
            // (the file is the same, written more slowly).
            let threads = matches!(tiff, Tiff::Cog(_))
                .then(|| memory_threads(crate::usable_memory(), crate::par::pool_threads()))
                .flatten()
                .map(crate::par::ScopedLimitGuard::enter);
            let inner = {
                #[cfg(not(target_family = "wasm"))]
                {
                    let mut w = tiff;
                    let (tx, rx) = std::sync::mpsc::sync_channel::<Strip>(queued);
                    // The caller's scoped thread limit is thread-local: the writer's thread takes it too.
                    let limit = crate::par::scoped_thread_limit();
                    let handle = std::thread::spawn(move || {
                        let write = || {
                            for (level, data, n, mask) in rx {
                                // [`StripWriter::settle`] gives none.
                                if n > 0 {
                                    w.write_rows(level, data, n, mask)?;
                                }
                            }
                            w.finish()
                        };
                        let result = match limit {
                            Some(limit) => crate::par::with_thread_limit(limit, write),
                            None => write(),
                        };
                        ThreadOutput { result, warnings: crate::warnings::take() }
                    });
                    Inner::Thread { tx, handle: Some(handle) }
                }
                // Written as they come, on the caller's thread: nothing is queued.
                #[cfg(target_family = "wasm")]
                {
                    let _ = queued;
                    Inner::Tiff(tiff)
                }
            };
            return Ok(Self {
                inner: Some(inner),
                path: path.to_string(),
                staged,
                remote,
                rows,
                bands,
                width,
                nodata_pam,
                integer_nodata_pam,
                band_metadata_pam,
                band1_color_table_pam,
                source_mask,
                existed,
                keep_mask_sidecar,
                _threads: threads,
            });
        }
        let mut ds = header.clone();
        // The whole output, held until it is written: refused when the process cannot hold it.
        crate::dataset::fallible::check_raster_buffer("the output gathered whole", width, rows, bands, r.data_type)?;
        ds.raster.data = RasterData::new_filled(r.data_type, width * rows * bands, 0.0);
        Ok(Self {
            inner: Some(Inner::Whole { ds: Box::new(ds), options: Box::new(options.clone()), done: 0 }),
            path: path.to_string(),
            staged: None,
            remote: None,
            rows,
            bands,
            width,
            nodata_pam: None,
            integer_nodata_pam: None,
            band_metadata_pam: None,
            band1_color_table_pam: None,
            source_mask,
            existed,
            keep_mask_sidecar,
            _threads: None,
        })
    }

    /// Creates an in-memory strip collector for `header` without opening any output file.
    pub(crate) fn in_memory(header: &RasterDataset) -> Result<Self> {
        let r = &header.raster;
        let (width, rows, bands) = (r.cols, r.rows, r.bands);
        let mut ds = header.clone();
        crate::dataset::fallible::check_raster_buffer("the output gathered whole", width, rows, bands, r.data_type)?;
        ds.raster.data = RasterData::new_filled(r.data_type, width * rows * bands, 0.0);
        Ok(Self {
            inner: Some(Inner::Whole { ds: Box::new(ds), options: Box::default(), done: 0 }),
            path: String::new(),
            staged: None,
            remote: None,
            rows,
            bands,
            width,
            nodata_pam: None,
            integer_nodata_pam: None,
            band_metadata_pam: None,
            band1_color_table_pam: None,
            source_mask: false,
            existed: false,
            keep_mask_sidecar: false,
            _threads: None,
        })
    }

    /// Consumes an in-memory strip collector and returns the populated [`RasterDataset`].
    pub(crate) fn into_dataset(mut self) -> Result<RasterDataset> {
        match self.inner.take() {
            Some(Inner::Whole { ds, done, .. }) => {
                if done != self.rows {
                    return Err(Error::InvalidArgument(format!("{done} rows written of {}", self.rows)));
                }
                Ok(*ds)
            }
            _ => Err(Error::InvalidArgument("strip writer is not in-memory".into())),
        }
    }

    /// Writes the next `rows` rows of every band (`data`: band after band, of the output's type).
    pub fn write(&mut self, data: RasterData, rows: usize) -> Result<()> {
        self.write_masked(data, rows, None)
    }

    pub fn write_masked(&mut self, data: RasterData, rows: usize, mask: Option<Vec<u8>>) -> Result<()> {
        if self.source_mask != mask.is_some() || mask.as_ref().is_some_and(|m| m.len() != self.width * rows) {
            return Err(Error::InvalidArgument("give one source mask value per pixel of the strip".into()));
        }
        self.send(0, data, rows, mask)
    }

    /// Writes the next `rows` rows of every band of the copied overview `level` (1 for the first,
    /// see [`OverviewCopy`]), with their mask when the source has one. The levels are written in
    /// any order, after or between the full resolution's rows, each from its top; the file is
    /// finished once every level is complete.
    pub fn write_level(&mut self, level: usize, data: RasterData, rows: usize, mask: Option<Vec<u8>>) -> Result<()> {
        if level == 0 || self.source_mask != mask.is_some() {
            return Err(Error::InvalidArgument("give the rows of a copied overview and, with a source mask, their mask".into()));
        }
        self.send(level, data, rows, mask)
    }

    /// Waits until the writer's thread is done with the strips given (a COG's may still have rows of tiles being
    /// compressed): for a writer that queues none, whose caller would else read the next strip beside the last.
    pub(crate) fn settle(&mut self) -> Result<()> {
        match self.inner {
            // The thread takes this one, of no rows, once it is done with the last.
            #[cfg(not(target_family = "wasm"))]
            Some(Inner::Thread { .. }) => self.send(0, RasterData::U8(Vec::new()), 0, None),
            _ => Ok(()),
        }
    }

    fn send(&mut self, level: usize, data: RasterData, rows: usize, mask: Option<Vec<u8>>) -> Result<()> {
        let Some(inner) = &mut self.inner else { return Err(Error::InvalidArgument("the raster is written".into())) };
        match inner {
            #[cfg(not(target_family = "wasm"))]
            Inner::Thread { tx, handle } => {
                if tx.send((level, data, rows, mask)).is_ok() {
                    return Ok(());
                }
                // The writer stopped on an error.
                join_writer(handle.take()).and_then(|()| Err(Error::InvalidData("the GeoTIFF writer stopped".into())))
            }
            #[cfg(target_family = "wasm")]
            Inner::Tiff(w) => w.write_rows(level, data, rows, mask),
            Inner::Whole { .. } if level > 0 => {
                Err(Error::Unsupported("copied overviews are written by the COG writer terrio streams".into()))
            }
            Inner::Whole { ds, done, options } => {
                let (w, n) = (self.width, self.width * self.rows);
                if *done + rows > self.rows || data.len() != w * rows * self.bands {
                    return Err(Error::InvalidArgument(format!("{rows} rows past the raster's {}", self.rows)));
                }
                macro_rules! copy {
                    ($($v:ident),*) => {
                        match (&mut ds.raster.data, &data) {
                            $((RasterData::$v(out), RasterData::$v(d)) => {
                                for b in 0..self.bands {
                                    out[b * n + *done * w..b * n + (*done + rows) * w].copy_from_slice(&d[b * w * rows..(b + 1) * w * rows]);
                                }
                            })*
                            _ => return Err(Error::InvalidArgument("the rows are not of the raster's data type".into())),
                        }
                    };
                }
                copy!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
                if let Some(mask) = mask {
                    options.mask.as_mut().expect("source mask initialized").extend(mask);
                }
                *done += rows;
                Ok(())
            }
        }
    }

    /// Finishes the file.
    pub fn finish(mut self) -> Result<()> {
        let Some(inner) = self.inner.take() else { return Ok(()) };
        let in_place = self.staged.is_none() && self.remote.is_none();
        let local = self.remote.is_none();
        let result = match inner {
            #[cfg(not(target_family = "wasm"))]
            Inner::Thread { tx, handle } => {
                drop(tx);
                join_writer(handle)
            }
            #[cfg(target_family = "wasm")]
            Inner::Tiff(w) => w.finish(),
            Inner::Whole { ds, options, done } => {
                if done != self.rows {
                    return Err(Error::InvalidArgument(format!("{done} rows written of {}", self.rows)));
                }
                return crate::write_raster_dataset(&ds, &self.path, &options);
            }
        }
        .and_then(|()| {
            if let Some(remote) = self.remote.take() {
                return remote.send();
            }
            let (nodata, integer_nodata, metadata, table) = (
                self.nodata_pam.as_deref(),
                self.integer_nodata_pam.as_deref(),
                self.band_metadata_pam.as_deref(),
                self.band1_color_table_pam.as_deref(),
            );
            let pam = nodata.is_some() || metadata.is_some();
            let Some(staged) = self.staged.take() else {
                if pam {
                    crate::drivers::common::write_band_pam(
                        std::path::Path::new(&self.path),
                        nodata,
                        integer_nodata,
                        metadata,
                        table,
                        self.existed,
                    )?;
                }
                return Ok(());
            };
            // The sidecar is merged and staged too, so that one that cannot be merged fails the
            // write with the old file and sidecar both kept.
            let xml = if pam {
                let aux = format!("{}.aux.xml", self.path);
                let old = crate::drivers::common::read_pam_bytes(std::path::Path::new(&aux), self.existed)?;
                Some(crate::drivers::common::band_pam_xml(&old, nodata, integer_nodata, metadata, table)?)
            } else {
                None
            };
            persist_with_sidecar(staged, &self.path, xml.as_deref())
        });
        if result.is_err() && in_place {
            remove_incomplete_output(&self.path);
        }
        if result.is_ok() && local && self.existed {
            // A replaced file's sidecar is gone unless the new file wrote its own.
            if !(self.nodata_pam.is_some() || self.band_metadata_pam.is_some()) {
                let _ = std::fs::remove_file(format!("{}.aux.xml", self.path));
            }
            if !self.keep_mask_sidecar {
                crate::dataset::remove_stale_mask(&self.path);
            }
        }
        result
    }
}

impl Drop for StripWriter {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else { return };
        match inner {
            // Nothing written yet.
            Inner::Whole { .. } => return,
            // The writer thread stops (its channel closed) before the file is removed.
            #[cfg(not(target_family = "wasm"))]
            Inner::Thread { tx, handle } => {
                drop(tx);
                let _ = join_writer(handle);
            }
            #[cfg(target_family = "wasm")]
            Inner::Tiff(w) => drop(w),
        }
        // A temporary file is removed with `self.staged` or `self.remote`; the file that was there stays.
        if self.staged.is_none() && self.remote.is_none() {
            remove_incomplete_output(&self.path);
        }
    }
}

fn remove_incomplete_output(path: &str) {
    let _ = std::fs::remove_file(path);
    let mut aux = std::ffi::OsString::from(path);
    aux.push(".aux.xml");
    let _ = std::fs::remove_file(aux);
}

/// A GeoTIFF or COG written as its rows come, by terrio's own writer.
enum Tiff {
    GeoTiff(GeoTiffWriter),
    // Boxed (clippy's `large_enum_variant`): a `CogWriter` takes at least 240 bytes, a
    // `GeoTiffWriter` 16; one box is allocated per file written.
    Cog(Box<CogWriter>),
}

/// A writer, and the temporary file it writes to in place of its output, if any: one beside the file
/// that is there, or one to send to an object store.
type Created = (Tiff, Option<Staged>, Option<RemoteFile>);

impl Tiff {
    /// The writer of `path`, when it is a GeoTIFF or COG terrio's writer streams (without
    /// explicit overview factors, in a compression it encodes); `None` for other outputs. Invalid
    /// options fail here, before any work. `sidecar`: the band nodata written to the `.aux.xml`
    /// once the file is finished, if any.
    fn create(
        header: &RasterDataset,
        path: &str,
        options: &RasterWriteOptions,
        source_mask: bool,
        sidecar: Option<&[Option<f64>]>,
        copy: Option<&OverviewCopy>,
    ) -> Result<Option<Created>> {
        let driver = options.driver.or_else(|| RasterDriver::for_extension(path));
        let cog = driver == Some(RasterDriver::Cog);
        if !(cog || driver == Some(RasterDriver::GTiff))
            || (options.mask.is_some() && !source_mask)
            || !options.overviews.is_empty()
            || !options.overview_data.is_empty()
        {
            return Ok(None);
        }
        // Compressions only wbraster encodes are written whole.
        let Some(mut opts) = TiffOptions::from_dataset(options, cog, header)? else { return Ok(None) };
        // Copying a source's overviews, or area-matched overviews, need the whole raster, as
        // `cog_rows` requires.
        if cog && (opts.source_overviews.is_some() || opts.cog_area_matched.is_some()) {
            return Ok(None);
        }
        let remote = RemoteFile::create(path)?;
        if remote.is_none() {
            crate::dataset::ensure_writable_location(path)?;
        }
        let staged = stage_existing(path)?;
        let temporary = remote.as_ref().map(RemoteFile::path).or_else(|| staged.as_ref().and_then(|s| s.path().to_str()));
        let path = temporary.unwrap_or(path);
        if !cog {
            return Ok(Some((Self::GeoTiff(GeoTiffWriter::create_with_sidecar(path, header, options, sidecar)?), staged, remote)));
        }
        // As `crate::write_raster_dataset` writes it.
        if opts.geo_transform.is_none() {
            opts.geo_transform = header.affine;
        }
        opts.complex = header.complex;
        opts.band_nodata = header.resolved_band_nodata();
        if let Some(copy) = copy {
            opts.copied_levels = copy.sizes.clone();
            opts.copied_resampling = copy.resampling.clone();
        }
        Ok(Some((Self::Cog(Box::new(CogWriter::create(path, &header.raster, &opts)?)), staged, remote)))
    }

    /// Rows of the full resolution (`level` 0) or of a copied overview.
    fn write_rows(&mut self, level: usize, data: RasterData, rows: usize, mask: Option<Vec<u8>>) -> Result<()> {
        match self {
            Self::GeoTiff(w) if level == 0 => w.write_rows(&data, rows, mask.as_deref()),
            Self::GeoTiff(_) => Err(Error::Unsupported("a GeoTIFF has no copied overviews".into())),
            Self::Cog(w) if level > 0 => w.write_level_rows(level, data, rows, mask),
            Self::Cog(w) => match mask {
                Some(mask) => w.write_rows_masked(data, rows, Some(mask)),
                None => w.write_rows(data, rows),
            },
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            Self::GeoTiff(w) => w.finish(),
            Self::Cog(w) => w.finish(),
        }
    }
}

/// Runs `work` on `n` strips in order, `read` reading each: on another thread, a strip ahead of
/// the one worked on (in turn on WebAssembly, and when [`strips_in_turn`]: a process under a
/// memory limit holds a strip less).
pub(crate) fn pipelined<R: Send>(
    n: usize,
    read: impl FnMut(usize) -> Result<R> + Send,
    work: impl FnMut(usize, R) -> Result<()>,
) -> Result<()> {
    pipelined_queueing(n, 1, read, work)
}

/// [`pipelined`], with `queued` strips read that wait between the one worked on and the one being read: 0 for
/// a copy, which is read faster than it is written, and would only hold one more.
pub(crate) fn pipelined_queueing<R: Send>(
    n: usize,
    queued: usize,
    mut read: impl FnMut(usize) -> Result<R> + Send,
    mut work: impl FnMut(usize, R) -> Result<()>,
) -> Result<()> {
    #[cfg(target_family = "wasm")]
    {
        let _ = queued;
        for i in 0..n {
            work(i, read(i)?)?;
        }
        Ok(())
    }
    #[cfg(not(target_family = "wasm"))]
    if strips_in_turn(crate::usable_memory()) {
        for i in 0..n {
            work(i, read(i)?)?;
        }
        Ok(())
    } else {
        pipelined_ahead(n, queued, read, work)
    }
}

#[cfg(not(target_family = "wasm"))]
fn pipelined_ahead<R: Send>(
    n: usize,
    queued: usize,
    mut read: impl FnMut(usize) -> Result<R> + Send,
    mut work: impl FnMut(usize, R) -> Result<()>,
) -> Result<()> {
    std::thread::scope(|s| {
        let (tx, rx) = std::sync::mpsc::sync_channel(queued);
        // A VRT opens its sources as they are read: with the caller's HTTP headers, for one.
        let settings = crate::par::CallerSettings::capture();
        s.spawn(move || {
            for i in 0..n {
                let r = settings.run(|| read(i));
                let failed = r.is_err();
                // The receiver is gone when work failed.
                if tx.send(r).is_err() || failed {
                    return;
                }
            }
        });
        for i in 0..n {
            let r = rx.recv().map_err(|_| Error::InvalidData("the strip reader stopped".into()))??;
            work(i, r)?;
        }
        Ok(())
    })
}

/// How many strips [`read_ahead`] reads at once, ahead of the one worked on.
#[cfg(not(target_family = "wasm"))]
pub(crate) const READ_AHEAD: usize = 4;

/// Runs `work` on `n` strips in order, `read` reading each: up to [`READ_AHEAD`] strips are read
/// at once on other threads, ahead of the one worked on, so that a strip slow to read does not
/// hold up the next ones (in turn on WebAssembly). The caller waits for those threads without
/// running pool work, so natively it should not be a thread of terrio's pool: `read` may need the
/// pool (`par::install` in JPEG XL decoding), and callers waiting on every thread of it would
/// leave it none.
pub(crate) fn read_ahead<R: Send>(
    n: usize,
    read: impl Fn(usize) -> Result<R> + Sync,
    work: impl FnMut(usize, R) -> Result<()>,
) -> Result<()> {
    #[cfg(not(target_family = "wasm"))]
    let ahead = if strips_in_turn(crate::usable_memory()) { 1 } else { READ_AHEAD };
    #[cfg(target_family = "wasm")]
    let ahead = 1;
    read_ahead_by(ahead, n, read, work)
}

/// [`read_ahead`] with at most `ahead` strips read and not yet worked on (at least one): callers
/// running many at once read fewer ahead each, as each strip held ahead is memory.
pub(crate) fn read_ahead_by<R: Send>(
    ahead: usize,
    n: usize,
    read: impl Fn(usize) -> Result<R> + Sync,
    mut work: impl FnMut(usize, R) -> Result<()>,
) -> Result<()> {
    #[cfg(target_family = "wasm")]
    {
        let _ = ahead;
        for i in 0..n {
            work(i, read(i)?)?;
        }
        Ok(())
    }
    #[cfg(not(target_family = "wasm"))]
    {
        use std::collections::BTreeMap;
        use std::sync::{Condvar, Mutex};
        let ahead = ahead.max(1);
        /// The next strip to read, the strips worked on, and whether to stop.
        struct State {
            next: usize,
            done: usize,
            stop: bool,
        }
        let state = Mutex::new(State { next: 0, done: 0, stop: false });
        let turn = Condvar::new();
        /// Stops the readers when dropped: on every exit, a panic in `read` or `work` included,
        /// so that no reader waits for a strip to be worked on that never will be.
        struct Stop<'a>(&'a Mutex<State>, &'a Condvar);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
                self.1.notify_all();
            }
        }
        // As in [`pipelined`].
        let settings = crate::par::CallerSettings::capture();
        std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            for _ in 0..ahead.min(n) {
                let tx = tx.clone();
                let (state, turn, read, settings) = (&state, &turn, &read, &settings);
                s.spawn(move || {
                    let _stop = Stop(state, turn);
                    loop {
                        let i = {
                            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                            // A strip is read only while fewer than `ahead` wait to be worked on.
                            while !st.stop && st.next < n && st.next >= st.done + ahead {
                                st = turn.wait(st).unwrap_or_else(|e| e.into_inner());
                            }
                            if st.stop || st.next >= n {
                                return;
                            }
                            st.next += 1;
                            st.next - 1
                        };
                        let r = settings.run(|| read(i));
                        let failed = r.is_err();
                        // The receiver is gone when work failed.
                        if tx.send((i, r)).is_err() || failed {
                            return;
                        }
                    }
                });
            }
            drop(tx);
            let _stop = Stop(&state, &turn);
            let mut pending = BTreeMap::new();
            (|| {
                for i in 0..n {
                    let r = loop {
                        if let Some(r) = pending.remove(&i) {
                            break r;
                        }
                        let (j, r) = rx.recv().map_err(|_| Error::InvalidData("the strip readers stopped".into()))?;
                        pending.insert(j, r);
                    };
                    work(i, r?)?;
                    state.lock().unwrap_or_else(|e| e.into_inner()).done = i + 1;
                    turn.notify_all();
                }
                Ok(())
            })()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crs::SpatialRef;
    use crate::ops::{Grid, raster_header};
    use crate::raster::DataType;

    #[cfg(unix)]
    #[test]
    fn writing_over_the_file_of_a_subdataset_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(at("a.hdf"), "a").unwrap();
        std::fs::hard_link(at("a.hdf"), at("link.hdf")).unwrap();
        std::fs::write(at("b.hdf"), "b").unwrap();
        let inputs = [format!(r#"HDF4_SDS:UNKNOWN:"{}":0"#, at("a.hdf"))];
        assert!(overwrites(&at("a.hdf"), &inputs) && overwrites(&at("link.hdf"), &inputs));
        assert!(!overwrites(&at("b.hdf"), &inputs) && !overwrites(&at("new.hdf"), &inputs));
        let netcdf = [format!(r#"NETCDF:"{}":var"#, at("a.hdf"))];
        assert!(overwrites(&at("a.hdf"), &netcdf) && overwrites(&at("link.hdf"), &netcdf));
    }

    /// The strip readers see the caller's configuration scopes, as a read on the caller's thread
    /// would (a VRT opening its sources as it reads them takes its HTTP headers from them).
    #[test]
    fn the_strip_readers_take_the_callers_configuration_scopes() {
        const KEY: &str = "TERRIO_TEST_PIPELINED_SCOPE";
        let seen = |ahead: bool| {
            let mut seen = Vec::new();
            let read = |_| Ok(crate::config::get(KEY));
            let push = |_, v| {
                seen.push(v);
                Ok(())
            };
            if ahead { read_ahead(3, read, push) } else { pipelined(3, read, push) }.unwrap();
            seen
        };
        for ahead in [false, true] {
            let scoped = crate::config::with_options(&[(KEY, "caller")], || seen(ahead));
            assert_eq!(scoped, vec![Some("caller".to_string()); 3], "{ahead}");
            // Outside the scope, the readers see none.
            assert_eq!(seen(ahead), vec![None; 3], "{ahead}");
        }
    }

    /// Strips are about 64 MB of values, a sixteenth of the usable memory when that is less (a
    /// process in a 512 MiB cgroup), never under 1 MB.
    #[test]
    fn strips_shrink_with_the_memory_the_process_can_use() {
        assert_eq!(strip_bytes(None), STRIP_BYTES);
        assert_eq!(strip_bytes(Some(64 << 30)), STRIP_BYTES);
        assert_eq!(strip_bytes(Some(512 << 20)), 32 << 20);
        assert_eq!(strip_bytes(Some(4 << 20)), 1 << 20);
        // Still a whole row of the input's blocks: 512 rows of 64 KiB, whatever the budget.
        assert_eq!(rows_of(strip_bytes(Some(256 << 20)), 32768, 1, 2, Some(512)), 512);
    }

    #[test]
    fn a_strip_of_one_block_takes_two_unless_read_in_turn() {
        let wide = |usable, bw| strip_rows_of_blocks_within(usable, 32768, 1, 2, Some(1024), Some(bw));
        // One 64 MiB block per strip: two, decoded together.
        assert_eq!(wide(None, 32768), 2048);
        assert_eq!(wide(Some(64 << 30), 32768), 2048);
        // A memory limit holds the doubled strips (about 3 of 128 MiB) in an eighth of it: 3 GiB.
        assert_eq!(wide(Some(4 << 30), 32768), 2048);
        assert_eq!(wide(Some(3 << 30), 32768), 2048);
        assert_eq!(wide(Some((3 << 30) - 1), 32768), 1024);
        assert_eq!(wide(Some(1 << 30), 32768), 1024);
        // Tiles across the image are decoded in parallel already; blocks of 512 rows fill a strip.
        assert_eq!(wide(None, 1024), 1024);
        assert_eq!(strip_rows_of_blocks_within(None, 32768, 1, 2, Some(512), Some(32768)), 1024);
        // A block over 64 MiB stays alone, and strips read in turn keep their size.
        assert_eq!(strip_rows_of_blocks_within(None, 32768, 1, 2, Some(2048), Some(32768)), 2048);
        assert_eq!(wide(Some(512 << 20), 32768), 1024);
        assert_eq!(strip_rows_of_blocks_within(Some(512 << 20), 32768, 1, 2, Some(256), Some(32768)), 512);
        assert_eq!(strip_rows_of_blocks_within(None, 32768, 1, 2, None, Some(32768)), 1024);
        // Tiles and Zarr chunks, many to a row, take strips of 32 MiB: one row of 512-row blocks, not two.
        assert_eq!(strip_rows_of_blocks_within(None, 32768, 1, 2, Some(512), None), 512);
        assert_eq!(strip_rows_of_blocks_within(None, 10980, 1, 2, Some(512), None), 1024);
        assert_eq!(strip_rows_of_blocks_within(None, 10980, 3, 4, None, None), 254);
        // A memory limit's strips are smaller still.
        assert_eq!(strip_rows_of_blocks_within(Some(256 << 20), 32768, 1, 2, Some(16), None), 256);
        // A COG write, which holds more already, takes one block.
        assert_eq!(strip_rows_of_blocks_within(None, 32768, 1, 2, Some(1024), None), 1024);
    }

    /// Strips are read in turn, with none queued behind the one compressing, when they are smaller
    /// than the usual 64 MB for the memory the process can use: under 1 GiB.
    #[test]
    fn strips_are_read_in_turn_under_a_memory_limit() {
        assert!(!strips_in_turn(None));
        assert!(!strips_in_turn(Some(64 << 30)));
        assert!(!strips_in_turn(Some(1 << 30)));
        assert!(strips_in_turn(Some(512 << 20)));
        assert!(strips_in_turn(Some(256 << 20)));
    }

    /// A COG write under a memory limit takes the threads whose buffers fit an eighth of it (8 of a
    /// larger pool in 256 MiB, never fewer than 2), and all of a pool they would not limit.
    #[test]
    fn a_cog_write_takes_the_threads_the_memory_it_can_use_holds() {
        assert_eq!(memory_threads(None, 32), None);
        assert_eq!(memory_threads(Some(256 << 20), 32), Some(8));
        assert_eq!(memory_threads(Some(512 << 20), 32), Some(16));
        assert_eq!(memory_threads(Some(16 << 20), 32), Some(2));
        assert_eq!(memory_threads(Some(1 << 30), 32), None);
        assert_eq!(memory_threads(Some(256 << 20), 8), None);
        assert_eq!(memory_threads(Some(64 << 30), 32), None);
    }

    /// Under a memory limit, strips are read on the calling thread in turn, none ahead of the one
    /// worked on; without one, on another thread.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn strips_are_read_on_the_calling_thread_under_a_memory_limit() {
        let on_reader = || {
            let caller = std::thread::current().id();
            let mut readers = Vec::new();
            pipelined(
                3,
                |_| Ok(std::thread::current().id()),
                |_, reader| {
                    readers.push(reader != caller);
                    Ok(())
                },
            )
            .unwrap();
            readers
        };
        assert_eq!(on_reader(), vec![true; 3]);
        crate::par::alone(60, move || {
            let _limit = crate::vsi::tests::RssLimit::set(64 << 20);
            on_reader() == vec![false; 3]
        });
    }

    /// A COG written in strips by any operation (here, as a mosaic does) under a memory limit is
    /// the file written without it: its writer takes the memory threads whatever the caller.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn a_cog_strip_writer_under_a_memory_limit_writes_the_file_written_without() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (4096usize, 2048usize);
        let grid = Grid { width: cols, height: rows, geo_transform: [0.0, 10.0, 0.0, 0.0, 0.0, -10.0] };
        let header = raster_header(grid, DataType::U16, 1, None, &SpatialRef::default()).unwrap();
        let options = RasterWriteOptions {
            driver: Some(RasterDriver::Cog),
            compression: Some("DEFLATE".into()),
            creation_options: vec![("OVERVIEWS".into(), "NONE".into())],
            ..Default::default()
        };
        let (free, capped) = (dir.path().join("free.tif"), dir.path().join("capped.tif"));
        let (free_path, capped_path) = (free.to_str().unwrap().to_string(), capped.to_str().unwrap().to_string());
        crate::par::alone_on(4, 120, move || {
            let write = |path: &str| -> Result<()> {
                let before = crate::par::threads();
                let mut out = StripWriter::create(&header, path, &options)?;
                // The caller's own work (reading, computing) is capped from here to the end.
                let cap = memory_threads(crate::usable_memory(), crate::par::pool_threads());
                assert_eq!(crate::par::threads(), cap.map_or(before, |t| t.min(before)));
                for strip in 0..2 {
                    let values = (0..cols * rows / 2).map(|i| ((i * 31 + strip * 7919 + i / cols) % 4099) as u16).collect();
                    out.write(RasterData::U16(values), rows / 2)?;
                }
                out.finish()?;
                assert_eq!(crate::par::threads(), before, "the cap is lifted once the file is written");
                Ok(())
            };
            write(&free_path).unwrap();
            let written = {
                let _limit = crate::vsi::tests::RssLimit::set(64 << 20);
                // The cap applies where the pool is larger than it.
                let pool = crate::par::pool_threads();
                assert!(pool <= 2 || memory_threads(crate::usable_memory(), pool).is_some());
                write(&capped_path)
            };
            written.unwrap();
            assert_eq!(std::fs::read(&free_path).unwrap(), std::fs::read(&capped_path).unwrap());
            true
        });
    }

    /// An output gathered whole (a format other than GeoTIFF and COG) that the process cannot hold
    /// is refused when its writer is created, before it is allocated: 2^20 x 2^20 pixels of 2,048
    /// bands (2 TiB). Where the usable memory is not known, nothing is refused.
    #[test]
    fn an_output_gathered_whole_the_process_cannot_hold_is_refused() {
        let (cols, rows, bands) = (1usize << 20, 1usize << 20, 2048usize);
        let bytes = cols * rows * bands;
        let Some(usable) = crate::usable_memory().filter(|m| (*m as u128) < bytes as u128) else { return };
        let grid = Grid { width: cols, height: rows, geo_transform: [0.0, 1.0, 0.0, 0.0, 0.0, -1.0] };
        let header = raster_header(grid, DataType::U8, bands, None, &SpatialRef::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("whole.png");
        let refused = StripWriter::create(&header, path.to_str().unwrap(), &Default::default()).map(|_| ()).unwrap_err();
        assert!(matches!(refused, Error::ResourceLimit(_)), "{refused:?}");
        assert_eq!(
            refused.to_string(),
            format!(
                "the output gathered whole of {cols} x {rows} pixels in {bands} band(s) of 1-byte samples is too large to allocate: \
                 {bytes} bytes, more than the {usable} bytes of memory the process can use"
            )
        );
    }

    #[test]
    fn strips_align_to_rows_of_blocks_of_at_most_2_gb() {
        // 512 rows of a 98304-wide RGB mosaic of 64-bit values are 1.2 GB: kept.
        assert_eq!(bounded_alignment(98304, 3, 8, Some(512)), Some(512));
        assert_eq!(strip_rows(98304, 3, 8, bounded_alignment(98304, 3, 8, Some(512))), 512);
        // 4096 rows are 9.7 GB: split into strips of about 64 MB.
        assert_eq!(bounded_alignment(98304, 3, 8, Some(4096)), None);
        assert_eq!(rows_of(STRIP_BYTES, 98304, 3, 8, bounded_alignment(98304, 3, 8, Some(4096))), 28);
        assert_eq!(bounded_alignment(1024, 1, 1, None), None);
    }

    #[test]
    fn overwrite_guard_includes_directory_store_members() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("source.zarr");
        std::fs::create_dir_all(store.join("data")).unwrap();
        let chunk = store.join("data/0.0");
        std::fs::write(&chunk, b"source pixels").unwrap();
        let adjacent = dir.path().join("source.zarr-other");
        std::fs::write(&adjacent, b"unrelated").unwrap();
        let inputs = vec![store.to_string_lossy().into_owned()];
        assert!(super::overwrites(chunk.to_str().unwrap(), &inputs));
        assert!(super::overwrites(store.join("data/new-chunk").to_str().unwrap(), &inputs));
        assert!(!super::overwrites(adjacent.to_str().unwrap(), &inputs));
        let relative = format!("terrio-new-chunk-{}.bin", std::process::id());
        assert!(super::overwrites(&relative, &[std::env::current_dir().unwrap().to_string_lossy().into_owned()]));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn overwrite_guard_includes_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("dem.tif");
        std::fs::write(&input, b"source pixels").unwrap();
        let link = dir.path().join("link.tif");
        std::fs::hard_link(&input, &link).unwrap();
        let inputs = vec![input.to_string_lossy().into_owned()];
        assert!(super::overwrites(link.to_str().unwrap(), &inputs));
        assert!(!super::overwrites(dir.path().join("other.tif").to_str().unwrap(), &inputs));
    }

    fn header(data_type: DataType) -> RasterDataset {
        let grid = Grid { width: 4, height: 6, geo_transform: [0.0, 1.0, 0.0, 6.0, 0.0, -1.0] };
        raster_header(grid, data_type, 1, None, &SpatialRef::parse("EPSG:4326").unwrap()).unwrap()
    }

    /// GDAL 3.13.3 clips wider packed values; Terrio delivers its warning to the caller.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn strip_writer_delivers_worker_warnings_on_finish_error_and_drop() {
        let dir = tempfile::tempdir().unwrap();
        for mode in ["finish", "error", "drop"] {
            let _ = crate::warnings::take();
            crate::warnings::warn("parent warning".into());
            let path = dir.path().join(format!("{mode}.tif"));
            let options = RasterWriteOptions {
                creation_options: vec![("NBITS".into(), "4".into()), ("BLOCKYSIZE".into(), "1".into())],
                ..Default::default()
            };
            let mut writer = StripWriter::create(&header(DataType::U8), path.to_str().unwrap(), &options).unwrap();
            writer.write(RasterData::U8(vec![255; 12]), 3).unwrap();
            match mode {
                "finish" => {
                    writer.write(RasterData::U8(vec![255; 12]), 3).unwrap();
                    writer.finish().unwrap();
                    assert!(path.exists());
                }
                "error" => {
                    // The worker refuses seven rows for a six-row output, after the first
                    // clipping warning. Wait for that actual error before the next send.
                    writer.write(RasterData::U8(vec![255; 16]), 4).unwrap();
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    let Some(Inner::Thread { handle: Some(handle), .. }) = &writer.inner else { panic!("expected a worker") };
                    while !handle.is_finished() {
                        assert!(std::time::Instant::now() < deadline, "writer did not stop on invalid rows");
                        std::thread::yield_now();
                    }
                    assert!(writer.write(RasterData::U8(vec![255; 4]), 1).is_err());
                    drop(writer);
                    assert!(!path.exists());
                }
                _ => {
                    drop(writer);
                    assert!(!path.exists());
                }
            }
            assert_eq!(crate::warnings::take(), ["parent warning", "One or more pixels clipped to fit 4 bit domain."], "{mode}");
        }
    }

    /// Streamed writes retain source colors and honor explicit TIFF color overrides.
    #[test]
    fn streamed_color_tags_match_whole_writes_and_respect_options() {
        let dir = tempfile::tempdir().unwrap();
        for dtype in [DataType::U8, DataType::U16] {
            for bands in [3, 4] {
                let cfg = crate::raster::RasterConfig { cols: 40, rows: 30, bands, data_type: dtype, ..Default::default() };
                let raster = crate::raster::Raster::from_data_native(cfg, RasterData::new_filled(dtype, 40 * 30 * bands, 17.0)).unwrap();
                let mut ds = RasterDataset::with_driver(raster, RasterDriver::GTiff, false);
                ds.set_geo_transform([10., 2., 0., 70., 0., -2.]);
                ds.band_metadata = ["Red", "Green", "Blue", "Alpha"][..bands]
                    .iter()
                    .map(|c| crate::BandMetadata { color_interp: Some((*c).into()), ..Default::default() })
                    .collect();
                for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
                    for override_color in [false, true] {
                        let mut options = RasterWriteOptions { driver: Some(driver), ..Default::default() };
                        if override_color {
                            options.creation_options = vec![("PHOTOMETRIC".into(), "MINISBLACK".into()), ("ALPHA".into(), "NO".into())];
                        }
                        let whole = dir.path().join("whole.tif");
                        let streamed = dir.path().join("streamed.tif");
                        crate::write_raster_dataset(&ds, whole.to_str().unwrap(), &options).unwrap();
                        let mut writer = StripWriter::create(&ds, streamed.to_str().unwrap(), &options).unwrap();
                        for y in (0..30).step_by(10) {
                            writer
                                .write(crate::cog::cut(&ds.raster, crate::Window::new(0, y, 40, 10), &(1..=bands).collect::<Vec<_>>()), 10)
                                .unwrap();
                        }
                        writer.finish().unwrap();
                        let tags = |path: &std::path::Path| {
                            let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(path).unwrap()).unwrap();
                            (
                                dec.find_tag_unsigned::<u16>(tiff::tags::Tag::PhotometricInterpretation).unwrap(),
                                dec.find_tag_unsigned_vec::<u16>(tiff::tags::Tag::ExtraSamples).unwrap(),
                            )
                        };
                        assert_eq!(tags(&streamed), tags(&whole));
                        assert_eq!(tags(&streamed).0, Some(if override_color { 1 } else { 2 }));
                        if override_color {
                            assert_eq!(tags(&streamed).1, Some(vec![0; bands - 1]));
                        }
                        if bands == 4 && !override_color {
                            assert_eq!(tags(&streamed).1, Some(vec![2]));
                        }
                        let read = crate::open_raster_lazy(streamed.to_str().unwrap()).unwrap().read().unwrap();
                        assert_eq!(read.raster.data.to_f64_vec(), ds.raster.data.to_f64_vec());
                        assert_eq!(read.geo_transform(), ds.geo_transform());
                    }
                }
            }
        }
    }

    /// RGB overviews exclude transparent pixels when alpha is enabled and average all pixels
    /// when it is disabled. Compare every level with whole writes and independent expected values.
    #[test]
    fn streamed_cog_overviews_respect_alpha_interpretation() {
        let dir = tempfile::tempdir().unwrap();
        let (width, height, bands) = (128, 64, 4);
        let data = (0..width * height * bands)
            .map(|i| match (i / (width * height), i % 2) {
                (3, 0) => 0,
                (3, _) => 255,
                (_, 0) => 200,
                _ => 20,
            })
            .collect();
        let cfg = crate::raster::RasterConfig { cols: width, rows: height, bands, data_type: DataType::U8, ..Default::default() };
        let raster = crate::raster::Raster::from_data_native(cfg, RasterData::U8(data)).unwrap();
        let mut ds = RasterDataset::with_driver(raster, RasterDriver::GTiff, false);
        ds.band_metadata = ["Red", "Green", "Blue", "Alpha"]
            .iter()
            .map(|c| crate::BandMetadata { color_interp: Some((*c).into()), ..Default::default() })
            .collect();
        for use_alpha in [false, true] {
            ds.band_metadata[3].color_interp = use_alpha.then(|| "Alpha".into());
            let mut options = RasterWriteOptions {
                driver: Some(RasterDriver::Cog),
                tile_size: Some(16),
                overview_resampling: Some("average".into()),
                ..Default::default()
            };
            if !use_alpha {
                options.creation_options.push(("ALPHA".into(), "NO".into()));
            }
            let suffix = if use_alpha { "alpha" } else { "no-alpha" };
            let whole = dir.path().join(format!("whole-{suffix}.tif"));
            let streamed = dir.path().join(format!("streamed-{suffix}.tif"));
            crate::write_raster_dataset(&ds, whole.to_str().unwrap(), &options).unwrap();
            let mut writer = StripWriter::create(&ds, streamed.to_str().unwrap(), &options).unwrap();
            for y in (0..height).step_by(8) {
                writer.write(crate::cog::cut(&ds.raster, crate::Window::new(0, y, width, 8), &[1, 2, 3, 4]), 8).unwrap();
            }
            writer.finish().unwrap();
            for path in [&whole, &streamed] {
                let mut decoder = tiff::decoder::Decoder::new(std::fs::File::open(path).unwrap()).unwrap();
                assert_eq!(
                    decoder.find_tag_unsigned_vec::<u16>(tiff::tags::Tag::ExtraSamples).unwrap(),
                    Some(vec![if use_alpha { 2 } else { 0 }])
                );
            }
            let mut whole = crate::open_raster_lazy(whole.to_str().unwrap()).unwrap();
            let mut streamed = crate::open_raster_lazy(streamed.to_str().unwrap()).unwrap();
            let sizes = whole.overviews();
            assert!(sizes.len() >= 2, "exercise successive overview levels");
            assert_eq!(sizes, streamed.overviews());
            for (level, (cols, rows)) in sizes.into_iter().enumerate() {
                let opts = crate::WindowOptions { bands: vec![], overview: Some(level) };
                let window = crate::Window::new(0, 0, cols, rows);
                let expected = whole.read_window(window, &opts).unwrap();
                let actual = streamed.read_window(window, &opts).unwrap();
                let values = actual.raster.data.to_f64_vec();
                assert_eq!(values, expected.raster.data.to_f64_vec(), "overview {level}");
                assert!(
                    values[..cols * rows * 3].iter().all(|v| *v == if use_alpha { 20.0 } else { 110.0 }),
                    "visible RGB mismatch at overview {level} (alpha weighting: {use_alpha})"
                );
            }
        }
    }

    /// A GeoTIFF dropped before it is finished (its operation failing) is removed; a finished one
    /// is kept.
    #[test]
    fn unfinished_outputs_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.tif");
        let path = path.to_str().unwrap();
        let rows = || RasterData::new_filled(DataType::U8, 4 * 3, 7.0);
        let mut w = StripWriter::create(&header(DataType::U8), path, &Default::default()).unwrap();
        w.write(rows(), 3).unwrap();
        let aux = format!("{path}.aux.xml");
        std::fs::write(&aux, "<PAMDataset/>").unwrap();
        drop(w);
        assert!(!std::path::Path::new(path).exists());
        assert!(!std::path::Path::new(&aux).exists());
        let mut failed = StripWriter::create(&header(DataType::U8), path, &Default::default()).unwrap();
        failed.write(rows(), 3).unwrap();
        std::fs::write(&aux, "<PAMDataset/>").unwrap();
        assert!(failed.finish().is_err());
        assert!(!std::path::Path::new(path).exists());
        assert!(!std::path::Path::new(&aux).exists());
        let mut w = StripWriter::create(&header(DataType::U8), path, &Default::default()).unwrap();
        w.write(rows(), 3).unwrap();
        w.write(rows(), 3).unwrap();
        w.finish().unwrap();
        assert!(std::path::Path::new(path).exists());
    }

    #[test]
    fn failed_pam_finish_removes_sidecar_and_allows_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.tif");
        let aux = dir.path().join("out.tif.aux.xml");
        std::fs::write(&aux, "<PAMDataset><Metadata>").unwrap();
        let source = header(DataType::U8);
        let mut writer = StripWriter::create(&source, path.to_str().unwrap(), &Default::default()).unwrap();
        writer.write(RasterData::new_filled(DataType::U8, 4 * 6, 7.), 6).unwrap();
        assert!(writer.finish().is_err());
        assert!(!path.exists());
        assert!(!aux.exists());
        let mut writer = StripWriter::create(&source, path.to_str().unwrap(), &Default::default()).unwrap();
        writer.write(RasterData::new_filled(DataType::U8, 4 * 6, 7.), 6).unwrap();
        writer.finish().unwrap();
        assert_eq!(crate::open_raster_lazy(path.to_str().unwrap()).unwrap().read().unwrap().raster.data.to_f64_vec(), vec![7.; 24]);
    }

    /// A GeoTIFF or COG of 4 x 6 pixels of `value` written to `path` with `rows` of its 6 rows
    /// given (fewer: `finish` fails), then finished or, when `drop_it`, dropped.
    fn write_value(path: &std::path::Path, driver: RasterDriver, value: f64, rows: usize, drop_it: bool) -> Result<()> {
        let options = RasterWriteOptions { driver: Some(driver), ..Default::default() };
        let mut w = StripWriter::create(&header(DataType::U8), path.to_str().unwrap(), &options)?;
        w.write(RasterData::new_filled(DataType::U8, 4 * rows, value), rows)?;
        if drop_it {
            drop(w);
            return Ok(());
        }
        w.finish()
    }

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// An output that was already there, with its `.aux.xml`, as the folder `dir` holds it.
    fn existing_output(dir: &std::path::Path, driver: RasterDriver) -> (std::path::PathBuf, Vec<u8>, Vec<u8>) {
        let path = dir.join("out.tif");
        std::fs::write(dir.join("out.tif.aux.xml"), "<PAMDataset><Metadata><MDI key=\"k\">v</MDI></Metadata></PAMDataset>").unwrap();
        write_value(&path, driver, 3.0, 6, false).unwrap();
        (path.clone(), std::fs::read(&path).unwrap(), std::fs::read(dir.join("out.tif.aux.xml")).unwrap())
    }

    /// A write that fails, or is dropped, over an output that was already there keeps the file and
    /// its `.aux.xml` as they were, and leaves no temporary file.
    #[test]
    fn a_failed_write_keeps_the_output_that_was_there() {
        for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
            let dir = tempfile::tempdir().unwrap();
            let (path, tiff, aux) = existing_output(dir.path(), driver);
            let before = names(dir.path());
            for (rows, drop_it) in [(3, false), (3, true), (6, true)] {
                let result = write_value(&path, driver, 7.0, rows, drop_it);
                assert_eq!(result.is_err(), !drop_it, "{driver:?} rows {rows} drop {drop_it}");
                assert_eq!(std::fs::read(&path).unwrap(), tiff, "{driver:?} rows {rows} drop {drop_it}");
                assert_eq!(std::fs::read(dir.path().join("out.tif.aux.xml")).unwrap(), aux);
                assert_eq!(names(dir.path()), before);
            }
        }
    }

    /// A `.msk` sidecar (GDAL's external mask) of the file a write replaces would mask the new
    /// file's pixels: it is removed once the new file is in place, as GDAL 3.13.3 deletes the
    /// sidecars of a file it creates over, and kept by a write that fails or creates a new file
    /// beside an orphan `.msk`.
    #[test]
    fn a_write_over_an_output_removes_its_stale_mask_sidecar() {
        for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("out.tif");
            let msk = dir.path().join("out.tif.msk");
            let ovr = dir.path().join("out.tif.ovr");
            // A mask that hides every pixel, and old overviews, beside an output that was there,
            // then beside none.
            for old in [true, false] {
                if old {
                    write_value(&path, driver, 3.0, 6, false).unwrap();
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
                write_value(&msk, RasterDriver::GTiff, 0.0, 6, false).unwrap();
                write_value(&ovr, RasterDriver::GTiff, 3.0, 6, false).unwrap();
                if old {
                    assert!(
                        crate::LazyRaster::open(path.to_str().unwrap()).unwrap().has_mask(),
                        "{driver:?}: the sidecar masks the old file"
                    );
                }
                let (old_tiff, before) = (std::fs::read(&path), names(dir.path()));
                for (rows, drop_it) in [(3, false), (3, true)] {
                    assert_eq!(write_value(&path, driver, 7.0, rows, drop_it).is_err(), !drop_it);
                    assert!(msk.exists() && ovr.exists(), "{driver:?}: a write that fails keeps the sidecars");
                    assert_eq!(std::fs::read(&path).ok(), if old { old_tiff.as_ref().ok().cloned() } else { None });
                    let orphans = vec!["out.tif.msk".to_string(), "out.tif.ovr".to_string()];
                    assert_eq!(names(dir.path()), if old { before.clone() } else { orphans });
                }
                write_value(&path, driver, 7.0, 6, false).unwrap();
                let mut read = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
                if old {
                    assert!(!msk.exists() && !ovr.exists(), "{driver:?}: the stale sidecars are removed");
                    assert!(!read.has_mask(), "{driver:?}: the new file has no mask");
                    assert_eq!(read.read().unwrap().raster.data.to_f64_vec(), vec![7.; 24]);
                } else {
                    assert!(msk.exists() && ovr.exists(), "{driver:?}: an orphan sidecar stays, as in GDAL");
                    assert!(read.has_mask(), "{driver:?}: the new file reads the orphan sidecar");
                }
            }
        }
    }

    /// The `.aux.xml` of a file a write replaces describes the old pixels: its nodata, statistics,
    /// scale, offset and metadata must not apply to the new file (GDAL 3.13.3 deletes the sidecar
    /// of a file it creates over). The new file gets what a write beside no sidecar gets, from
    /// strips or from the whole raster; a write that fails keeps the old file and its sidecar.
    #[test]
    fn a_write_over_an_output_replaces_its_sidecar() {
        const OLD: &str = "<PAMDataset><Metadata><MDI key=\"OLDKEY\">old</MDI></Metadata><PAMRasterBand band=\"1\">\
            <NoDataValue>5</NoDataValue><Offset>7</Offset><Scale>3</Scale>\
            <Metadata><MDI key=\"STATISTICS_MEAN\">1234</MDI></Metadata></PAMRasterBand></PAMDataset>";
        // 4 x 6 pixels of `value`, the last `6 - rows` rows missing from a strip write.
        let write = |path: &std::path::Path, driver: RasterDriver, whole: bool, nodata: Option<f64>, rows: usize| -> Result<()> {
            let grid = Grid { width: 4, height: 6, geo_transform: [0.0, 1.0, 0.0, 6.0, 0.0, -1.0] };
            let mut ds = raster_header(grid, DataType::F32, 1, nodata, &SpatialRef::parse("EPSG:4326").unwrap()).unwrap();
            let options = RasterWriteOptions { driver: Some(driver), ..Default::default() };
            let path = path.to_str().unwrap();
            if whole {
                ds.raster.data = RasterData::new_filled(DataType::F32, 24, 7.0);
                return crate::write_raster_dataset(&ds, path, &options);
            }
            let mut w = StripWriter::create(&ds, path, &options)?;
            w.write(RasterData::new_filled(DataType::F32, 4 * rows, 7.0), rows)?;
            w.finish()
        };
        // -9999 is the TIFF tag; 0.1 is not a Float32, so it is also recorded in the sidecar.
        let cases = [RasterDriver::GTiff, RasterDriver::Cog].into_iter().flat_map(|d| {
            [false, true].into_iter().flat_map(move |whole| [None, Some(-9999.0), Some(0.1)].map(|nodata| (d, whole, nodata)))
        });
        for (driver, whole, nodata) in cases {
            let label = format!("{driver:?} whole {whole} nodata {nodata:?}");
            // What a new output beside no sidecar gets.
            let fresh = tempfile::tempdir().unwrap();
            write(&fresh.path().join("out.tif"), driver, whole, nodata, 6).unwrap();
            let expected = (
                std::fs::read(fresh.path().join("out.tif.aux.xml")).ok(),
                crate::open_raster(fresh.path().join("out.tif").to_str().unwrap()).unwrap(),
            );
            let dir = tempfile::tempdir().unwrap();
            let (path, aux) = (dir.path().join("out.tif"), dir.path().join("out.tif.aux.xml"));
            write(&path, driver, whole, Some(1.0), 6).unwrap();
            std::fs::write(&aux, OLD).unwrap();
            if !whole {
                let (old_tiff, before) = (std::fs::read(&path).unwrap(), names(dir.path()));
                assert!(write(&path, driver, whole, nodata, 3).is_err());
                assert_eq!(std::fs::read(&path).unwrap(), old_tiff, "{label}");
                assert_eq!(std::fs::read(&aux).unwrap(), OLD.as_bytes(), "{label}");
                assert_eq!(names(dir.path()), before, "{label}");
            }
            write(&path, driver, whole, nodata, 6).unwrap();
            assert_eq!(std::fs::read(&aux).ok(), expected.0, "{label}");
            let read = crate::open_raster(path.to_str().unwrap()).unwrap();
            assert_eq!(read.nodata(), expected.1.nodata(), "{label}");
            assert_eq!(read.band_metadata, expected.1.band_metadata, "{label}");
            assert_eq!(read.metadata_domains, expected.1.metadata_domains, "{label}");
        }
    }

    /// A `.aux.xml` that cannot be read does not fail a write over its file: it describes the
    /// file being replaced, so it is replaced too (beside no file, it still fails the write, see
    /// `failed_pam_finish_removes_sidecar_and_allows_retry`).
    #[test]
    fn a_broken_sidecar_of_a_replaced_output_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _, _) = existing_output(dir.path(), RasterDriver::GTiff);
        let aux = dir.path().join("out.tif.aux.xml");
        std::fs::write(&aux, "<PAMDataset><Metadata>").unwrap();
        write_value(&path, RasterDriver::GTiff, 7.0, 6, false).unwrap();
        assert!(!aux.exists());
        assert_eq!(names(dir.path()), ["out.tif"]);
    }

    /// A write that succeeds over an output that was there gives the file and the sidecar a new
    /// output of the same name would get, and keeps the permissions and a symbolic link.
    #[cfg(unix)]
    #[test]
    fn a_write_over_an_output_that_was_there_gives_the_new_file() {
        use std::os::unix::fs::PermissionsExt;
        for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
            let dir = tempfile::tempdir().unwrap();
            let (path, _, _) = existing_output(dir.path(), driver);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            std::fs::rename(&path, dir.path().join("real.tif")).unwrap();
            std::os::unix::fs::symlink("real.tif", &path).unwrap();
            // The same write to a new output.
            let fresh = tempfile::tempdir().unwrap();
            let expected = fresh.path().join("out.tif");
            write_value(&expected, driver, 7.0, 6, false).unwrap();
            write_value(&path, driver, 7.0, 6, false).unwrap();
            assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read(dir.path().join("real.tif")).unwrap(), std::fs::read(&expected).unwrap());
            assert_eq!(std::fs::read(dir.path().join("out.tif.aux.xml")).ok(), std::fs::read(fresh.path().join("out.tif.aux.xml")).ok());
            assert_eq!(std::fs::metadata(dir.path().join("real.tif")).unwrap().permissions().mode() & 0o777, 0o640);
            assert_eq!(names(dir.path()), ["out.tif", "real.tif"]);
        }
    }

    /// A file with other names stays the same file, as a rewrite in place leaves it: a failed
    /// write is not kept for it, and a hard link sees the new content.
    #[cfg(unix)]
    #[test]
    fn a_write_over_a_hard_linked_output_is_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _, _) = existing_output(dir.path(), RasterDriver::GTiff);
        let link = dir.path().join("link.tif");
        std::fs::hard_link(&path, &link).unwrap();
        write_value(&path, RasterDriver::GTiff, 7.0, 6, false).unwrap();
        let data = |p: &std::path::Path| crate::open_raster_lazy(p.to_str().unwrap()).unwrap().read().unwrap().raster.data.to_f64_vec();
        assert_eq!(data(&link), vec![7.0; 24]);
        assert_eq!(std::fs::read(&link).unwrap(), std::fs::read(&path).unwrap());
        assert!(!dir.path().join("out.tif.aux.xml").exists(), "written in place, the old sidecar is replaced too");
    }

    /// An empty output, such as the one `tempfile` creates, is written in place: a handle opened on
    /// it before the write reads the new raster after it.
    #[test]
    fn a_handle_on_an_empty_output_reads_the_new_file() {
        use std::io::Read;
        for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("out.tif");
            std::fs::write(&path, []).unwrap();
            let mut handle = std::fs::File::open(&path).unwrap();
            write_value(&path, driver, 7.0, 6, false).unwrap();
            let mut held = Vec::new();
            handle.read_to_end(&mut held).unwrap();
            assert!(!held.is_empty(), "{driver:?}");
            assert_eq!(held, std::fs::read(&path).unwrap(), "{driver:?}");
        }
    }

    /// An output whose name is as long as a file name can be is protected too.
    #[test]
    fn a_failed_write_keeps_an_output_with_a_long_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{}.tif", "n".repeat(240)));
        write_value(&path, RasterDriver::GTiff, 3.0, 6, false).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(write_value(&path, RasterDriver::GTiff, 7.0, 3, false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(names(dir.path()).len(), 1);
    }

    /// A read-only output is refused, though its folder would let a new file take its place.
    #[cfg(unix)]
    #[test]
    fn a_read_only_output_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.tif");
        write_value(&path, RasterDriver::GTiff, 3.0, 6, false).unwrap();
        let before = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            return; // root writes any file
        }
        assert!(write_value(&path, RasterDriver::GTiff, 7.0, 6, false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(names(dir.path()).len(), 1);
    }

    /// In a folder where no temporary file can be created, the output is written in place.
    #[cfg(unix)]
    #[test]
    fn a_write_in_a_folder_that_takes_no_new_file_is_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (path, _, _) = existing_output(dir.path(), RasterDriver::GTiff);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let written = write_value(&path, RasterDriver::GTiff, 7.0, 6, false);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        written.unwrap();
        assert_eq!(crate::open_raster_lazy(path.to_str().unwrap()).unwrap().read().unwrap().raster.data.to_f64_vec(), vec![7.0; 24]);
    }

    /// A COG copying a source's overviews needs the whole raster, which copies them; the row
    /// writer does not stream it, with or without a source mask.
    #[test]
    fn cog_copying_source_overviews_is_not_streamed() {
        let options = RasterWriteOptions {
            driver: Some(RasterDriver::Cog),
            creation_options: vec![("@COPY_SRC_OVERVIEWS".into(), "source.tif".into())],
            ..Default::default()
        };
        assert!(Tiff::create(&header(DataType::U8), "out.tif", &options, false, None, None).unwrap().is_none());
        assert!(Tiff::create(&header(DataType::U8), "out.tif", &options, true, None, None).unwrap().is_none());
    }

    /// A COG with area-matched overviews is gathered and written whole, the file that
    /// `write_raster_dataset` writes; the row-streaming COG writer refuses it.
    #[test]
    fn cogs_with_area_matched_overviews_are_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let ds = utm_raster();
        let cog = RasterWriteOptions {
            driver: Some(RasterDriver::Cog),
            compression: Some("DEFLATE".into()),
            tile_size: Some(64),
            creation_options: vec![("OVERVIEW_RESAMPLING".into(), "AREA_MATCHED".into())],
            ..Default::default()
        };
        assert!(Tiff::create(&ds, &path("x.tif"), &cog, false, None, None).unwrap().is_none());
        assert!(crate::GeoTiffWriter::create(&path("x.tif"), &ds, &cog).is_err());
        crate::write_raster_dataset(&ds, &path("whole.tif"), &cog).unwrap();
        let mut header = ds.clone();
        header.raster.data = RasterData::new_filled(DataType::F32, 0, 0.0);
        let mut w = StripWriter::create(&header, &path("strips.tif"), &cog).unwrap();
        for y in (0..200).step_by(37) {
            let h = 37.min(200 - y);
            w.write(crate::cog::cut(&ds.raster, crate::Window::new(0, y, 300, h), &[1]), h).unwrap();
        }
        w.finish().unwrap();
        assert!(std::fs::read(path("strips.tif")).unwrap() == std::fs::read(path("whole.tif")).unwrap());
    }

    /// A raster of 300 x 200 Float32 values with nodata and metadata, in UTM.
    fn utm_raster() -> RasterDataset {
        let (w, h) = (300, 200);
        let values: Vec<f32> = (0..w * h).map(|i| if i % 41 == 0 { -9999.0 } else { (i % 1013) as f32 * 0.5 }).collect();
        let cfg = crate::raster::RasterConfig {
            cols: w,
            rows: h,
            bands: 1,
            nodata: -9999.0,
            data_type: DataType::F32,
            crs: crate::raster::CrsInfo::from_epsg(32613),
            metadata: vec![("SOURCE".into(), "test".into())],
            ..Default::default()
        };
        let raster = crate::pixel::raster_from_data(cfg, RasterData::F32(values)).unwrap();
        let mut ds = RasterDataset::with_driver(raster, RasterDriver::GTiff, true);
        ds.set_geo_transform([450000.0, 30.0, 0.0, 4400000.0, 0.0, -30.0]);
        ds
    }

    /// COGs written a strip at a time, and GeoTIFFs written as COGs from a lazy read, are those
    /// written from the whole raster.
    #[test]
    fn cogs_are_written_in_strips() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let ds = utm_raster();
        let cog = RasterWriteOptions {
            driver: Some(RasterDriver::Cog),
            compression: Some("DEFLATE".into()),
            tile_size: Some(64),
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, &path("whole.tif"), &cog).unwrap();
        let whole = std::fs::read(path("whole.tif")).unwrap();

        let mut header = ds.clone();
        header.raster.data = RasterData::new_filled(DataType::F32, 0, 0.0);
        let mut w = StripWriter::create(&header, &path("strips.tif"), &cog).unwrap();
        for y in (0..200).step_by(37) {
            let h = 37.min(200 - y);
            let rows = crate::cog::cut(&ds.raster, crate::Window::new(0, y, 300, h), &[1]);
            w.write(rows, h).unwrap();
        }
        w.finish().unwrap();
        assert!(std::fs::read(path("strips.tif")).unwrap() == whole);

        // From a tiled GeoTIFF read in place.
        let tiled = RasterWriteOptions { tile_size: Some(32), compression: Some("LZW".into()), ..Default::default() };
        crate::write_raster_dataset(&ds, &path("src.tif"), &tiled).unwrap();
        let mut lazy = crate::open_raster_lazy(&path("src.tif")).unwrap();
        lazy.write(&path("lazy.tif"), &cog).unwrap();
        let crate::Dataset::Raster(read) = crate::open(&path("src.tif")).unwrap() else { panic!("not a raster") };
        crate::write_raster_dataset(&read, &path("read.tif"), &cog).unwrap();
        assert!(std::fs::read(path("lazy.tif")).unwrap() == std::fs::read(path("read.tif")).unwrap());
    }

    /// Strips read several at once, finishing in any order, are worked on in order, each once,
    /// with at most `READ_AHEAD` read and not yet worked on; a failing read or work stops them.
    #[test]
    fn strips_read_ahead_are_worked_on_in_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let reads = AtomicUsize::new(0);
        let (mut seen, mut most) = (Vec::new(), 0);
        read_ahead(
            40,
            |i| {
                // Every third strip is slow to read.
                std::thread::sleep(std::time::Duration::from_millis(if i % 3 == 0 { 8 } else { 1 }));
                reads.fetch_add(1, Ordering::SeqCst);
                Ok(i * 10)
            },
            |i, v| {
                most = most.max(reads.load(Ordering::SeqCst) - i);
                seen.push((i, v));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen, (0..40).map(|i| (i, i * 10)).collect::<Vec<_>>());
        assert!(most <= READ_AHEAD, "{most} strips read ahead");

        let failed = |i| if i == 17 { Err(Error::InvalidData("read".into())) } else { Ok(i) };
        let mut done = Vec::new();
        let push = |i, _| {
            done.push(i);
            Ok(())
        };
        assert!(read_ahead(40, failed, push).is_err());
        assert_eq!(done, (0..17).collect::<Vec<_>>());
        let work = |i, _| if i == 5 { Err(Error::InvalidData("work".into())) } else { Ok(()) };
        assert!(read_ahead(1000, Ok, work).is_err());
        assert!(read_ahead(0, Ok, |_, _: usize| Ok(())).is_ok());
    }

    /// The threads that read ahead take the caller's scoped thread limit; without one they have none.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn strips_are_read_ahead_within_the_callers_thread_limit() {
        let limits = || {
            let mut seen = Vec::new();
            let push = |_, limit| {
                seen.push(limit);
                Ok(())
            };
            read_ahead(8, |_| Ok(crate::par::scoped_thread_limit()), push).unwrap();
            seen
        };
        assert_eq!(crate::par::with_thread_limit(1, limits), vec![Some(1); 8]);
        assert_eq!(limits(), vec![None; 8]);
    }

    /// A panic in a read or in the work is propagated rather than leaving the readers waiting.
    #[test]
    fn strips_read_ahead_propagate_panics() {
        let read = |i| if i == 17 { panic!("read") } else { Ok(i) };
        let run = std::panic::catch_unwind(|| read_ahead(40, read, |_, _| Ok(())));
        assert!(run.is_err());
        let work = |i, _| if i == 5 { panic!("work") } else { Ok(()) };
        let run = std::panic::catch_unwind(|| read_ahead(40, Ok, work));
        assert!(run.is_err());
    }

    /// Options the GeoTIFF writer refuses fail before any strip is computed.
    #[test]
    fn invalid_options_fail_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.tif");
        let options = RasterWriteOptions { compression: Some("JPEG".into()), ..Default::default() };
        assert!(StripWriter::create(&header(DataType::F32), path.to_str().unwrap(), &options).is_err());
    }

    /// Catches blocks left out of a GeoTIFF written in strips, whose `.aux.xml` is written once
    /// the file is finished, that read otherwise than stored: band 2's nodata there is 9, the
    /// tag's 7. `SPARSE_OK` is turned off, with a warning, when the writer is created, whether no
    /// sidecar is beside the path or one of an earlier file that agrees with the tag, which
    /// `finish` rewrites. Every block is stored, and the file reads as the one written without it.
    #[test]
    fn sparse_ok_is_checked_against_the_sidecar_written_once_the_strips_are() {
        let dir = tempfile::tempdir().unwrap();
        // Two uint16 bands of nodata 7 everywhere but one 16 x 16 tile.
        let mut values = vec![vec![7.0; 32 * 32]; 2];
        for band in &mut values {
            for y in 16..32 {
                band[y * 32 + 16..][..16].fill(1.0);
            }
        }
        let grid = crate::ops::Grid { width: 32, height: 32, geo_transform: [0., 1., 0., 32., 0., -1.] };
        let mut source =
            crate::ops::build_raster(grid, values, DataType::U16, Some(7.0), &Default::default(), crate::ops::convert_value).unwrap();
        source.band_nodata = vec![Some(7.0), Some(9.0)];
        let write = |path: &std::path::Path, sparse_ok: &str| {
            let co = [("TILED", "YES"), ("BLOCKXSIZE", "16"), ("BLOCKYSIZE", "16"), ("SPARSE_OK", sparse_ok)];
            let options = RasterWriteOptions {
                creation_options: co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                ..Default::default()
            };
            let _ = crate::warnings::take();
            let mut writer = StripWriter::create(&source, path.to_str().unwrap(), &options).unwrap();
            writer.write(source.raster.data.clone(), 32).unwrap();
            writer.finish().unwrap();
            crate::warnings::take()
        };
        let read = |path: &std::path::Path| {
            let lazy = crate::LazyRaster::open(path.to_str().unwrap()).unwrap().read().unwrap();
            (crate::geotiff::read_geotiff(path).unwrap().raster.data.to_f64_vec(), lazy.raster.data.to_f64_vec())
        };
        let dense = dir.path().join("dense.tif");
        assert_eq!(write(&dense, "NO"), Vec::<String>::new());
        let earlier = "<PAMDataset><PAMRasterBand band=\"2\"><NoDataValue>7</NoDataValue></PAMRasterBand></PAMDataset>";
        for (case, sidecar) in [("no sidecar", None), ("an earlier sidecar", Some(earlier))] {
            let path = dir.path().join(format!("{}.tif", case.replace(' ', "-")));
            if let Some(xml) = sidecar {
                std::fs::write(format!("{}.aux.xml", path.display()), xml).unwrap();
            }
            let warned = write(&path, "YES");
            let ignored =
                "SPARSE_OK is ignored: the .aux.xml sidecar gives a band a nodata other than the file's, so every block is written";
            assert_eq!(warned, [ignored], "{case}");
            let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(&path).unwrap()).unwrap();
            let tables = crate::geotiff::ChunkTables::read(&mut dec).unwrap();
            assert!(tables.counts.iter().all(|n| *n > 0), "{case}: {:?}", tables.counts);
            assert_eq!(crate::open_raster_lazy(path.to_str().unwrap()).unwrap().read().unwrap().band_nodata, source.band_nodata, "{case}");
            assert_eq!(read(&path), read(&dense), "{case}");
        }
    }

    #[test]
    fn streamed_tiff_keeps_per_band_and_raw_float_nodata() {
        let dir = tempfile::tempdir().unwrap();
        for (label, nodata) in [
            ("different", vec![Some(-101.), Some(-202.)]),
            ("decimal", vec![Some(0.1), Some(0.1)]),
            ("first-only", vec![Some(-101.), None]),
            ("second-only", vec![None, Some(-202.)]),
        ] {
            let mut source = crate::ops::build_raster(
                crate::ops::Grid { width: 2, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
                vec![vec![1., 2.], vec![3., 4.]],
                DataType::F32,
                nodata[0],
                &Default::default(),
                crate::ops::convert_value,
            )
            .unwrap();
            source.band_nodata = nodata.clone();
            let path = dir.path().join(format!("{label}.tif"));
            let mut writer = StripWriter::create(&source, path.to_str().unwrap(), &Default::default()).unwrap();
            writer.write(source.raster.data.clone(), 1).unwrap();
            writer.finish().unwrap();
            let mut opened = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            assert_eq!(opened.read().unwrap().band_nodata, nodata);
            assert_eq!(opened.read().unwrap().raster.data.to_f64_vec(), source.raster.data.to_f64_vec());
            let whole = dir.path().join(format!("{label}-whole.tif"));
            crate::write_raster_dataset(&source, whole.to_str().unwrap(), &Default::default()).unwrap();
            let mut opened = crate::open_raster_lazy(whole.to_str().unwrap()).unwrap();
            assert_eq!((1..=2).map(|band| opened.band_nodata(band)).collect::<Vec<_>>(), nodata);
            assert_eq!(opened.read().unwrap().band_nodata, nodata);
        }
    }

    /// The writer's thread takes the caller's scoped thread limit: a COG streamed inside one (as
    /// every operation streams its output) is compressed within it, and is the same file.
    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn a_streamed_cog_is_compressed_within_the_callers_thread_limit() {
        crate::par::alone(120, || {
            use crate::drivers::gtiff_write::{PEAK_COMPRESSIONS, POOL_JOBS};
            use std::sync::atomic::Ordering::Relaxed;
            crate::set_max_threads(8).unwrap();
            let (cols, rows) = (2048, 2048);
            let config = crate::raster::RasterConfig { cols, rows, bands: 1, data_type: DataType::F32, ..Default::default() };
            let data = RasterData::F32((0..cols * rows).map(|i| ((i * 7919) % 10007) as f32 * 0.25).collect());
            let ds = RasterDataset::new(crate::raster::Raster::from_data_native(config, data).unwrap(), false);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("streamed.tif");
            let options = RasterWriteOptions { driver: Some(RasterDriver::Cog), compression: Some("DEFLATE".into()), ..Default::default() };
            let write = || {
                let mut writer = StripWriter::create(&ds, path.to_str().unwrap(), &options).unwrap();
                for y in (0..rows).step_by(512) {
                    writer.write(crate::cog::cut(&ds.raster, crate::Window::new(0, y, cols, 512), &[1]), 512).unwrap();
                }
                writer.finish().unwrap();
                std::fs::read(&path).unwrap()
            };
            let expected = write();
            assert!(POOL_JOBS.load(Relaxed) > 0);
            for limit in [1, 2] {
                POOL_JOBS.store(0, Relaxed);
                PEAK_COMPRESSIONS.store(0, Relaxed);
                assert!(crate::with_thread_limit(limit, write) == expected, "limit {limit}: the file differs");
                assert_eq!(POOL_JOBS.load(Relaxed), 0, "limit {limit}");
                assert!(PEAK_COMPRESSIONS.load(Relaxed) <= limit, "limit {limit}");
            }
            true
        });
    }
}

/// GeoTIFFs and COGs written to an object store.
#[cfg(all(test, remote, feature = "zarr"))]
mod remote_tests {
    use super::*;
    use crate::drivers::zarr::remote_tests::{raster, with_bucket};

    /// Writes `ds` whole, or in strips of 20 rows.
    fn write(ds: &RasterDataset, path: &str, options: &RasterWriteOptions, strips: bool) -> Result<()> {
        if !strips {
            return crate::write_raster_dataset(ds, path, options);
        }
        let mask = options.mask.clone();
        let options = RasterWriteOptions { mask: None, ..options.clone() };
        let mut out = StripWriter::create_masked(ds, path, &options, mask.is_some())?;
        let (cols, rows, bands) = (ds.raster.cols, ds.raster.rows, ds.raster.bands);
        let RasterData::U16(values) = &ds.raster.data else { panic!("UInt16 values") };
        for y in (0..rows).step_by(20) {
            let n = 20.min(rows - y);
            let part = (0..bands).flat_map(|b| &values[(b * rows + y) * cols..(b * rows + y + n) * cols]).copied().collect();
            out.write_masked(RasterData::U16(part), n, mask.as_ref().map(|m| m[y * cols..(y + n) * cols].to_vec()))?;
        }
        out.finish()
    }

    fn options(driver: RasterDriver, compress: &str) -> RasterWriteOptions {
        RasterWriteOptions { driver: Some(driver), compression: Some(compress.into()), ..Default::default() }
    }

    /// The object holds the bytes of the local file, over the drivers, codecs, bands, masks, overviews
    /// and ways to write, whether or not an object is there; it is sent in one request and nothing
    /// else is, no temporary file stays, and it reads back.
    #[test]
    fn an_object_holds_the_bytes_of_the_local_file() {
        with_bucket(|bucket| {
            let (dir, tmp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            crate::config::with_options(&[("TERRIO_TMPDIR", tmp.path().to_str().unwrap())], || {
                let local = dir.path().join("out.tif");
                let local = local.to_str().unwrap();
                for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
                    for (compress, bands) in [("NONE", 1), ("DEFLATE", 3), ("ZSTD", 1), ("LERC", 3)] {
                        for (masked, overviews, strips) in [
                            (false, false, false),
                            (true, false, false),
                            (false, true, false),
                            (false, false, true),
                            (true, false, true),
                            (false, true, true),
                        ] {
                            let what = format!("{driver:?} {compress} {bands} {masked} {overviews} {strips}");
                            let ds = raster(bands);
                            let mut options = options(driver, compress);
                            options.mask = masked.then(|| (0..70 * 50).map(|i| if i % 7 == 0 { 0 } else { 255 }).collect());
                            options.overviews = if overviews { vec![2, 4] } else { Vec::new() };
                            let _ = std::fs::remove_file(local);
                            write(&ds, local, &options, strips).unwrap();
                            bucket.lock().unwrap().requests.clear();
                            write(&ds, "s3://bucket/dir/out.tif", &options, strips).unwrap();
                            {
                                let b = bucket.lock().unwrap();
                                assert_eq!(b.requests, [("PUT".to_string(), "/bucket/dir/out.tif".to_string())], "{what}");
                                assert_eq!(b.objects.len(), 1, "{what}");
                                assert!(b.objects["/bucket/dir/out.tif"] == std::fs::read(local).unwrap(), "{what}");
                            }
                            assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "{what}");
                            let read = crate::open_raster("s3://bucket/dir/out.tif").unwrap();
                            let same = matches!((&read.raster.data, &ds.raster.data), (RasterData::U16(a), RasterData::U16(b)) if a == b);
                            assert!(same, "{what}");
                        }
                    }
                }
            });
        });
    }

    /// A blob of Azure Blob Storage holds the bytes of the local file, whole or in strips, and a refused
    /// upload is an error.
    #[test]
    fn a_blob_holds_the_bytes_of_the_local_file() {
        with_bucket(|bucket| {
            let endpoint = crate::config::get("AWS_S3_ENDPOINT").unwrap();
            let azure = [("CPL_AZURE_ENDPOINT", endpoint.as_str()), ("AZURE_STORAGE_ACCOUNT", "account")];
            crate::config::with_options(&azure, || {
                let dir = tempfile::tempdir().unwrap();
                let local = dir.path().join("out.tif");
                let ds = raster(3);
                for (driver, strips) in
                    [(RasterDriver::GTiff, false), (RasterDriver::GTiff, true), (RasterDriver::Cog, false), (RasterDriver::Cog, true)]
                {
                    let options = options(driver, "DEFLATE");
                    let _ = std::fs::remove_file(&local);
                    write(&ds, local.to_str().unwrap(), &options, strips).unwrap();
                    bucket.lock().unwrap().objects.clear();
                    write(&ds, "az://container/out.tif", &options, strips).unwrap();
                    let path = {
                        let b = bucket.lock().unwrap();
                        assert_eq!(b.objects.len(), 1);
                        let (path, object) = b.objects.first_key_value().unwrap();
                        assert!(
                            path.ends_with("/container/out.tif") && *object == std::fs::read(&local).unwrap(),
                            "{driver:?} {strips} {path}"
                        );
                        path.clone()
                    };
                    bucket.lock().unwrap().refused.insert(path);
                    let error = write(&ds, "az://container/out.tif", &options, strips).unwrap_err().to_string();
                    assert!(error.contains("403"), "{error}");
                    bucket.lock().unwrap().refused.clear();
                    // With an access token too, and an endpoint that has a path, as Azurite's.
                    let nested = format!("{endpoint}/devstoreaccount1");
                    let token = [("CPL_AZURE_ENDPOINT", nested.as_str()), ("AZURE_STORAGE_ACCESS_TOKEN", "token")];
                    for scope in [&azure[..], &token[..]] {
                        crate::config::with_options(scope, || {
                            for name in ["az://container", "az://container/", "az://container/dir/"] {
                                let error = write(&ds, name, &options, strips).unwrap_err().to_string();
                                assert!(error.contains("does not name a file"), "{driver:?} {strips} {name}: {error}");
                            }
                        });
                    }
                }
            });
        });
    }

    /// A created raster replaces an object only when asked to, as it does a local file, and overviews,
    /// which are added to a file in place, are refused before anything is sent.
    #[test]
    fn a_created_raster_keeps_the_object_unless_overwriting() {
        use crate::ops::create::{CreateOptions, create_raster_file};
        with_bucket(|bucket| {
            let path = "s3://bucket/out.tif";
            let create = |overwrite, copy_overviews| {
                let o = CreateOptions { size: Some((70, 50)), band_count: Some(1), overwrite, copy_overviews, ..Default::default() };
                create_raster_file(path, None, &o, &options(RasterDriver::GTiff, "NONE"))
            };
            create(false, false).unwrap();
            let old = b"old".to_vec();
            bucket.lock().unwrap().objects.insert("/bucket/out.tif".into(), old.clone());
            assert!(create(false, false).unwrap_err().to_string().contains("exists"));
            assert!(create(true, true).unwrap_err().to_string().contains("overviews"));
            assert_eq!(bucket.lock().unwrap().objects["/bucket/out.tif"], old);
            create(true, false).unwrap();
            assert_ne!(bucket.lock().unwrap().objects["/bucket/out.tif"], old);
        });
    }

    /// Without an explicit overwrite, an object is kept when the credentials do not let its existence be
    /// told (403), and when it is created after the check (404, then there), which the store refuses.
    #[test]
    fn an_object_that_is_not_seen_is_replaced_only_when_overwriting() {
        use crate::ops::create::{CreateOptions, create_raster_file};
        use crate::ops::pipeline::Pipeline;
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&raster(1), &input, &Default::default()).unwrap();
        let path = "s3://bucket/out.tif";
        // Written in strips, and whole, as one with overviews is.
        let create = |overviews: &[usize], overwrite| {
            let o = CreateOptions { size: Some((70, 50)), band_count: Some(1), overwrite, ..Default::default() };
            let write = RasterWriteOptions { overviews: overviews.to_vec(), ..options(RasterDriver::GTiff, "NONE") };
            create_raster_file(path, None, &o, &write)
        };
        let strips = |overwrite| create(&[], overwrite);
        let whole = |overwrite| create(&[2], overwrite);
        let pipeline = |overwrite: bool| {
            let mut tokens = vec!["read", &input, "!", "write", path];
            tokens.extend(overwrite.then_some("--overwrite"));
            Pipeline::from_tokens(&tokens.into_iter().map(String::from).collect::<Vec<_>>())?.run().map(drop)
        };
        type Write<'a> = (&'a str, &'a dyn Fn(bool) -> Result<()>);
        let writers: [Write; 3] = [("strips", &strips), ("whole", &whole), ("pipeline", &pipeline)];
        for ((name, write), status) in writers.iter().flat_map(|w| ["403 Forbidden", "404 Not Found"].map(|s| (w, s))) {
            with_bucket(|bucket| {
                let old = b"old".to_vec();
                {
                    let mut b = bucket.lock().unwrap();
                    b.objects.insert("/bucket/out.tif".into(), old.clone());
                    (b.unreadable, b.unlisted) = (Some(status), true);
                }
                let error = write(false).expect_err(&format!("{name} {status}")).to_string();
                assert!(error.contains("allow overwriting"), "{name} {status}: {error}");
                assert_eq!(bucket.lock().unwrap().objects["/bucket/out.tif"], old, "{name} {status}");
                write(true).unwrap();
                assert_ne!(bucket.lock().unwrap().objects["/bucket/out.tif"], old, "{name} {status}");
                // A new object is written without it, once it can be told that there is none.
                bucket.lock().unwrap().objects.clear();
                assert_eq!(write(false).is_ok(), status.starts_with("404"), "{name} {status}");
            });
        }
    }

    /// A large file is sent in parts, and is the local file.
    #[test]
    fn a_large_object_holds_the_bytes_of_the_local_file() {
        use crate::ops::create::{CreateOptions, create_raster_file};
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("out.tif");
        let create = |path: &str| {
            let o = CreateOptions { size: Some((5000, 5000)), band_count: Some(1), burn: vec![7.0], ..Default::default() };
            create_raster_file(path, None, &o, &options(RasterDriver::GTiff, "NONE")).unwrap();
        };
        create(local.to_str().unwrap());
        with_bucket(|bucket| {
            create("s3://bucket/out.tif");
            let b = bucket.lock().unwrap();
            assert!(b.objects["/bucket/out.tif"] == std::fs::read(&local).unwrap());
            assert_eq!(b.requests.iter().filter(|(method, _)| method == "PUT").count(), 3);
        });
    }

    /// The strip readers take the policy of the remote document the caller reads with its credentials: a
    /// source it may not send them to is refused, with no request, as on the caller's thread.
    #[test]
    fn the_strip_readers_keep_the_callers_asset_policy() {
        with_bucket(|bucket| {
            let options = [
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("AWS_ACCESS_KEY_ID", "key"),
                ("AWS_SECRET_ACCESS_KEY", "secret"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ];
            crate::config::with_options(&options, || {
                let dir = tempfile::tempdir().unwrap();
                let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
                crate::write_raster_dataset(&raster(1), &path("src.tif"), &Default::default()).unwrap();
                bucket.lock().unwrap().objects.insert("/bucket/src.tif".into(), std::fs::read(path("src.tif")).unwrap());
                let (w, h) = (raster(1).raster.cols, raster(1).raster.rows);
                let rect = format!(r#"xOff="0" yOff="0" xSize="{w}" ySize="{h}""#);
                let vrt = format!(
                    r#"<VRTDataset rasterXSize="{w}" rasterYSize="{h}"><VRTRasterBand dataType="Byte" band="1"><SimpleSource>
                    <SourceFilename relativeToVRT="0">/vsis3/bucket/src.tif</SourceFilename><SourceBand>1</SourceBand>
                    <SourceProperties RasterXSize="{w}" RasterYSize="{h}" DataType="Byte" BlockXSize="{w}" BlockYSize="1"/>
                    <SrcRect {rect}/><DstRect {rect}/></SimpleSource></VRTRasterBand></VRTDataset>"#
                );
                std::fs::write(path("in.vrt"), vrt).unwrap();
                let open = || std::sync::Mutex::new(crate::open_raster_lazy(&path("in.vrt")).unwrap());
                let read_strip = |ahead: bool, source: std::sync::Mutex<crate::LazyRaster>| {
                    let read = |_| source.lock().unwrap().read_window(crate::Window::new(0, 0, w, 1), &Default::default());
                    if ahead { read_ahead(1, read, |_, _| Ok(())) } else { pipelined(1, read, |_, _| Ok(())) }
                };
                for ahead in [false, true] {
                    let source = open();
                    bucket.lock().unwrap().requests.clear();
                    let document = ("https://example.com/item.json", "https://example.com/asset.tif");
                    let error = crate::stac::with_asset_read(document.0, document.1, || read_strip(ahead, source)).unwrap_err().to_string();
                    assert!(error.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS"), "{ahead}: {error}");
                    assert!(bucket.lock().unwrap().requests.is_empty(), "{ahead}");
                }
                // With no such document, it is read.
                read_strip(true, open()).unwrap();
                assert!(!bucket.lock().unwrap().requests.is_empty());
            });
        });
    }

    /// A created Zarr store is checked by its own writer, which lists it: credentials that list and write
    /// but do not read are enough, and a store that is there is refused before the raster is made, here one
    /// that no memory holds. So are those of a pipeline.
    #[test]
    fn a_zarr_store_is_created_without_reading_objects() {
        use crate::ops::create::{CreateOptions, create_raster_file};
        with_bucket(|bucket| {
            let signed = [("AWS_NO_SIGN_REQUEST", "NO"), ("AWS_ACCESS_KEY_ID", "key"), ("AWS_SECRET_ACCESS_KEY", "secret")];
            crate::config::with_options(&signed, || {
                bucket.lock().unwrap().unreadable = Some("403 Forbidden");
                let create = |size| {
                    let o = CreateOptions { size: Some(size), band_count: Some(1), ..Default::default() };
                    create_raster_file("s3://bucket/new.zarr", None, &o, &Default::default())
                };
                create((70, 50)).unwrap();
                let written = bucket.lock().unwrap().objects.clone();
                assert!(!written.is_empty());
                let error = create((10_000_000, 10_000_000)).unwrap_err().to_string();
                assert!(error.contains("exists"), "{error}");
                assert_eq!(bucket.lock().unwrap().objects, written);
                let dir = tempfile::tempdir().unwrap();
                let input = dir.path().join("in.tif").to_str().unwrap().to_string();
                crate::write_raster_dataset(&raster(1), &input, &Default::default()).unwrap();
                let pipeline = || {
                    let tokens = ["read", &input, "!", "write", "s3://bucket/piped.zarr"].map(String::from);
                    crate::ops::pipeline::Pipeline::from_tokens(&tokens)?.run().map(drop)
                };
                pipeline().unwrap();
                assert!(pipeline().unwrap_err().to_string().contains("exists"));
            });
        });
    }

    /// A write that fails, or is abandoned, leaves the object that was there, and no temporary file. One
    /// refused for its name or the sidecar it needs sends nothing. A busy store is asked again.
    #[test]
    fn a_failed_write_keeps_the_object() {
        with_bucket(|bucket| {
            let tmp = tempfile::tempdir().unwrap();
            crate::config::with_options(&[("TERRIO_TMPDIR", tmp.path().to_str().unwrap())], || {
                let old = b"old".to_vec();
                for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
                    let options = options(driver, "DEFLATE");
                    for strips in [false, true] {
                        let what = format!("{driver:?} {strips}");
                        let ds = raster(1);
                        {
                            let mut b = bucket.lock().unwrap();
                            b.objects.insert("/bucket/out.tif".into(), old.clone());
                            b.refused.insert("/bucket/out.tif".into());
                        }
                        let error = write(&ds, "s3://bucket/out.tif", &options, strips).unwrap_err().to_string();
                        assert!(error.contains("403"), "{what}: {error}");
                        bucket.lock().unwrap().requests.clear();

                        let mut distinct = raster(2);
                        distinct.band_nodata = vec![Some(0.0), Some(1.0)];
                        let error = write(&distinct, "s3://bucket/out.tif", &options, strips).unwrap_err().to_string();
                        assert!(
                            error.starts_with("cannot write to 's3://bucket/out.tif'") && error.contains(".aux.xml"),
                            "{what}: {error}"
                        );
                        for name in ["s3://bucket", "s3://bucket/", "s3://bucket/dir/"] {
                            let error = write(&ds, name, &options, strips).unwrap_err().to_string();
                            assert!(error.contains("does not name a file"), "{what} {name}: {error}");
                        }
                        let mut abandoned = StripWriter::create(&ds, "s3://bucket/out.tif", &options).unwrap();
                        abandoned.write(RasterData::U16(vec![1; 70 * 20]), 20).unwrap();
                        drop(abandoned);
                        {
                            let mut b = bucket.lock().unwrap();
                            assert_eq!(b.requests, [], "{what}");
                            assert_eq!(b.objects["/bucket/out.tif"], old, "{what}");
                            b.refused.clear();
                            b.busy.insert("/bucket/out.tif".into());
                        }
                        write(&ds, "s3://bucket/out.tif", &options, strips).unwrap();
                        assert_ne!(bucket.lock().unwrap().objects["/bucket/out.tif"], old, "{what}");
                        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "{what}");
                    }
                }
            });
        });
    }
}
