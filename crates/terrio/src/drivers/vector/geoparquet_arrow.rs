//! GeoParquet read as the Arrow record batches the file holds, without converting them to
//! features: the attribute columns keep their Arrow types (structs, lists and maps included), and
//! the geometry columns keep their encoding (WKB or GeoArrow native), tagged as GeoArrow extension
//! types with their CRS, as GDAL's Arrow stream interface hands them out (GDAL 3.13.3's Parquet
//! driver).
//!
//! The row groups are decoded in parallel, a window of as many as there are threads at a time,
//! and their batches come out in the file's order: memory holds a window's batches, not the file.

use super::geoparquet::{covering_leaves, effective_geo, group_bboxes, perr};
use super::geoparquet_zstd::{self, SharedInput};
use crate::{Error, Result};
use arrow_array::cast::AsArray;
use arrow_array::{Array, ArrayRef, BooleanArray, RecordBatch, RecordBatchReader};
use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ParquetRecordBatchReaderBuilder, RowSelection};
use parquet::file::page_index::offset_index::PageLocation;
use parquet::file::reader::ChunkReader;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// What [`crate::arrow::open_geoparquet`] reads.
#[derive(Debug, Clone)]
pub struct GeoParquetReadOptions {
    /// The attribute columns to read, by name (the geometry columns are always read). By default
    /// all of them, without the bounding-box covering column.
    pub columns: Option<Vec<String>>,
    /// Only the rows whose bounding box intersects `(min_x, min_y, max_x, max_y)`, in the file's
    /// CRS: whole row groups are skipped by covering or native geometry statistics, and rows by covering
    /// values (or by their geometries' bounding boxes without one). With a covering column, the
    /// other columns are fetched only for the row groups with rows in the rectangle. A remote read
    /// of a file larger than its cache (`TERRIO_HTTP_CACHE_SIZE`) and with a sound offset index
    /// also fetches only the pages of those rows; a local read reads the pages it decodes. An inverted
    /// rectangle (its corners swapped) is taken by its corners' extent.
    pub bbox: Option<(f64, f64, f64, f64)>,
    /// The most rows in a batch.
    pub batch_size: usize,
}

impl Default for GeoParquetReadOptions {
    fn default() -> Self {
        Self { columns: None, bbox: None, batch_size: 65536 }
    }
}

/// Decodes the rows of a row group (all of them, or a selection) into record batches.
pub(crate) type DecodeGroup = Box<dyn Fn(usize, Option<RowSelection>) -> Result<Vec<RecordBatch>> + Send + Sync>;

/// Whether `pages` (a column chunk's offset index) describe the chunk at `start` of `len` bytes: its
/// data pages laid end to end, the last ending where the chunk does, and a dictionary page, if
/// any, before the first. An index that does not is wrong, or the chunk holds more than pages.
pub(crate) fn pages_fill_chunk(pages: &[PageLocation], start: u64, len: u64) -> bool {
    let (Some(first), Some(last)) = (pages.first(), pages.last()) else { return false };
    let at = |p: &PageLocation| match (u64::try_from(p.offset), u64::try_from(p.compressed_page_size)) {
        (Ok(offset), Ok(size)) if size > 0 => offset.checked_add(size).map(|end| (offset, end)),
        _ => None,
    };
    let (Some((first_start, _)), Some((_, last_end))) = (at(first), at(last)) else { return false };
    first_start >= start
        && start.checked_add(len) == Some(last_end)
        && pages.windows(2).all(|w| matches!((at(&w[0]), at(&w[1])), (Some((_, end)), Some((next, _))) if end == next))
}

/// Announces the byte ranges `(offset, length)` about to be read, to a reader that fetches them
/// (a remote file's block cache), with the most bytes worth announcing at once.
pub(crate) type Prefetcher = (Box<dyn Fn(&[(u64, u64)]) -> Result<()> + Send + Sync>, u64);

/// The rows of a row group an attribute predicate keeps, within the rows given (`None`: all), with
/// their feature ids; `None` when it keeps none. See [`GroupWindows::set_predicate`].
pub(crate) type SelectRows = Box<dyn FnMut(usize, Option<RowSelection>) -> Result<Option<(RowSelection, Vec<u64>)>> + Send>;

/// An attribute predicate that chooses the rows of the row groups as the windows reach them.
struct Predicate {
    /// The byte ranges of the column chunks the predicate reads, in each row group of the file.
    ranges: Vec<Vec<(u64, u64)>>,
    select: SelectRows,
    /// The row groups at the front of the queue whose rows were chosen.
    chosen: usize,
    /// Whether rows were chosen in some row group already.
    started: bool,
    /// Whether every row group of the last choice kept rows: the next one then announces the
    /// columns read with the predicate's, in one round trip rather than two.
    all_kept: bool,
    /// The feature ids of the rows chosen, not yet taken (see [`GroupWindows::take_fids`]).
    fids: Vec<u64>,
}

/// The record batches of a GeoParquet file, read as they are asked for: see the
/// documentation of [`crate::arrow::open_geoparquet`]. An [`arrow_array::RecordBatchReader`].
pub struct GeoParquetBatches {
    schema: SchemaRef,
    windows: GroupWindows,
    failed: bool,
}

impl std::fmt::Debug for GeoParquetBatches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeoParquetBatches").field("schema", &self.schema).field("row_groups_left", &self.windows.groups.len()).finish()
    }
}

/// The most decoded (uncompressed) bytes of the row groups of a window, but for its first: memory
/// holds a window, however many threads decode it.
const DECODED_WINDOW_BYTES: u64 = 512 << 20;

/// A predicate's choice of row groups announced with their other columns takes at most the
/// prefetcher's budget divided by this (8 MiB of the default 64 MiB cache), or a window's row
/// groups when they take more: such a choice may fetch the other columns of row groups that then
/// keep no row. The windows' own read-ahead grows to the whole budget ([`GroupWindows::next`]).
const READ_AHEAD_SHARE: u64 = 4;

/// The row groups of a file decoded in parallel, a window at a time, and their batches handed out
/// in the file's order: as many row groups at once as there are threads, within the bytes the
/// prefetcher takes at once. Memory holds a window's batches, not the file. The prefetcher is
/// told of the column chunks ahead of the windows (see [`GroupWindows::next`]).
pub(crate) struct GroupWindows {
    /// The row groups left, with the rows to read of each (all by default).
    groups: VecDeque<(usize, Option<RowSelection>)>,
    ready: VecDeque<RecordBatch>,
    decode: DecodeGroup,
    /// The byte ranges of the column chunks read in each row group of the file.
    ranges: Vec<Vec<(u64, u64)>>,
    /// The bytes of the file's column chunks.
    file_bytes: u64,
    /// The file's metadata, whose offset index (when it has one) locates the pages of those
    /// column chunks, and the leaf columns of the chunks, in the order of `ranges`.
    meta: Option<Arc<parquet::file::metadata::ParquetMetaData>>,
    leaves: Vec<usize>,
    /// The bytes the columns read take decoded (uncompressed), in each row group of the file.
    decoded: Vec<u64>,
    prefetch: Option<Prefetcher>,
    /// The row groups at the front of `groups` whose column chunks were announced.
    announced: usize,
    /// The bytes of the column chunks last announced.
    ahead: u64,
    /// Set once a read-ahead failed: windows are then announced alone.
    no_read_ahead: bool,
    /// The caller's options and STAC asset policy, for the threads that read.
    context: crate::stac::AssetReadContext,
    window: usize,
    /// Set once a window failed: its row groups are gone, so no later window is read.
    failed: bool,
    predicate: Option<Predicate>,
}

impl GroupWindows {
    /// The pending groups and selections before any batches are requested.
    pub(crate) fn pending(&self) -> Vec<(usize, Option<RowSelection>)> {
        self.groups.iter().cloned().collect()
    }

    /// Replaces the unread queue after predicate pushdown, before decoding starts.
    pub(crate) fn select_groups(&mut self, groups: Vec<(usize, Option<RowSelection>)>) {
        debug_assert!(self.ready.is_empty(), "select groups before decoding batches");
        self.groups = groups.into();
        (self.announced, self.ahead) = (0, 0);
    }

    /// Decodes `groups` with `decode`; `ranges` are the byte ranges each row group of the file
    /// reads, announced to `prefetch` ahead of the windows (see [`Self::next`]). The caller's
    /// options and asset policy are those of the thread that calls this.
    pub(crate) fn new(
        groups: impl IntoIterator<Item = (usize, Option<RowSelection>)>,
        decode: DecodeGroup,
        meta: &Arc<parquet::file::metadata::ParquetMetaData>,
        mask: &ProjectionMask,
        prefetch: Option<Prefetcher>,
    ) -> Self {
        let mut windows = Self {
            groups: groups.into_iter().collect(),
            ready: VecDeque::new(),
            decode,
            ranges: Vec::new(),
            file_bytes: 0,
            meta: None,
            leaves: Vec::new(),
            decoded: Vec::new(),
            prefetch,
            announced: 0,
            ahead: 0,
            no_read_ahead: false,
            context: crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current()),
            window: crate::par::threads().max(1),
            failed: false,
            predicate: None,
        };
        windows.set_mask(meta, mask);
        windows
    }

    /// Takes the row groups to read the columns of `mask` from now on, as their decoder does:
    /// the ranges announced and the decoded bytes of a window. `false`, changing nothing, when
    /// batches decoded with the earlier columns are held.
    pub(crate) fn set_mask(&mut self, meta: &Arc<parquet::file::metadata::ParquetMetaData>, mask: &ProjectionMask) -> bool {
        if !self.ready.is_empty() {
            return false;
        }
        let read =
            |rg: &parquet::file::metadata::RowGroupMetaData| (0..rg.num_columns()).filter(|&i| mask.leaf_included(i)).collect::<Vec<_>>();
        self.ranges = meta.row_groups().iter().map(|rg| read(rg).into_iter().map(|i| rg.column(i).byte_range()).collect()).collect();
        self.leaves = (0..meta.row_groups().first().map_or(0, |rg| rg.num_columns())).filter(|&i| mask.leaf_included(i)).collect();
        self.meta = Some(meta.clone());
        self.file_bytes = meta.row_groups().iter().fold(0u64, |t, rg| t.saturating_add(rg.compressed_size().max(0) as u64));
        self.decoded = meta
            .row_groups()
            .iter()
            .map(|rg| read(rg).into_iter().fold(0u64, |t, i| t.saturating_add(rg.column(i).uncompressed_size().max(0) as u64)))
            .collect();
        (self.announced, self.ahead) = (0, 0);
        true
    }

    /// Announces the column chunks of the row groups to `prefetch` from now on, ahead of the
    /// windows that decode them (see [`Self::next`]).
    pub(crate) fn set_prefetcher(&mut self, prefetch: Prefetcher) {
        self.prefetch = Some(prefetch);
        (self.announced, self.ahead) = (0, 0);
    }

    /// Reads only the rows `select` keeps from now on, chosen a few row groups at a time as the
    /// windows reach them; `ranges` are the byte ranges of the column chunks it reads in each row
    /// group of the file. With a prefetcher, the predicate's chunks are announced first, alone,
    /// so that the other columns of a row group without a row to read are not fetched; once every
    /// row group of a choice kept rows, the next choice announces them with the other columns,
    /// in one round trip and requests that span row groups, as a read without a predicate does.
    /// Such a choice fetches the other columns of its row groups that then keep no row (at most a
    /// window's row groups or the read-ahead share of the budget), and the next choice announces
    /// the predicate's chunks alone again. A predicate set earlier still applies: a row is read
    /// when both keep it.
    pub(crate) fn set_predicate(&mut self, mut ranges: Vec<Vec<(u64, u64)>>, mut select: SelectRows) {
        debug_assert!(self.ready.is_empty(), "set a predicate before decoding batches");
        if let Some(mut earlier) = self.predicate.take() {
            for (group, more) in ranges.iter_mut().zip(earlier.ranges) {
                group.extend(more);
            }
            select = Box::new(move |g, rows| match (earlier.select)(g, rows)? {
                Some((rows, _)) => select(g, Some(rows)),
                None => Ok(None),
            });
        }
        self.predicate = Some(Predicate { ranges, select, chosen: 0, started: false, all_kept: false, fids: Vec::new() });
        (self.announced, self.ahead) = (0, 0);
    }

    /// The feature ids of the rows the predicate chose since the last call, in the order their
    /// batches come out (none without a predicate).
    pub(crate) fn take_fids(&mut self) -> Vec<u64> {
        self.predicate.as_mut().map(|p| std::mem::take(&mut p.fids)).unwrap_or_default()
    }

    /// Chooses the rows of the row groups at the front of the queue with the predicate, when
    /// none chosen are left, and returns how many front row groups have their rows chosen (all
    /// without a predicate). A first choice takes a window's row groups; later ones as many as
    /// the prefetcher's budget takes of the predicate's chunks, or, after a choice that kept
    /// rows in all its row groups, of all the columns read within a share of the budget
    /// ([`READ_AHEAD_SHARE`]); a window's row groups at least.
    fn choose_rows(&mut self) -> Result<usize> {
        let Some(p) = &self.predicate else { return Ok(self.groups.len()) };
        if p.chosen > 0 {
            return Ok(p.chosen);
        }
        let budget = self.prefetch.as_ref().map(|f| f.1);
        let mut together = p.all_kept && budget.is_some() && !self.no_read_ahead;
        // The ranges announced for a row group: the predicate's chunks, and the other columns'.
        let group_ranges = |g: usize, together: bool| {
            let mut ranges: Vec<(u64, u64)> = p.ranges[g].iter().chain(if together { &self.ranges[g][..] } else { &[] }).copied().collect();
            // The predicate's chunks are among the columns read when it reads output columns.
            ranges.sort_unstable();
            ranges.dedup();
            ranges
        };
        let bytes = |g: usize| group_ranges(g, together).iter().fold(0u64, |t, r| t.saturating_add(r.1));
        let limit = match budget {
            Some(b) if together => b / READ_AHEAD_SHARE,
            Some(b) if p.started => b,
            _ => 0,
        };
        let (mut count, mut size) = (0, 0u64);
        while count < self.groups.len() && (count < self.window || size.saturating_add(bytes(self.groups[count].0)) <= limit) {
            size = size.saturating_add(bytes(self.groups[count].0));
            count += 1;
        }
        let ranges =
            |together: bool| -> Vec<(u64, u64)> { self.groups.range(..count).flat_map(|(g, _)| group_ranges(*g, together)).collect() };
        // A failed announcement of the other columns loses only their read-ahead, as a window's
        // does: the predicate's chunks are announced alone, and so are the windows after it.
        if let Err(e) = self.prefetch(&mut ranges(together)) {
            if !together {
                return Err(e);
            }
            together = false;
            self.prefetch(&mut ranges(false))?;
            self.no_read_ahead = true;
        }
        let _scope = self.context.enter()?;
        let p = self.predicate.as_mut().expect("a predicate");
        let mut kept = Vec::with_capacity(count);
        for (g, rows) in self.groups.drain(..count) {
            if let Some((rows, fids)) = (p.select)(g, rows)? {
                kept.push((g, Some(rows)));
                p.fids.extend(fids);
            }
        }
        (p.chosen, p.started, p.all_kept) = (kept.len(), true, kept.len() == count);
        // The chunks of the row groups kept were announced with the predicate's, or are not yet;
        // the read-ahead grows from the bytes of the row groups kept, or from none.
        if together {
            let read = |g: usize| self.ranges[g].iter().fold(0u64, |t, r| t.saturating_add(r.1));
            (self.announced, self.ahead) = (kept.len(), kept.iter().fold(0u64, |t, (g, _)| t.saturating_add(read(*g))));
        } else {
            (self.announced, self.ahead) = (0, 0);
        }
        for group in kept.into_iter().rev() {
            self.groups.push_front(group);
        }
        Ok(p.chosen)
    }

    /// Announces `ranges`, sorted in place, to the prefetcher, when there is one, which fetches
    /// them together.
    pub(crate) fn prefetch(&self, ranges: &mut [(u64, u64)]) -> Result<()> {
        let Some((prefetch, _)) = &self.prefetch else { return Ok(()) };
        ranges.sort_unstable();
        let _scope = self.context.enter()?;
        prefetch(ranges)
    }

    /// Whether the ranges announced are the pages of the rows read, not whole column chunks: with
    /// a prefetcher, when the file is larger than the cache it fills. A file the cache holds
    /// is better announced whole: its chunks stay cached for the reads after, as whole chunks
    /// did, which fetched them in fewer requests (a smaller file's 16 bboxes took 1.0 s instead of
    /// 0.57 s fetching pages), where in a larger file the chunks are evicted before a later read
    /// reaches them and the pages are the bytes the read needs.
    fn narrows(&self) -> bool {
        self.prefetch.as_ref().is_some_and(|p| self.file_bytes > p.1.saturating_mul(2))
    }

    /// The byte ranges read in row group `g` when only the rows of `rows` are (all by default): the
    /// pages of the column chunks that hold them, with a dictionary page, when the file has a
    /// sound offset index and [`Self::narrows`]; whole column chunks otherwise.
    fn read_ranges(&self, g: usize, rows: Option<&RowSelection>) -> Vec<(u64, u64)> {
        let (Some(rows), Some(meta)) = (rows, &self.meta) else { return self.ranges[g].clone() };
        if !self.narrows() {
            return self.ranges[g].clone();
        }
        let index = meta.page_index_for_row_group(g);
        let mut out = Vec::with_capacity(self.ranges[g].len());
        for (k, &(start, len)) in self.ranges[g].iter().enumerate() {
            let pages = self.leaves.get(k).and_then(|&leaf| index.offset_index(leaf)).map_or(&[][..], |o| o.page_locations().as_slice());
            // An index that does not describe its chunk is not trusted: the whole chunk is announced.
            if !pages_fill_chunk(pages, start, len) {
                out.push((start, len));
                continue;
            }
            // The pages of the rows and the dictionary page before them, those next to each other
            // as one range.
            let first = pages[0].offset as u64;
            let dictionary = (first > start).then_some(first - start).map(|n| start..start + n);
            let mut merged: Vec<std::ops::Range<u64>> = Vec::new();
            for r in dictionary.into_iter().chain(rows.scan_ranges(pages)) {
                match merged.last_mut() {
                    Some(last) if last.end == r.start => last.end = r.end,
                    _ => merged.push(r),
                }
            }
            out.extend(merged.into_iter().map(|r| (r.start, r.end - r.start)));
        }
        out
    }

    /// The byte ranges read in the row groups left (see [`Self::read_ranges`]).
    pub(crate) fn ranges_left(&self) -> Vec<(u64, u64)> {
        self.groups.iter().flat_map(|(g, rows)| self.read_ranges(*g, rows.as_ref())).collect()
    }

    /// The next batch, decoding the next window of row groups when the batches held are out. After
    /// an error, every call fails: the rest of the file would be read without the failed window.
    ///
    /// A window whose row groups were not all announced to the prefetcher announces them with
    /// the row groups after it, up to twice the bytes of the last announcement, within the
    /// prefetcher's budget (half the block cache) or the window's own bytes, whichever is larger:
    /// a remote file read whole takes a few round trips rather than one a window, and a reader
    /// that stops early has fetched at most about twice the row groups it decoded. The bytes of an
    /// announcement arrive while the block cache is full, so they add up to the budget to a read's
    /// peak memory.
    pub(crate) fn next(&mut self) -> Result<Option<RecordBatch>> {
        if self.failed {
            return Err(perr(&"an earlier read of this file failed"));
        }
        let next = self.next_window();
        self.failed = next.is_err();
        next
    }

    fn next_window(&mut self) -> Result<Option<RecordBatch>> {
        while self.ready.is_empty() && !self.groups.is_empty() {
            // The row groups whose rows are chosen, all of them without a predicate.
            let chosen = self.choose_rows()?;
            if chosen == 0 {
                continue;
            }
            // Footer lengths, saturated: a corrupt footer's cannot overflow.
            // The pages of a row group's selected rows, not its whole column chunks, when the file
            // has an offset index.
            let bytes = |i: usize| {
                let (g, rows) = &self.groups[i];
                self.read_ranges(*g, rows.as_ref()).iter().fold(0u64, |t, r| t.saturating_add(r.1))
            };
            let budget = self.prefetch.as_ref().map_or(u64::MAX, |p| p.1);
            // within the bytes the prefetcher takes at once and the decoded bytes a window holds
            // (sums checked: a row group whose sum overflows goes to the next window).
            let (mut n, mut total, mut decoded) = (0, 0u64, 0u64);
            while n < self.window.min(chosen) {
                let g = self.groups[n].0;
                let (t, d) = (total.checked_add(bytes(n)), decoded.checked_add(self.decoded[g]));
                if n > 0 && !(t.is_some_and(|t| t <= budget) && d.is_some_and(|d| d <= DECODED_WINDOW_BYTES)) {
                    break;
                }
                (total, decoded) = (t.unwrap_or(u64::MAX), d.unwrap_or(u64::MAX));
                n += 1;
            }
            if self.prefetch.is_some() && self.announced < n {
                // From the window's first row group: the cache keeps the blocks a prefetch
                // covers, so those announced earlier stay until they are decoded.
                let limit = match self.no_read_ahead {
                    true => total,
                    false => self.ahead.saturating_mul(2).clamp(total, budget.max(total)),
                };
                let (mut end, mut size) = (0, 0u64);
                while end < chosen && (end < n || size.saturating_add(bytes(end)) <= limit) {
                    size = size.saturating_add(bytes(end));
                    end += 1;
                }
                let ranges = |upto: usize| -> Vec<(u64, u64)> {
                    self.groups.range(..upto).flat_map(|(g, rows)| self.read_ranges(*g, rows.as_ref())).collect()
                };
                // A failed read-ahead fails only the reads of its row groups: the window is
                // announced alone again, and so are the windows after it.
                if let Err(e) = self.prefetch(&mut ranges(end)) {
                    if end == n {
                        return Err(e);
                    }
                    let mut alone = ranges(n);
                    (end, size, self.no_read_ahead) = (n, total, true);
                    self.prefetch(&mut alone)?;
                }
                (self.announced, self.ahead) = (end, size);
            }
            self.announced = self.announced.saturating_sub(n);
            if let Some(p) = &mut self.predicate {
                p.chosen -= n;
            }
            let window: Vec<(usize, Option<RowSelection>)> = self.groups.drain(..n).collect();
            let (decode, context) = (&self.decode, &self.context);
            for batches in crate::par::map_range_coarse(n, |i| {
                let _scope = context.enter()?;
                decode(window[i].0, window[i].1.clone())
            }) {
                self.ready.extend(batches?);
            }
            // A remote read holds the responses of its read-ahead beside the decoded row groups; a local
            // one gains little from the trim, which costs it 5-15% of a short read.
            if self.prefetch.is_some() {
                crate::ops::zonal::release_freed_memory();
            }
        }
        Ok(self.ready.pop_front())
    }
}

impl GeoParquetBatches {
    /// Opens the file `input` holds; `prefetch` is told the column chunks of the row groups ahead
    /// of the windows that decode them (see [`GroupWindows::next`]).
    pub(crate) fn open<R: ChunkReader + 'static>(input: R, options: &GeoParquetReadOptions, prefetch: Option<Prefetcher>) -> Result<Self> {
        let bbox = options.bbox.map(super::corners_extent);
        let input = SharedInput(Arc::new(input));
        // With the offset index, when the file has a sound one: rows a filter leaves out skip whole
        // pages.
        let footer = Arc::new(parquet::file::metadata::ParquetMetaDataReader::new().parse_and_finish(&input).map_err(|e| perr(&e))?);
        let every_group: Vec<usize> = (0..footer.num_row_groups()).collect();
        let footer = super::geoparquet::with_offset_index(footer, &input, &every_group);
        let meta = ArrowReaderMetadata::try_new(footer, Default::default()).map_err(|e| perr(&e))?;
        let pmeta = meta.metadata().clone();
        let file_schema = meta.schema().clone();
        let geo = effective_geo(&pmeta);
        let geo_columns: HashMap<String, Value> =
            geo["columns"].as_object().map(|c| c.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
        let primary = geo["primary_column"].as_str().unwrap_or("geometry").to_string();
        let primary_col = geo_columns.get(&primary).cloned().unwrap_or(Value::Null);
        let covering = primary_col["covering"]["bbox"].as_object().and_then(|c| {
            let member = |k: &str| -> Option<(String, String)> {
                let p = c.get(k)?.as_array()?;
                Some((p.first()?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string()))
            };
            let m = [member("xmin")?, member("ymin")?, member("xmax")?, member("ymax")?];
            // the four members of one struct column, as the specification has them
            m.iter().all(|(c, _)| *c == m[0].0).then(|| (m[0].0.clone(), m.map(|(_, n)| n)))
        });
        let index = |name: &str| file_schema.fields().iter().position(|f| f.name() == name);
        // Resolve names before projecting so a generated name selects the same physical
        // column whether it is read alone or with all the other attributes.
        let names = super::unique_column_names(file_schema.fields().iter().map(|f| f.name().clone()).collect());
        let named_fields: Vec<Field> = file_schema.fields().iter().zip(names).map(|(f, name)| f.as_ref().clone().with_name(name)).collect();
        let exact_names: std::collections::HashSet<&str> = named_fields.iter().map(|f| f.name().as_str()).collect();

        // The output columns, in the file's order: the geometry columns, and the attributes asked
        // for (by default all but the covering column).
        // Exact resolved names win; otherwise names match without case, and `name.member`
        // names the struct column `name` when it has that member (see `names_field`).
        if let Some(columns) = &options.columns
            && let Some(missing) = columns.iter().find(|c| !named_fields.iter().any(|f| names_field(f, c)))
        {
            return Err(Error::InvalidArgument(format!("no column named {missing:?} in the file")));
        }
        let wanted: Vec<usize> = (0..file_schema.fields().len())
            .filter(|&i| {
                let field = file_schema.field(i);
                geo_columns.contains_key(field.name())
                    || match &options.columns {
                        Some(columns) => columns.iter().any(|c| {
                            if exact_names.contains(c.as_str()) { named_fields[i].name() == c } else { names_field(&named_fields[i], c) }
                        }),
                        None => covering.as_ref().is_none_or(|(c, _)| c != field.name()),
                    }
            })
            .collect();
        let geom_index = index(&primary).filter(|_| !geo.is_null());
        let is_non_planar = primary_col["edges"].as_str().is_some_and(|e| !e.eq_ignore_ascii_case("planar"));
        let filter = bbox.map(|rect| {
            if is_non_planar {
                return (rect, Filter::None);
            }
            match covering.clone().filter(|(c, _)| index(c).is_some()) {
                Some((c, members)) => (rect, Filter::Covering(c, members)),
                None => (rect, geom_index.map_or(Filter::None, |g| Filter::Geometry(file_schema.field(g).name().clone()))),
            }
        });
        let geometry_filter = (!is_non_planar).then(|| geom_index.map(|g| Filter::Geometry(file_schema.field(g).name().clone()))).flatten();
        let mut read: Vec<usize> = wanted.clone();
        if let Some((_, Filter::Covering(c, _) | Filter::Geometry(c))) = &filter {
            read.extend(index(c));
        }
        read.sort_unstable();
        read.dedup();
        let descr = pmeta.file_metadata().schema_descr_ptr();
        let mask = ProjectionMask::roots(&descr, read.iter().copied());
        // With a covering column, a first pass reads it alone to select the rows, and the second
        // reads the columns handed out, of those rows only.
        let (cover_mask, main_mask) = match &filter {
            Some((_, Filter::Covering(c, _))) => {
                (Some(ProjectionMask::roots(&descr, index(c))), ProjectionMask::roots(&descr, wanted.iter().copied()))
            }
            _ => (None, mask),
        };
        // A projected batch is in source-root order, even when names repeat. The covering
        // pass reads only the wanted roots; otherwise filtering can add another root.
        let main_roots = if cover_mask.is_some() { &wanted } else { &read };
        let output_indices: Vec<usize> = wanted.iter().map(|i| main_roots.binary_search(i).expect("wanted root is read")).collect();

        // The output schema: the file's fields, the geometry columns tagged as GeoArrow.
        let fields: Vec<Field> = wanted
            .iter()
            .map(|&i| {
                let f = file_schema.field(i);
                match geo_columns.get(f.name()) {
                    Some(col) => geoarrow_field(f, col).with_name(named_fields[i].name()),
                    None => named_fields[i].clone(),
                }
            })
            .collect();
        let mut schema_meta = file_schema.metadata().clone();
        if !wanted.iter().any(|&i| covering.as_ref().is_some_and(|(c, _)| c == file_schema.field(i).name())) {
            // the covering column is not handed out: neither is its description
            let mut geo = geo.clone();
            if let Some(cols) = geo["columns"].as_object_mut() {
                cols.values_mut().filter_map(Value::as_object_mut).for_each(|c| {
                    c.remove("covering");
                });
            }
            if !geo.is_null() {
                schema_meta.insert("geo", geo.to_string());
            }
        }
        let schema = Arc::new(Schema::new_with_metadata(fields, schema_meta));

        // The row groups whose statistics may hold rows in the rectangle. Skip planar pruning for
        // non-planar (spherical / Geography) edges, which can bow outside planar vertex bounds.
        let groups: Vec<usize> = if is_non_planar {
            (0..pmeta.num_row_groups()).collect()
        } else {
            let leaves = covering_leaves(&pmeta, &geo);
            let bboxes = group_bboxes(&pmeta, leaves);
            (0..pmeta.num_row_groups())
                .filter(|&g| match (bbox, bboxes[g]) {
                    (Some((x0, y0, x1, y1)), Some(b)) => b[0] <= x1 && b[2] >= x0 && b[1] <= y1 && b[3] >= y0,
                    _ => true,
                })
                .collect()
        };

        let batch_size = options.batch_size.max(1);
        let out = schema.clone();
        let encoding = super::geoparquet::geo_encoding(&primary_col);
        let (window_meta, window_mask) = (pmeta.clone(), main_mask.clone());
        let read_meta = pmeta.clone();
        let read_group = move |g: usize, mask: &ProjectionMask, selection: Option<RowSelection>| {
            if geoparquet_zstd::has_zstd(&read_meta, &[g], mask) {
                geoparquet_zstd::reader(input.clone(), &read_meta, &file_schema, mask.clone(), vec![g], selection, batch_size)
            } else {
                let mut b = ParquetRecordBatchReaderBuilder::new_with_metadata(input.clone(), meta.clone())
                    .with_row_groups(vec![g])
                    .with_projection(mask.clone())
                    .with_batch_size(batch_size);
                if let Some(selection) = selection {
                    b = b.with_row_selection(selection);
                }
                b.build()
            }
            .map_err(|e| perr(&e))
        };
        // With a covering column, the covering column of the row groups is read first, alone, to
        // select their rows in the rectangle: the other columns of a row group with none are not
        // fetched. Its chunks are announced to the prefetcher as many row groups at a time as its
        // budget takes (one when it is larger), and decoded in parallel. Every row group announced
        // is decoded at once, as a window's own row groups are: the whole budget saves request
        // rounds for a little more peak memory, which the budget bounds. A failed
        // announcement only loses the prefetch: the reads fetch the chunks.
        let queue: Vec<(usize, Option<RowSelection>)> = match (&cover_mask, &filter) {
            (Some(cover), Some((rect, f))) => {
                let select = |g: usize| -> Result<Option<RowSelection>> {
                    let mut keep = Vec::new();
                    for batch in read_group(g, cover, None)? {
                        keep.push(f.rows(&batch.map_err(|e| perr(&e))?, *rect, &encoding)?);
                    }
                    Ok(keep.iter().any(|k| k.true_count() > 0).then(|| RowSelection::from_filters(&keep)))
                };
                let chunks = |g: usize| {
                    let rg = pmeta.row_group(g);
                    (0..rg.num_columns()).filter(|&i| cover.leaf_included(i)).map(|i| rg.column(i).byte_range()).collect::<Vec<_>>()
                };
                let budget = prefetch.as_ref().map_or(u64::MAX, |p| p.1);
                let mut announce = prefetch.as_ref().map(|p| &p.0);
                let context = crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current());
                let mut queue = Vec::new();
                let mut rest = groups.as_slice();
                while !rest.is_empty() {
                    let mut ranges = chunks(rest[0]);
                    let (mut n, mut total) = (1, ranges.iter().fold(0u64, |t, r| t.saturating_add(r.1)));
                    while let Some(&g) = rest.get(n) {
                        let more = chunks(g);
                        total = total.saturating_add(more.iter().fold(0u64, |t, r| t.saturating_add(r.1)));
                        if total > budget {
                            break;
                        }
                        ranges.extend(more);
                        n += 1;
                    }
                    if let Some(prefetch) = announce {
                        ranges.sort_unstable();
                        if prefetch(&ranges).is_err() {
                            announce = None;
                        }
                    }
                    let (span, next) = rest.split_at(n);
                    let selections = crate::par::map_range_coarse(n, |i| {
                        let _scope = context.enter()?;
                        select(span[i])
                    });
                    for (&g, rows) in span.iter().zip(selections) {
                        if let Some(rows) = rows? {
                            queue.push((g, Some(rows)));
                        }
                    }
                    rest = next;
                }
                queue
            }
            _ => groups.into_iter().map(|g| (g, None)).collect(),
        };
        let decode: DecodeGroup = Box::new(move |g, selection| {
            let err = |e: &dyn std::fmt::Display| perr(e);
            // Without a selection, a filter keeps the rows of each batch.
            let selected = selection.is_some();
            let mut batches = Vec::new();
            for batch in read_group(g, &main_mask, selection)? {
                let batch = batch.map_err(|e| err(&e))?;
                // Rows picked by their covering bounding box must also meet the rectangle by
                // their geometry's own, as GDAL tests it: a Float32 covering can touch a
                // rectangle that its geometry does not.
                let keep = match (&filter, &geometry_filter) {
                    (Some((rect, f)), _) if !selected => Some(f.rows(&batch, *rect, &encoding)?),
                    (Some((rect, Filter::Covering(..))), Some(g)) => Some(g.rows(&batch, *rect, &encoding)?),
                    _ => None,
                };
                let columns: Vec<ArrayRef> = output_indices
                    .iter()
                    .map(|&i| batch.columns().get(i).cloned().ok_or_else(|| err(&"a column not read")))
                    .collect::<Result<_>>()?;
                let projected = RecordBatch::try_new(out.clone(), columns).map_err(|e| err(&e))?;
                let projected = match keep {
                    Some(keep) => arrow_select::filter::filter_record_batch(&projected, &keep).map_err(|e| err(&e))?,
                    None => projected,
                };
                if projected.num_rows() > 0 {
                    batches.push(projected);
                }
            }
            Ok(batches)
        });
        let windows = GroupWindows::new(queue, decode, &window_meta, &window_mask, prefetch);
        Ok(Self { schema, windows, failed: false })
    }
}

impl Iterator for GeoParquetBatches {
    type Item = std::result::Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        match self.windows.next() {
            Ok(b) => b.map(Ok),
            Err(e) => {
                self.failed = true;
                Some(Err(ArrowError::ExternalError(Box::new(e))))
            }
        }
    }
}

impl RecordBatchReader for GeoParquetBatches {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

/// How the rows in a rectangle are found.
enum Filter {
    /// By the members `[xmin, ymin, xmax, ymax]` of the covering column of this name.
    Covering(String, [String; 4]),
    /// By the bounding boxes of the geometries of the column of this name.
    Geometry(String),
    /// Not at all: the file has no geometry.
    None,
}

impl Filter {
    /// Which rows of `batch` are in `rect`.
    fn rows(&self, batch: &RecordBatch, (x0, y0, x1, y1): (f64, f64, f64, f64), encoding: &str) -> Result<BooleanArray> {
        match self {
            Filter::Covering(c, members) => {
                let Some(s) = batch.column_by_name(c).and_then(|a| a.as_struct_opt()) else {
                    return Err(perr(&"the covering column is not a struct"));
                };
                let member = |m: &str| -> Result<Vec<f64>> {
                    let a = s.column_by_name(m).ok_or_else(|| perr(&format!("no covering member {m}")))?;
                    floats(a.as_ref())
                };
                let (bx0, by0, bx1, by1) = (member(&members[0])?, member(&members[1])?, member(&members[2])?, member(&members[3])?);
                Ok((0..batch.num_rows())
                    .map(|i| Some(!s.is_null(i) && bx0[i] <= x1 && bx1[i] >= x0 && by0[i] <= y1 && by1[i] >= y0))
                    .collect())
            }
            Filter::Geometry(g) => {
                let a = batch.column_by_name(g).ok_or_else(|| perr(&"no geometry column"))?;
                let a = a.as_ref();
                let rect = (x0, y0, x1, y1);
                let keep: Vec<bool> = match (encoding, a.data_type()) {
                    ("wkb", DataType::Binary) => {
                        let a = a.as_binary::<i32>();
                        crate::par::map_range(a.len(), |i| !a.is_null(i) && wkb_meets(a.value(i), rect))
                    }
                    ("wkb", DataType::LargeBinary) => {
                        let a = a.as_binary::<i64>();
                        crate::par::map_range(a.len(), |i| !a.is_null(i) && wkb_meets(a.value(i), rect))
                    }
                    ("wkb", DataType::BinaryView) => {
                        let a = a.as_binary_view();
                        crate::par::map_range(a.len(), |i| !a.is_null(i) && wkb_meets(a.value(i), rect))
                    }
                    ("wkb", _) => crate::par::map_range(a.len(), |i| super::geoparquet::blob(a, i).is_some_and(|b| wkb_meets(b, rect))),
                    _ => crate::par::map_range(a.len(), |i| {
                        super::geoparquet::geometry(a, i, encoding).is_some_and(|g| super::geoparquet::geometry_meets(&g, rect))
                    }),
                };
                Ok(keep.into_iter().map(Some).collect())
            }
            Filter::None => Ok(BooleanArray::from(vec![true; batch.num_rows()])),
        }
    }
}

/// Whether the column `c` names the top-level field `field` of a file: by its name, or as a member
/// (`name.member`, at any depth) of a struct field that has that member.
fn names_field(field: &Field, c: &str) -> bool {
    let name = field.name();
    c.eq_ignore_ascii_case(name)
        || (crate::stream::is_or_under(c, name) && c.get(name.len() + 1..).is_some_and(|member| has_member(field.data_type(), member)))
}

/// Whether the struct type `data_type` has the member `path` (`a.b` for a member of a member),
/// matched without case.
fn has_member(data_type: &DataType, path: &str) -> bool {
    let DataType::Struct(children) = data_type else { return false };
    children.iter().any(|child| match path.split_once('.') {
        Some((head, rest)) => child.name().eq_ignore_ascii_case(head) && has_member(child.data_type(), rest),
        None => child.name().eq_ignore_ascii_case(path),
    })
}

/// The values of a covering member, as `f64`, with nulls as NaN in both read paths.
fn floats(a: &dyn Array) -> Result<Vec<f64>> {
    if matches!(a.data_type(), DataType::Float32 | DataType::Float64) {
        return Ok(super::geoparquet::f64_values(a));
    }
    Err(perr(&format!("a covering member of type {}", a.data_type())))
}

/// A geometry column's field, tagged with its GeoArrow extension type and its CRS (OGC:CRS84
/// when the GeoParquet metadata names none, as the specification says).
fn geoarrow_field(f: &Field, col: &Value) -> Field {
    let encoding = super::geoparquet::geo_encoding(col);
    let mut ext = serde_json::Map::new();
    match col.get("crs") {
        None => {
            ext.insert("crs".into(), Value::String("OGC:CRS84".into()));
        }
        Some(Value::Null) => {}
        Some(crs) => {
            ext.insert("crs".into(), crs.clone());
        }
    }
    if let Some(edges) = col.get("edges").filter(|e| matches!(e.as_str(), Some("spherical" | "vincenty" | "thomas" | "andoyer" | "karney")))
    {
        ext.insert("edges".into(), edges.clone());
    }
    let mut metadata = f.metadata().clone();
    metadata.insert(crate::arrow::EXTENSION_NAME, format!("geoarrow.{encoding}"));
    metadata.insert(crate::arrow::EXTENSION_METADATA, Value::Object(ext).to_string());
    f.clone().with_metadata(metadata)
}

/// The bounding box `[min_x, min_y, max_x, max_y]` of a WKB geometry (ISO or extended), read
/// iteratively without decoding it; `None` when it is empty or malformed.
#[cfg(test)]
pub(crate) fn wkb_bbox(b: &[u8]) -> Option<[f64; 4]> {
    let mut bb = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    wkb_visit(b, |_, leaf_bb| {
        if let Some(l) = leaf_bb {
            bb[0] = bb[0].min(l[0]);
            bb[1] = bb[1].min(l[1]);
            bb[2] = bb[2].max(l[2]);
            bb[3] = bb[3].max(l[3]);
        }
    })?;
    (bb[0] <= bb[2] && bb[1] <= bb[3]).then_some(bb)
}

/// Whether a WKB geometry intersects `rect`, as GDAL 3.13.3's spatial filter tests it. Walks
/// nested collections iteratively without a recursion depth limit and only decodes individual
/// leaf geometries (Point, LineString, Polygon) whose bounding box straddles `rect`. A geometry
/// with curves, which the walk does not know, is decoded whole.
pub(super) fn wkb_meets(b: &[u8], rect: (f64, f64, f64, f64)) -> bool {
    let (x0, y0, x1, y1) = rect;
    let mut hit = false;
    let ok = wkb_visit(b, |leaf, leaf_bb| {
        if hit {
            return;
        }
        let Some(lb) = leaf_bb else { return };
        if lb[0] > x1 || lb[2] < x0 || lb[1] > y1 || lb[3] < y0 {
            return;
        }
        if lb[0] >= x0 && lb[2] <= x1 && lb[1] >= y0 && lb[3] <= y1 {
            hit = true;
            return;
        }
        if let Some(g) = super::wkb::from_wkb(leaf) {
            hit = super::geoparquet::geometry_meets(&g, rect);
        }
    });
    match ok {
        Some(()) => hit,
        None => super::wkb::from_wkb(b).is_some_and(|g| super::geoparquet::geometry_meets(&g, rect)),
    }
}

/// Visits every leaf WKB geometry (Point, LineString, Polygon) inside `b` iteratively, validating
/// nested Multi* / GeometryCollection headers along the way. Returns `None` if `b` is malformed.
fn wkb_visit(b: &[u8], mut f: impl FnMut(&[u8], Option<[f64; 4]>)) -> Option<()> {
    let mut at = 0usize;
    let mut remaining = 1usize;
    while remaining > 0 {
        remaining -= 1;
        let start = at;
        let le = match *b.get(at)? {
            0 => false,
            1 => true,
            _ => return None,
        };
        at += 1;
        let word = |at: &mut usize| -> Option<u32> {
            let s: [u8; 4] = b.get(*at..*at + 4)?.try_into().ok()?;
            *at += 4;
            Some(if le { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) })
        };
        let raw = word(&mut at)?;
        if raw & 0x2000_0000 != 0 {
            b.get(at..at + 4)?;
            at += 4; // an EWKB SRID
        }
        let code = raw & 0x0FFF_FFFF;
        let (kind, dims) = (code % 1000, code / 1000);
        let z = raw & 0x8000_0000 != 0 || dims == 1 || dims == 3;
        let m = raw & 0x4000_0000 != 0 || dims == 2 || dims == 3;
        let size = 8 * (2 + usize::from(z) + usize::from(m));
        let points = |at: &mut usize, n: u32, bb: &mut [f64; 4]| -> Option<()> {
            let end = at.checked_add((n as usize).checked_mul(size)?)?;
            let coords = b.get(*at..end)?;
            for p in coords.chunks_exact(size) {
                let f = |s: &[u8]| -> f64 {
                    let s: [u8; 8] = s.try_into().unwrap_or_default();
                    if le { f64::from_le_bytes(s) } else { f64::from_be_bytes(s) }
                };
                let (x, y) = (f(&p[0..8]), f(&p[8..16]));
                if !x.is_nan() && !y.is_nan() {
                    bb[0] = bb[0].min(x);
                    bb[1] = bb[1].min(y);
                    bb[2] = bb[2].max(x);
                    bb[3] = bb[3].max(y);
                }
            }
            *at = end;
            Some(())
        };
        match kind {
            1..=3 => {
                let mut bb = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
                match kind {
                    1 => points(&mut at, 1, &mut bb)?,
                    2 => {
                        let n = word(&mut at)?;
                        points(&mut at, n, &mut bb)?;
                    }
                    3 => {
                        for _ in 0..word(&mut at)? {
                            let n = word(&mut at)?;
                            points(&mut at, n, &mut bb)?;
                        }
                    }
                    _ => unreachable!(),
                }
                let leaf_bb = (bb[0] <= bb[2] && bb[1] <= bb[3]).then_some(bb);
                f(&b[start..at], leaf_bb);
            }
            4..=7 => {
                let n = word(&mut at)? as usize;
                remaining = remaining.checked_add(n)?;
                // Every nested WKB geometry is at least 5 bytes (byte order + 4-byte type).
                if remaining > (b.len() - at) / 5 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {

    /// The offset index is advisory. A bbox read still finds the same features when the data
    /// pages and footer are intact but one offset index cannot be decoded.
    #[cfg(remote)]
    #[test]
    fn feature_bbox_reads_fall_back_after_an_unreadable_offset_index() {
        let mut data = sparse_rows_file_in_pages(Some(25), false, true);
        let builder = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(data.clone())).unwrap();
        let text = builder.metadata().row_group(3).column(1);
        let start = text.offset_index_offset().unwrap() as usize;
        let end = start + text.offset_index_length().unwrap() as usize;
        data[start..end].fill(0xff);

        let mut local = tempfile::Builder::new().suffix(".parquet").tempfile().unwrap();
        std::io::Write::write_all(&mut local, &data).unwrap();
        let (base, _) = crate::http::test_server(data);
        let url = format!("{base}/paged.parquet");
        let options = crate::VectorOpenOptions { spatial_filter: Some((1510.0, -1.0, 1599.5, 1.0)), ..Default::default() };
        for source in [local.path().to_str().unwrap(), &url] {
            let layer = crate::open_vector(source, &options).unwrap().layers.remove(0);
            let ids_and_text: Vec<_> =
                layer.features.iter().map(|feature| (feature.fid, feature.get(&layer.schema, "text").unwrap().to_string())).collect();
            assert_eq!(ids_and_text, (1510..=1599).map(|i| (i, format!("{i:0>200}"))).collect::<Vec<_>>());
        }
    }

    /// A missing bound cannot match a rectangle through the Arrow covering filter (GDAL
    /// 3.13.3 reference); a complete covering of the same rectangle still matches.
    #[test]
    fn null_covering_members_do_not_match_a_rectangle() {
        use super::*;
        use arrow_array::{Float64Array, StructArray};
        let bounds = StructArray::from(vec![
            (Arc::new(Field::new("xmin", DataType::Float64, true)), Arc::new(Float64Array::from(vec![Some(0.), None])) as ArrayRef),
            (Arc::new(Field::new("ymin", DataType::Float64, false)), Arc::new(Float64Array::from(vec![0., 0.])) as ArrayRef),
            (Arc::new(Field::new("xmax", DataType::Float64, false)), Arc::new(Float64Array::from(vec![1., 1.])) as ArrayRef),
            (Arc::new(Field::new("ymax", DataType::Float64, false)), Arc::new(Float64Array::from(vec![1., 1.])) as ArrayRef),
        ]);
        let batch = RecordBatch::try_from_iter(vec![("bbox", Arc::new(bounds) as ArrayRef)]).unwrap();
        let filter = Filter::Covering("bbox".into(), ["xmin", "ymin", "xmax", "ymax"].map(String::from));
        let keep = filter.rows(&batch, (0., 0., 1., 1.), "point").unwrap();
        assert_eq!(keep.values().iter().collect::<Vec<_>>(), vec![true, false]);
    }

    use super::wkb_bbox;
    use crate::vector::{Coord, Geometry, Ring};

    #[test]
    fn repeated_columns_retain_positions_types_and_generated_selection_names() {
        // Python's test_vector_duplicate_columns.py also covers both bbox-filter paths.
        use super::{GeoParquetBatches, GeoParquetReadOptions};
        use arrow_array::{Int32Array, Int64Array, RecordBatch, RecordBatchReader, StringArray};
        use arrow_schema::{DataType, Field, Schema};
        use std::sync::Arc;
        let schema = Arc::new(Schema::new(vec![
            Field::new("count", DataType::Int64, true),
            Field::new("count", DataType::Int32, true),
            Field::new("COUNT_2", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![1, 4])),
                Arc::new(Int32Array::from(vec![2, 5])),
                Arc::new(StringArray::from(vec!["a", "b"])),
            ],
        )
        .unwrap();
        let mut bytes = Vec::new();
        let mut writer = parquet::arrow::ArrowWriter::try_new(&mut bytes, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        for columns in [None, Some(vec!["count_2".to_string()]), Some(vec!["COUNT_2".to_string()])] {
            let selected = columns.is_some();
            let selected_name = columns.as_ref().map(|names| names[0].clone());
            let options = GeoParquetReadOptions { columns, ..Default::default() };
            let mut reader = GeoParquetBatches::open(bytes::Bytes::from(bytes.clone()), &options, None).unwrap();
            let names: Vec<_> = reader.schema().fields().iter().map(|f| f.name().clone()).collect();
            assert_eq!(
                names,
                selected_name.clone().map_or_else(|| vec!["count".into(), "count_2".into(), "COUNT_2".into()], |name| vec![name])
            );
            let result = reader.next().unwrap().unwrap();
            if selected_name.as_deref() == Some("COUNT_2") {
                assert_eq!(result.column(0).as_any().downcast_ref::<StringArray>().unwrap().value(0), "a");
                continue;
            }
            let column = result.column_by_name("count_2").unwrap().as_any().downcast_ref::<Int32Array>().unwrap();
            assert_eq!(column.values().as_ref(), &[2, 5]);
            if !selected {
                assert_eq!(result.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().as_ref(), &[1, 4]);
                assert_eq!(result.column(2).as_any().downcast_ref::<StringArray>().unwrap().value(0), "a");
            }
        }
    }

    /// A remote file is read by range requests: its footer, then the column chunks asked for of
    /// the row groups whose statistics overlap the rectangle, not the whole file.
    #[cfg(remote)]
    #[test]
    fn reads_a_remote_file_by_its_column_chunks() {
        use crate::arrow::{GeoParquetReadOptions, open_geoparquet};
        use arrow_array::{BinaryArray, Float64Array, Int64Array, RecordBatch, StringArray, StructArray};
        use arrow_schema::{DataType, Field, Fields, Schema};
        use std::sync::Arc;
        // 4000 points along x, in row groups of 500, each row with 200 bytes of text.
        let n = 4000;
        let xs: Vec<f64> = (0..n).map(f64::from).collect();
        let coords = Fields::from(["xmin", "ymin", "xmax", "ymax"].map(|k| Field::new(k, DataType::Float64, false)).to_vec());
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("text", DataType::Utf8, false),
            Field::new("bbox", DataType::Struct(coords.clone()), false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let x = Arc::new(Float64Array::from(xs.clone()));
        let zero = Arc::new(Float64Array::from(vec![0.0; n as usize]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from_iter_values(0..i64::from(n))),
                Arc::new(StringArray::from_iter_values((0..n).map(|i| format!("{i:0>200}")))),
                Arc::new(StructArray::new(coords, vec![x.clone(), zero.clone(), x, zero], None)),
                Arc::new(BinaryArray::from_iter_values(xs.iter().map(|&x| Geometry::point(x, 0.0).to_wkb()))),
            ],
        )
        .unwrap();
        let geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry", "columns": {"geometry": {
            "encoding": "WKB", "geometry_types": ["Point"],
            "covering": {"bbox": {"xmin": ["bbox", "xmin"], "ymin": ["bbox", "ymin"], "xmax": ["bbox", "xmax"], "ymax": ["bbox", "ymax"]}}}}});
        let props = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(500))
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]))
            .build();
        let mut data = Vec::new();
        let mut w = parquet::arrow::ArrowWriter::try_new(&mut data, schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();

        let (base, seen) = crate::http::test_server(data.clone());
        let options = GeoParquetReadOptions { columns: Some(vec!["id".into()]), bbox: Some((10.0, -1.0, 99.5, 1.0)), ..Default::default() };
        let got: Vec<RecordBatch> = crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            open_geoparquet(&format!("{base}/points_by_chunks.parquet"), &options).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
        });
        let ids: Vec<i64> = got.iter().flat_map(|b| b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec()).collect();
        assert_eq!(ids, (10..=99).collect::<Vec<_>>());
        assert_eq!(got[0].schema().fields().iter().map(|f| f.name().as_str()).collect::<Vec<_>>(), ["id", "geometry"]);
        let fetched = |seen: &[Option<String>]| -> usize {
            seen.iter()
                .filter_map(|r| {
                    let (a, b) = r.as_deref()?.strip_prefix("bytes=")?.split_once('-')?;
                    Some(b.parse::<usize>().ok()?.min(data.len() - 1) - a.parse::<usize>().ok()? + 1)
                })
                .sum()
        };
        {
            let seen = seen.lock().unwrap();
            assert!(seen.iter().all(Option::is_some), "only range requests");
            // the footer and one row group's id, covering and geometry chunks
            assert!(fetched(&seen) * 5 < data.len(), "{} of {} bytes fetched: {seen:?}", fetched(&seen), data.len());
        }
        // An inverted rectangle reads the rows of its corners' extent (after the byte budget above,
        // which counts the first read's requests only).
        let inverted = GeoParquetReadOptions { bbox: Some((99.5, 1.0, 10.0, -1.0)), ..options.clone() };
        let again: Vec<RecordBatch> =
            open_geoparquet(&format!("{base}/points_by_chunks.parquet"), &inverted).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let inverted_ids: Vec<i64> =
            again.iter().flat_map(|b| b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec()).collect();
        assert_eq!(inverted_ids, ids);

        // `open_vector` and `open_stream` read a URL in place too, not downloaded whole.
        let url = format!("{base}/points_by_features.parquet");
        let ids = |layer: &crate::vector::Layer| -> Vec<i64> {
            layer
                .features
                .iter()
                .map(|f| match f.attributes[0] {
                    crate::vector::FieldValue::Integer(i) => i,
                    ref v => panic!("{v:?}"),
                })
                .collect()
        };
        let options = crate::VectorOpenOptions { spatial_filter: Some((10.0, -1.0, 99.5, 1.0)), ..Default::default() };
        let before = fetched(&seen.lock().unwrap());
        let layer = crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            crate::open_vector(&url, &options).unwrap().layers.remove(0)
        });
        let by_open_vector = fetched(&seen.lock().unwrap()) - before;
        assert_eq!(ids(&layer), (10..=99).collect::<Vec<_>>());
        assert_eq!(layer.name, "points_by_features");
        assert!(by_open_vector * 3 < data.len(), "{by_open_vector} of {} bytes fetched by open_vector", data.len());
        let streamed = crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            crate::stream::open_layers(&url, &options, 40).unwrap().remove(0).read_all().unwrap()
        });
        assert_eq!(ids(&streamed), ids(&layer));

        // A stream opened and not read fetches the footer, not the data.
        let url = format!("{base}/points_unread.parquet");
        let before = fetched(&seen.lock().unwrap());
        let unread = crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            crate::stream::open_layers(&url, &crate::VectorOpenOptions::default(), 40).unwrap()
        });
        let at_open = fetched(&seen.lock().unwrap()) - before;
        assert!(at_open * 5 < data.len(), "{at_open} of {} bytes fetched by an open", data.len());
        drop(unread);
    }

    /// 4000 points along x, in 8 row groups of 500, each row with 200 bytes of text. The first and
    /// last points of each row group are far apart, so that every row group's statistics overlap
    /// any rectangle; `(1510, -1, 1599.5, 1)` has rows in row group 3 alone.
    fn sparse_rows_file() -> Vec<u8> {
        sparse_rows_file_in_pages(None, false, true)
    }

    /// [`sparse_rows_file`], its column chunks cut into data pages of `page_rows` rows, without
    /// dictionaries (a dictionary page holds every value of its chunk) unless `dictionary`, which
    /// limits them to 8 KiB (a chunk's first pages use one, the others are plain), and with an
    /// offset index when `offset_index`.
    fn sparse_rows_file_in_pages(page_rows: Option<usize>, dictionary: bool, offset_index: bool) -> Vec<u8> {
        use arrow_array::{BinaryArray, Float64Array, Int64Array, RecordBatch, StringArray, StructArray};
        use arrow_schema::{DataType, Field, Fields, Schema};
        use std::sync::Arc;
        let n = 4000;
        let xs: Vec<f64> = (0..n)
            .map(|i| match i % 500 {
                0 => -1e4,
                499 => 1e4,
                _ => f64::from(i),
            })
            .collect();
        let coords = Fields::from(["xmin", "ymin", "xmax", "ymax"].map(|k| Field::new(k, DataType::Float64, false)).to_vec());
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("text", DataType::Utf8, false),
            Field::new("bbox", DataType::Struct(coords.clone()), false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let x = Arc::new(Float64Array::from(xs.clone()));
        let zero = Arc::new(Float64Array::from(vec![0.0; n as usize]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from_iter_values(0..i64::from(n))),
                Arc::new(StringArray::from_iter_values((0..n).map(|i| format!("{i:0>200}")))),
                Arc::new(StructArray::new(coords, vec![x.clone(), zero.clone(), x, zero], None)),
                Arc::new(BinaryArray::from_iter_values(xs.iter().map(|&x| Geometry::point(x, 0.0).to_wkb()))),
            ],
        )
        .unwrap();
        let geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry", "columns": {"geometry": {
            "encoding": "WKB", "geometry_types": ["Point"],
            "covering": {"bbox": {"xmin": ["bbox", "xmin"], "ymin": ["bbox", "ymin"], "xmax": ["bbox", "xmax"], "ymax": ["bbox", "ymax"]}}}}});
        let mut props = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(500))
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]));
        if let Some(rows) = page_rows {
            props = props.set_data_page_row_count_limit(rows).set_write_batch_size(rows).set_dictionary_enabled(dictionary);
            if dictionary {
                props = props.set_dictionary_page_size_limit(8192);
            }
        }
        props = props.set_offset_index_disabled(!offset_index);
        let mut data = Vec::new();
        let mut w = parquet::arrow::ArrowWriter::try_new(&mut data, schema, Some(props.build())).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        data
    }

    /// A remote bbox read fetches the covering column of the row groups whose statistics overlap
    /// the rectangle, then the other columns of those with rows in it only: a row group whose
    /// statistics overlap it but which has no row in it costs its covering column alone.
    #[cfg(remote)]
    #[test]
    fn a_remote_bbox_read_fetches_only_the_covering_column_of_row_groups_without_rows_in_it() {
        use crate::arrow::{GeoParquetReadOptions, open_geoparquet};
        use arrow_array::{Int64Array, RecordBatch};
        let data = sparse_rows_file();
        let meta = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(data.clone()))
            .unwrap()
            .metadata()
            .clone();

        let (base, seen) = crate::http::test_server(data.clone());
        let options = GeoParquetReadOptions { bbox: Some((1510.0, -1.0, 1599.5, 1.0)), ..Default::default() };
        let got: Vec<RecordBatch> = crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            open_geoparquet(&format!("{base}/sparse_rows.parquet"), &options).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
        });
        let ids: Vec<i64> = got.iter().flat_map(|b| b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec()).collect();
        assert_eq!(ids, (1510..=1599).collect::<Vec<_>>());
        // The bytes of each row group's text chunk that the requests fetched: those of row group 3
        // whole, of the others at most the blocks the requests of their neighbours end in.
        let requested: Vec<(u64, u64)> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                (a.parse().unwrap(), b.parse::<u64>().unwrap() + 1)
            })
            .collect();
        for g in 0..meta.num_row_groups() {
            let (start, len) = meta.row_group(g).column(1).byte_range();
            let fetched: u64 = requested.iter().map(|&(a, b)| b.min(start + len).saturating_sub(a.max(start))).sum();
            if g == 3 {
                assert!(fetched >= len, "row group 3: {fetched} of {len} bytes fetched");
            } else {
                assert!(fetched <= 2 * 4096, "row group {g}: {fetched} of {len} bytes fetched: {requested:?}");
            }
        }
    }

    /// A remote bbox read of `data` (`sparse_rows_file_in_pages`'s) over the rows `rows` of row group
    /// `group`, as Arrow batches or as `features`, which checks the rows read, with a cache of `cache`
    /// bytes: the bytes of the group's text chunk its requests cover, and the chunk's length.
    #[cfg(remote)]
    fn remote_bbox_text_bytes(data: Vec<u8>, cache: &str, features: bool, group: usize, rows: std::ops::RangeInclusive<i64>) -> (u64, u64) {
        use crate::arrow::{GeoParquetReadOptions, open_geoparquet};
        use arrow_array::{Int64Array, RecordBatch, StringArray};
        let meta = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(data.clone()))
            .unwrap()
            .metadata()
            .clone();
        let (base, seen) = crate::http::test_server(data);
        let bbox = Some((*rows.start() as f64, -1.0, *rows.end() as f64 + 0.5, 1.0));
        let url = format!("{base}/paged.parquet");
        let got: Vec<(i64, String)> =
            crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096"), ("TERRIO_HTTP_CACHE_SIZE", cache)], || {
                if features {
                    let options = crate::VectorOpenOptions { spatial_filter: bbox, ..Default::default() };
                    let layer = crate::open_vector(&url, &options).unwrap().layers.remove(0);
                    return layer.features.iter().map(|f| (f.fid as i64, f.get(&layer.schema, "text").unwrap().to_string())).collect();
                }
                let options = GeoParquetReadOptions { bbox, ..Default::default() };
                let batches = open_geoparquet(&url, &options).unwrap().collect::<Result<Vec<RecordBatch>, _>>().unwrap();
                let rows = |b: &RecordBatch| {
                    let ids = b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec();
                    let text = b.column(1).as_any().downcast_ref::<StringArray>().unwrap();
                    ids.into_iter().zip(text.iter().flatten().map(str::to_owned)).collect::<Vec<_>>()
                };
                batches.iter().flat_map(rows).collect()
            });
        assert_eq!(got, rows.map(|i| (i, format!("{i:0>200}"))).collect::<Vec<_>>());
        let (start, len) = meta.row_group(group).column(1).byte_range();
        let fetched: u64 = seen
            .lock()
            .unwrap()
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                (a.parse::<u64>().unwrap(), b.parse::<u64>().unwrap() + 1)
            })
            .map(|(a, b)| b.min(start + len).saturating_sub(a.max(start)))
            .sum();
        (fetched, len)
    }

    /// The rectangles of `remote_bbox_text_bytes`: rows 10 to 99 of row group 3, which are in its
    /// first four pages of 25 rows (about 5 KB of text each), and rows 110 to 139 of row group 5, in
    /// its fifth to ninth.
    const PAGE_RECTANGLES: [(usize, std::ops::RangeInclusive<i64>); 2] = [(3, 1510..=1599), (5, 2610..=2639)];

    /// Each of `PAGE_RECTANGLES` read as Arrow batches and as features.
    #[cfg(remote)]
    fn page_reads() -> impl Iterator<Item = (bool, usize, std::ops::RangeInclusive<i64>)> {
        PAGE_RECTANGLES.into_iter().flat_map(|(group, rows)| [false, true].map(|features| (features, group, rows.clone())))
    }

    /// Remote bbox reads of a file larger than its cache, with an offset index, fetch the data pages
    /// that hold the rows in each rectangle, not the whole column chunks of their row groups: the
    /// rows are those the chunks hold, and the pages' blocks cross the wire.
    #[cfg(remote)]
    #[test]
    fn remote_bbox_reads_fetch_only_the_pages_of_the_rows_in_them() {
        let data = sparse_rows_file_in_pages(Some(25), false, true);
        for (features, group, rows) in page_reads() {
            let (fetched, len) = remote_bbox_text_bytes(data.clone(), "262144", features, group, rows);
            assert!(fetched * 2 < len, "row group {group}, features {features}: {fetched} of the {len} bytes of the text chunk fetched");
        }
    }

    /// Dictionary-encoded chunks (the usual encoding of strings) are read as well: the dictionary
    /// page is fetched with the pages of the rows, and the other pages are not.
    #[cfg(remote)]
    #[test]
    fn remote_bbox_reads_of_dictionary_encoded_chunks_fetch_the_dictionary_and_the_pages_of_the_rows() {
        let data = sparse_rows_file_in_pages(Some(25), true, true);
        for (features, group, rows) in page_reads() {
            let (fetched, len) = remote_bbox_text_bytes(data.clone(), "262144", features, group, rows);
            assert!(fetched * 2 < len, "row group {group}, features {features}: {fetched} of the {len} bytes of the text chunk fetched");
        }
    }

    /// A file without an offset index is announced by whole chunks, and its rows are those a local
    /// read gives.
    #[cfg(remote)]
    #[test]
    fn a_file_without_an_offset_index_is_announced_by_its_whole_chunks() {
        use crate::arrow::{GeoParquetReadOptions, open_geoparquet};
        use arrow_array::{Int64Array, RecordBatch};
        let data = sparse_rows_file_in_pages(Some(25), false, false);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &data).unwrap();
        for (features, group, rows) in page_reads() {
            let (fetched, len) = remote_bbox_text_bytes(data.clone(), "262144", features, group, rows.clone());
            assert!(fetched >= len, "row group {group}, features {features}: {fetched} of the {len} bytes of the text chunk fetched");
            let options =
                GeoParquetReadOptions { bbox: Some((*rows.start() as f64, -1.0, *rows.end() as f64 + 0.5, 1.0)), ..Default::default() };
            let local: Vec<RecordBatch> =
                open_geoparquet(file.path().to_str().unwrap(), &options).unwrap().collect::<Result<_, _>>().unwrap();
            let ids: Vec<i64> =
                local.iter().flat_map(|b| b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec()).collect();
            assert_eq!(ids, rows.collect::<Vec<_>>());
        }
    }

    /// A file the cache holds is announced whole, as before: its chunks stay cached for later reads.
    #[cfg(remote)]
    #[test]
    fn a_file_the_cache_holds_is_announced_by_its_whole_chunks() {
        let data = sparse_rows_file_in_pages(Some(25), false, true);
        for (features, group, rows) in page_reads() {
            let (fetched, len) = remote_bbox_text_bytes(data.clone(), "67108864", features, group, rows);
            assert!(fetched >= len, "row group {group}, features {features}: {fetched} of the {len} bytes of the text chunk fetched");
        }
    }

    /// `data` (`sparse_rows_file_in_pages`'s) with a wrong size for a page of row group 3's text in
    /// its offset index.
    fn with_a_wrong_page_size(data: &[u8], meta: &parquet::file::metadata::ParquetMetaData) -> Vec<u8> {
        // The size of the third page of the text chunk, a zigzag varint after the offset's (thrift's
        // compact protocol), changed by one as a writer's bug would.
        let zigzag = |v: i64| {
            let mut z = ((v << 1) ^ (v >> 63)) as u64;
            let mut out = Vec::new();
            while z >= 0x80 {
                out.push((z & 0x7f) as u8 | 0x80);
                z >>= 7;
            }
            out.push(z as u8);
            out
        };
        let index = meta.page_index_for_row_group(3);
        let page = &index.offset_index(1).unwrap().page_locations()[2];
        let size = zigzag(i64::from(page.compressed_page_size));
        let pattern: Vec<u8> = [vec![0x16], zigzag(page.offset), vec![0x15], size.clone()].concat();
        let mut wrong = data.to_vec();
        let at = wrong.windows(pattern.len()).rposition(|w| w == pattern).expect("the page's entry in the offset index");
        wrong[at + pattern.len() - size.len()] ^= 0x02;
        wrong
    }

    /// An offset index that is wrong about one page is not trusted: the chunk is announced whole, where
    /// that of the file as written is announced by its pages. (The pages are decoded from the index
    /// by the `parquet` crate and by `geoparquet_zstd`, which trusts it only when it is sound.)
    #[test]
    fn a_wrong_offset_index_is_announced_whole() {
        use parquet::arrow::ProjectionMask;
        use parquet::arrow::arrow_reader::{RowSelection, RowSelector};
        use parquet::file::metadata::{PageIndexPolicy, ParquetMetaDataReader};
        use std::sync::Arc;
        let data = sparse_rows_file_in_pages(Some(25), false, true);
        let read = |data: &[u8]| {
            let meta = Arc::new(
                ParquetMetaDataReader::new()
                    .with_page_index_policy(PageIndexPolicy::Required)
                    .parse_and_finish(&bytes::Bytes::from(data.to_vec()))
                    .unwrap(),
            );
            let rows = RowSelection::from(vec![RowSelector::skip(10), RowSelector::select(90), RowSelector::skip(400)]);
            let windows = super::GroupWindows::new(
                [(3, Some(rows.clone()))],
                Box::new(|_, _| Ok(Vec::new())),
                &meta,
                &ProjectionMask::all(),
                Some((Box::new(|_: &[(u64, u64)]| Ok(())), 1)),
            );
            (windows.read_ranges(3, Some(&rows)), meta.row_group(3).column(1).byte_range(), meta)
        };
        let (ranges, (start, len), meta) = read(&data);
        let text = |ranges: &[(u64, u64)]| ranges.iter().filter(|r| r.0 >= start && r.0 < start + len).map(|r| r.1).sum::<u64>();
        assert!(text(&ranges) * 2 < len, "{} of the {len} bytes of the text chunk announced", text(&ranges));
        let wrong = with_a_wrong_page_size(&data, &meta);
        let (ranges, (_, same_len), _) = read(&wrong);
        assert_eq!(same_len, len);
        assert_eq!(text(&ranges), len, "the text chunk is announced whole");
    }

    /// A file whose offset index cannot be read, or gives a page a wrong size, gives the rows of a
    /// rectangle all the same, from local and remote files.
    #[test]
    fn a_damaged_offset_index_does_not_fail_a_bbox_read() {
        use crate::arrow::{GeoParquetReadOptions, open_geoparquet};
        let data = sparse_rows_file_in_pages(Some(25), false, true);
        let meta = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(data.clone()))
            .unwrap()
            .metadata()
            .clone();
        let at = |g: usize| meta.row_group(g).column(1).offset_index_offset().unwrap() as usize;
        // The bytes of an index of another row group than the one read, too: they are all decoded.
        let unreadable = [3, 0].map(|g| {
            let mut data = data.clone();
            data[at(g)..at(g) + 8].fill(0xff);
            data
        });
        let (group, rows) = PAGE_RECTANGLES[0].clone();
        assert_eq!(group, 3);
        let bbox = Some((*rows.start() as f64, -1.0, *rows.end() as f64 + 0.5, 1.0));
        let features = |path: &str| {
            let options = crate::VectorOpenOptions { spatial_filter: bbox, ..Default::default() };
            crate::open_vector(path, &options).unwrap().layers.remove(0).features.iter().map(|f| f.fid as i64).collect::<Vec<_>>()
        };
        let batches = |path: &str| {
            let read = open_geoparquet(path, &GeoParquetReadOptions { bbox, ..Default::default() }).unwrap();
            read.map(|b| b.unwrap().num_rows()).sum::<usize>()
        };
        let options = parquet::arrow::arrow_reader::ArrowReaderOptions::new()
            .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Required);
        let indexed = parquet::arrow::arrow_reader::ArrowReaderMetadata::load(&bytes::Bytes::from(data.clone()), options).unwrap();
        let wrong = with_a_wrong_page_size(&data, indexed.metadata());
        for data in unreadable.into_iter().chain([wrong]) {
            let file = tempfile::Builder::new().suffix(".parquet").tempfile().unwrap();
            std::fs::write(file.path(), &data).unwrap();
            let path = file.path().to_str().unwrap();
            assert_eq!(features(path), rows.clone().collect::<Vec<_>>());
            assert_eq!(batches(path), rows.clone().count());
            #[cfg(remote)]
            {
                let url = format!("{}/damaged.parquet", crate::http::test_server(data).0);
                assert_eq!(features(&url), rows.clone().collect::<Vec<_>>());
                assert_eq!(batches(&url), rows.clone().count());
            }
        }
    }

    #[test]
    fn offset_indexes_that_do_not_describe_their_chunk_are_refused() {
        let page = |offset: i64, size: i32| parquet::file::page_index::offset_index::PageLocation {
            offset,
            compressed_page_size: size,
            first_row_index: 0,
        };
        let whole = [page(110, 40), page(150, 50)];
        assert!(super::pages_fill_chunk(&whole, 100, 100)); // a dictionary page of 10 bytes first
        assert!(super::pages_fill_chunk(&whole, 110, 90));
        assert!(!super::pages_fill_chunk(&[], 100, 100));
        assert!(!super::pages_fill_chunk(&[page(110, 41), page(150, 50)], 100, 100)); // a page overlaps the next
        assert!(!super::pages_fill_chunk(&[page(110, 39), page(150, 50)], 100, 100)); // a gap
        assert!(!super::pages_fill_chunk(&whole, 100, 99)); // ends past the chunk
        assert!(!super::pages_fill_chunk(&whole, 100, 101)); // ends short of it
        assert!(!super::pages_fill_chunk(&whole, 120, 80)); // starts before it
        assert!(!super::pages_fill_chunk(&[page(110, 0), page(110, 90)], 100, 100));
        assert!(!super::pages_fill_chunk(&[page(-1, 40)], 0, 39));
        assert!(!super::pages_fill_chunk(&[page(i64::MAX, 40)], 0, 1));
    }

    /// The ids a bbox read of `sparse_rows_file` gives, its covering column announced to
    /// `prefetch`.
    fn sparse_rows_ids(prefetch: Option<super::Prefetcher>) -> crate::Result<Vec<i64>> {
        use arrow_array::Int64Array;
        let options = crate::arrow::GeoParquetReadOptions { bbox: Some((1510.0, -1.0, 1599.5, 1.0)), ..Default::default() };
        let reader = super::GeoParquetBatches::open(bytes::Bytes::from(sparse_rows_file()), &options, prefetch)?;
        let batches = reader.collect::<Result<Vec<_>, _>>().unwrap();
        Ok(batches.iter().flat_map(|b| b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec()).collect())
    }

    /// The covering pass announces as many row groups at a time as the prefetcher's budget
    /// takes, not every candidate row group at once.
    #[test]
    fn the_covering_pass_announces_within_the_prefetchers_budget() {
        use std::sync::{Arc, Mutex};
        let meta = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(sparse_rows_file()))
            .unwrap()
            .metadata()
            .clone();
        // The bbox column's four leaves, 2 to 5, of each row group.
        let cover = |g: usize| (2..6).map(|i| meta.row_group(g).column(i).byte_range().1).sum::<u64>();
        // A budget that takes two row groups' covering chunks: they all take the same bytes (as
        // many x values in each row group, constant y values), so the pass makes 4 announcements
        // of 2.
        let budget = cover(0) * 5 / 2;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let record = calls.clone();
        let prefetch: super::Prefetcher = (
            Box::new(move |r: &[(u64, u64)]| {
                record.lock().unwrap().push(r.to_vec());
                Ok(())
            }),
            budget,
        );
        assert_eq!(sparse_rows_ids(Some(prefetch)).unwrap(), (1510..=1599).collect::<Vec<_>>());
        // The covering pass's announcements, then the window's: row group 3's id, text and
        // geometry chunks.
        let calls = calls.lock().unwrap();
        let window: Vec<(u64, u64)> = [0, 1, 6].map(|i| meta.row_group(3).column(i).byte_range()).into();
        assert_eq!(calls.last(), Some(&window));
        let covering: Vec<u64> = calls[..calls.len() - 1].iter().map(|c| c.iter().map(|r| r.1).sum()).collect();
        assert_eq!(covering.len(), 4, "{covering:?}");
        assert!(covering.iter().all(|&b| b <= budget), "{covering:?}");
    }

    /// A failed announcement of the covering pass loses its prefetch alone: the open reads the
    /// covering column, and the batches are those read without a prefetcher.
    #[test]
    fn a_failed_covering_announcement_does_not_fail_the_open() {
        let failed = std::sync::atomic::AtomicBool::new(false);
        let prefetch: super::Prefetcher = (
            Box::new(move |_: &[(u64, u64)]| match failed.swap(true, std::sync::atomic::Ordering::Relaxed) {
                false => Err(crate::Error::InvalidArgument("a failed prefetch".into())),
                true => Ok(()),
            }),
            u64::MAX,
        );
        assert_eq!(sparse_rows_ids(Some(prefetch)).unwrap(), (1510..=1599).collect::<Vec<_>>());
        assert_eq!(sparse_rows_ids(None).unwrap(), (1510..=1599).collect::<Vec<_>>());
    }

    /// A remote file of many row groups read whole takes a few requests, the prefetcher told of
    /// the row groups ahead of the windows that decode them, not one request a window.
    #[cfg(remote)]
    #[test]
    fn a_remote_file_read_whole_takes_a_few_requests() {
        use crate::arrow::{GeoParquetReadOptions, open_geoparquet};
        use arrow_array::{BinaryArray, Int64Array, RecordBatch, StringArray};
        use arrow_schema::{DataType, Field, Schema};
        use std::sync::Arc;
        // 1024 row groups of 8 points, more than any thread count decodes at once, each row
        // group larger than a block (8 rows of 600 bytes of text)
        let n = 8192;
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("text", DataType::Utf8, false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from_iter_values(0..n)),
                Arc::new(StringArray::from_iter_values((0..n).map(|i| format!("{i:0>600}")))),
                Arc::new(BinaryArray::from_iter_values((0..n).map(|i| Geometry::point(i as f64, 0.0).to_wkb()))),
            ],
        )
        .unwrap();
        let geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry", "columns": {"geometry": {"encoding": "WKB"}}});
        let props = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(8))
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]))
            .build();
        let mut data = Vec::new();
        let mut w = parquet::arrow::ArrowWriter::try_new(&mut data, schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();

        let (base, seen) = crate::http::test_server(data);
        let options = [("TERRIO_HTTP_BLOCK_SIZE", "4096"), ("TERRIO_HTTP_CACHE_SIZE", "67108864")];
        let got: Vec<RecordBatch> = crate::config::with_options(&options, || {
            open_geoparquet(&format!("{base}/many_groups.parquet"), &GeoParquetReadOptions::default())
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap();
        let ids: Vec<i64> = got.iter().flat_map(|b| b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec()).collect();
        assert_eq!(ids, (0..n).collect::<Vec<_>>());
        // The open's 2 requests, then those of each announcement, twice the bytes of the last
        // from the first window's: 6 to 11 announcements for 1024 row groups (32 threads to 1),
        // 9 to 13 requests in all from 32 threads to 1 (a long run is split in pieces). One
        // announcement a window would make 2 + 1024 / threads requests (34 with 32 threads, 258
        // with 4).
        let requests = seen.lock().unwrap().len();
        assert!(requests <= 20, "{requests} requests");
    }

    /// A remote file's open takes two requests, its first bytes and then the whole blocks of its
    /// last 512 KiB, when its footer and page index fit in them: not one more request for the
    /// footer's metadata and another for the page index, each waiting for the one before.
    #[cfg(remote)]
    #[test]
    fn a_remote_open_fetches_the_footer_and_page_index_in_one_request() {
        use crate::arrow::{GeoParquetReadOptions, open_geoparquet};
        use arrow_array::{BinaryArray, Int64Array, RecordBatch, StringArray};
        use arrow_schema::{DataType, Field, Schema};
        use std::sync::Arc;
        // 512 row groups of 8 points with 600 bytes of text each: a footer of several 64 KiB
        // blocks and a page index before it, both in the last 512 KiB of the file
        let n = 4096;
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("text", DataType::Utf8, false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from_iter_values(0..n)),
                Arc::new(StringArray::from_iter_values((0..n).map(|i| format!("{i:0>600}")))),
                Arc::new(BinaryArray::from_iter_values((0..n).map(|i| Geometry::point(i as f64, 0.0).to_wkb()))),
            ],
        )
        .unwrap();
        let geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry", "columns": {"geometry": {"encoding": "WKB"}}});
        let props = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(8))
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]))
            .build();
        let mut data = Vec::new();
        let mut w = parquet::arrow::ArrowWriter::try_new(&mut data, schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let meta = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(data.clone()))
            .unwrap()
            .metadata()
            .clone();
        let footer = u32::from_le_bytes(data[data.len() - 8..data.len() - 4].try_into().unwrap()) as usize;
        let index = meta
            .row_groups()
            .iter()
            .flat_map(|g| g.columns())
            .flat_map(|c| [c.column_index_offset(), c.offset_index_offset()])
            .flatten()
            .min()
            .unwrap() as usize;
        let len = data.len();
        // The open's footer read: the whole 64 KiB blocks of the last 512 KiB.
        let start = (len - (512 << 10)).div_ceil(65536) * 65536;
        assert!(footer > 65536 && len - index > footer + 65536 && index >= start, "footer {footer}, index at {index} of {len}");

        let (base, seen) = crate::http::test_server(data.clone());
        let options = [("TERRIO_HTTP_BLOCK_SIZE", "65536"), ("TERRIO_HTTP_CACHE_SIZE", "67108864")];
        let batches = crate::config::with_options(&options, || {
            open_geoparquet(&format!("{base}/many_groups.parquet"), &GeoParquetReadOptions::default())
        })
        .unwrap();
        assert_eq!(batches.schema.fields().len(), 3);
        assert_eq!(*seen.lock().unwrap(), [Some("bytes=0-16383".to_string()), Some(format!("bytes={start}-{}", len - 1))]);

        // With blocks larger than the footer read, the last block alone, even when the file's last
        // 512 KiB reach into the block before it.
        let block = 1_500_000;
        assert!(len % block < 512 << 10 && len > 2 * block, "{len}");
        let (base, seen) = crate::http::test_server(data);
        let options = [("TERRIO_HTTP_BLOCK_SIZE", "1500000"), ("TERRIO_HTTP_CACHE_SIZE", "67108864")];
        crate::config::with_options(&options, || {
            open_geoparquet(&format!("{base}/many_groups.parquet"), &GeoParquetReadOptions::default())
        })
        .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[..2], [Some("bytes=0-16383".to_string()), Some(format!("bytes={}-{}", len / block * block, len - 1))]);
    }

    /// A failed footer read at the open is not the open's failure: the footer's own reads fetch
    /// what it would have, and report any error.
    #[cfg(remote)]
    #[test]
    fn a_failed_footer_read_does_not_fail_the_open() {
        use crate::arrow::{GeoParquetReadOptions, open_geoparquet};
        use arrow_array::{BinaryArray, Int64Array, RecordBatch};
        use arrow_schema::{DataType, Field, Schema};
        use std::sync::Arc;
        let n = 4096;
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false), Field::new("geometry", DataType::Binary, false)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from_iter_values(0..n)),
                Arc::new(BinaryArray::from_iter_values((0..n).map(|i| Geometry::point(i as f64, 0.0).to_wkb()))),
            ],
        )
        .unwrap();
        let geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry", "columns": {"geometry": {"encoding": "WKB"}}});
        let props = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(64))
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]))
            .build();
        let mut data = Vec::new();
        let mut w = parquet::arrow::ArrowWriter::try_new(&mut data, schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let len = data.len();
        // The first request reaching the file's end over more than one 4 KiB block fails once.
        let mut failed = false;
        let (base, seen) = crate::http::test_server_failing(data, move |a, b| {
            let fail = !failed && b >= len - 1 && b - a >= 4096;
            failed |= fail;
            fail
        });
        let options = [("TERRIO_HTTP_BLOCK_SIZE", "4096"), ("TERRIO_HTTP_MAX_RETRY", "0")];
        let got: Vec<RecordBatch> = crate::config::with_options(&options, || {
            open_geoparquet(&format!("{base}/failed_footer.parquet"), &GeoParquetReadOptions::default())
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap();
        let ids: Vec<i64> = got.iter().flat_map(|b| b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec()).collect();
        assert_eq!(ids, (0..n).collect::<Vec<_>>());
        let seen = seen.lock().unwrap();
        assert!(seen.len() > 2, "the footer read failed and was read again: {seen:?}");
    }

    /// Column chunk lengths and decoded sizes from a footer that overflow when summed saturate,
    /// in one row group and across a window's: the reader reads on rather than panicking or
    /// wrapping, a row group whose sum would overflow going to the next window.
    #[test]
    fn overflowing_chunk_lengths_saturate() {
        use super::GroupWindows;
        use arrow_array::{ArrayRef, Int32Array, RecordBatch};
        use std::sync::Arc;
        for window in [1, 2, 3] {
            let mut w = GroupWindows {
                groups: (0..3).map(|g| (g, None)).collect(),
                ready: Default::default(),
                decode: Box::new(|g, _| {
                    Ok(vec![RecordBatch::try_from_iter([("g", Arc::new(Int32Array::from(vec![g as i32])) as ArrayRef)]).unwrap()])
                }),
                ranges: vec![vec![(0, u64::MAX), (0, u64::MAX)]; 3],
                file_bytes: 0,
                meta: None,
                leaves: Vec::new(),
                decoded: vec![u64::MAX; 3],
                prefetch: Some((Box::new(|_: &[(u64, u64)]| Ok(())), u64::MAX)),
                announced: 0,
                ahead: 0,
                no_read_ahead: false,
                context: crate::stac::AssetReadContext::capture(None),
                window,
                failed: false,
                predicate: None,
            };
            for _ in 0..3 {
                assert!(w.next().unwrap().is_some(), "window {window}");
            }
            assert!(w.next().unwrap().is_none());
        }
    }

    /// The row groups whose column chunks are announced to the prefetcher at each call: the
    /// window's, with those after it up to twice the bytes of the last announcement, within the
    /// budget, and none while the window's were announced already.
    #[test]
    fn row_groups_are_announced_ahead_of_their_windows() {
        use super::GroupWindows;
        use arrow_array::{ArrayRef, Int32Array, RecordBatch};
        use std::sync::{Arc, Mutex};
        // 16 row groups of 100 bytes, decoded `window` at a time: the row groups of each
        // announcement once `batches` batches are read
        let announced = |window: usize, budget: u64, batches: usize| -> Vec<Vec<u64>> {
            let calls: Arc<Mutex<Vec<Vec<u64>>>> = Default::default();
            let (log, seen) = (calls.clone(), calls.clone());
            let mut w = GroupWindows {
                groups: (0..16).map(|g| (g, None)).collect(),
                ready: Default::default(),
                decode: Box::new(move |g, _| {
                    assert!(
                        seen.lock().unwrap().iter().flatten().any(|&a| a == g as u64),
                        "row group {g} is announced before it is decoded"
                    );
                    Ok(vec![RecordBatch::try_from_iter([("g", Arc::new(Int32Array::from(vec![g as i32])) as ArrayRef)]).unwrap()])
                }),
                ranges: (0..16).map(|g| vec![(g * 100, 100)]).collect(),
                file_bytes: 0,
                meta: None,
                leaves: Vec::new(),
                decoded: vec![1; 16],
                prefetch: Some((
                    Box::new(move |r: &[(u64, u64)]| {
                        log.lock().unwrap().push(r.iter().map(|&(at, _)| at / 100).collect());
                        Ok(())
                    }),
                    budget,
                )),
                announced: 0,
                ahead: 0,
                no_read_ahead: false,
                context: crate::stac::AssetReadContext::capture(None),
                window,
                failed: false,
                predicate: None,
            };
            for g in 0..batches {
                let batch = w.next().unwrap().unwrap();
                assert_eq!(batch.column(0).as_any().downcast_ref::<Int32Array>().unwrap().value(0), g as i32);
            }
            if batches == 16 {
                assert!(w.next().unwrap().is_none());
            }
            calls.lock().unwrap().clone()
        };
        let groups = |r: std::ops::Range<u64>| r.collect::<Vec<_>>();
        assert_eq!(announced(1, u64::MAX, 16), [groups(0..1), groups(1..3), groups(3..7), groups(7..15), groups(15..16)]);
        assert_eq!(announced(4, u64::MAX, 16), [groups(0..4), groups(4..12), groups(12..16)]);
        // Within the budget: three or five row groups. A window the last announcement ends in is
        // announced again from its first row group, whose blocks the cache then keeps.
        assert_eq!(
            announced(1, 300, 16),
            [groups(0..1), groups(1..3), groups(3..6), groups(6..9), groups(9..12), groups(12..15), groups(15..16)]
        );
        assert_eq!(announced(2, 500, 16), [groups(0..2), groups(2..6), groups(6..11), groups(10..15), groups(14..16)]);
        // The read-ahead grows to the whole budget, not a share of it: 3 announcements of a whole
        // read of 4-row-group windows within 1600 bytes (4 with a quarter of the budget).
        assert_eq!(announced(4, 1600, 16), [groups(0..4), groups(4..12), groups(12..16)]);
        // A reader that stops after the first batch was told of the first window only.
        assert_eq!(announced(1, u64::MAX, 1), [groups(0..1)]);
    }

    /// A read-ahead that fails leaves the window it was announced with readable: only the row
    /// groups whose bytes fail fail.
    #[test]
    fn a_failed_read_ahead_leaves_the_window_readable() {
        use super::{GroupWindows, perr};
        use arrow_array::{ArrayRef, Int32Array, RecordBatch};
        use std::sync::Arc;
        let batch = |g: usize| RecordBatch::try_from_iter([("g", Arc::new(Int32Array::from(vec![g as i32])) as ArrayRef)]).unwrap();
        // 4 row groups of 100 bytes, a window of one each; the bytes of row group 2 fail
        let calls: Arc<std::sync::Mutex<Vec<Vec<u64>>>> = Default::default();
        let log = calls.clone();
        let mut w = GroupWindows {
            groups: (0..4).map(|g| (g, None)).collect(),
            ready: Default::default(),
            decode: Box::new(move |g, _| Ok(vec![batch(g)])),
            ranges: (0..4).map(|g| vec![(g * 100, 100)]).collect(),
            file_bytes: 0,
            meta: None,
            leaves: Vec::new(),
            decoded: vec![1; 4],
            prefetch: Some((
                Box::new(move |r: &[(u64, u64)]| {
                    log.lock().unwrap().push(r.iter().map(|&(at, _)| at / 100).collect());
                    if r.iter().any(|&(at, _)| at == 200) { Err(perr(&"broken")) } else { Ok(()) }
                }),
                u64::MAX,
            )),
            announced: 0,
            ahead: 0,
            no_read_ahead: false,
            context: crate::stac::AssetReadContext::capture(None),
            window: 1,
            failed: false,
            predicate: None,
        };
        // row groups 0, then 1 announced with 2, which fails: 1 is announced alone, and so is 2
        let g = |b: RecordBatch| b.column(0).as_any().downcast_ref::<Int32Array>().unwrap().value(0);
        assert_eq!(g(w.next().unwrap().unwrap()), 0);
        assert_eq!(g(w.next().unwrap().unwrap()), 1);
        assert!(w.next().is_err(), "row group 2 fails");
        assert_eq!(*calls.lock().unwrap(), [vec![0], vec![1, 2], vec![1], vec![2]]);
    }

    #[test]
    fn a_failed_window_stops_the_reader() {
        use super::{GroupWindows, perr};
        use arrow_array::{ArrayRef, Int32Array, RecordBatch};
        use std::sync::Arc;
        let batch = |g: usize| RecordBatch::try_from_iter([("g", Arc::new(Int32Array::from(vec![g as i32])) as ArrayRef)]).unwrap();
        // three row groups, a window of one each, the second failing
        let mut w = GroupWindows {
            groups: (0..3).map(|g| (g, None)).collect(),
            ready: Default::default(),
            decode: Box::new(move |g, _| if g == 1 { Err(perr(&"broken")) } else { Ok(vec![batch(g)]) }),
            ranges: vec![Vec::new(); 3],
            file_bytes: 0,
            meta: None,
            leaves: Vec::new(),
            decoded: vec![0; 3],
            prefetch: None,
            announced: 0,
            ahead: 0,
            no_read_ahead: false,
            context: crate::stac::AssetReadContext::capture(None),
            window: 1,
            failed: false,
            predicate: None,
        };
        assert!(w.next().unwrap().is_some());
        assert!(w.next().is_err());
        assert!(w.next().is_err(), "the third row group is not read after the second failed");
    }

    #[test]
    fn a_window_holds_row_groups_within_the_decoded_bytes_limit() {
        use super::{DECODED_WINDOW_BYTES, GroupWindows};
        use arrow_array::{ArrayRef, Int32Array, RecordBatch};
        use std::sync::{Arc, Mutex};
        // the row groups the first window decodes, for row groups of these decoded sizes
        let first_window = |decoded: &[u64]| -> Vec<usize> {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let log = calls.clone();
            let batch = RecordBatch::try_from_iter([("g", Arc::new(Int32Array::from(vec![0i32])) as ArrayRef)]).unwrap();
            let mut w = GroupWindows {
                groups: (0..decoded.len()).map(|g| (g, None)).collect(),
                ready: Default::default(),
                decode: Box::new(move |g, _| {
                    log.lock().unwrap().push(g);
                    Ok(vec![batch.clone()])
                }),
                ranges: vec![Vec::new(); decoded.len()],
                file_bytes: 0,
                meta: None,
                leaves: Vec::new(),
                decoded: decoded.to_vec(),
                prefetch: None,
                announced: 0,
                ahead: 0,
                no_read_ahead: false,
                context: crate::stac::AssetReadContext::capture(None),
                window: 8,
                failed: false,
                predicate: None,
            };
            assert!(w.next().unwrap().is_some());
            let mut groups = calls.lock().unwrap().clone();
            groups.sort_unstable();
            groups
        };
        let half = DECODED_WINDOW_BYTES / 2;
        // two row groups of half the limit fill it exactly, so a third one does not fit
        assert_eq!(first_window(&[half, half, 1]), [0, 1]);
        assert_eq!(first_window(&[half + 1, half, 1]), [0]);
        // a first row group over the limit is read alone
        assert_eq!(first_window(&[DECODED_WINDOW_BYTES + 1, 1]), [0]);
    }

    #[test]
    fn wkb_bbox_reads_every_geometry_type() {
        let ring = |cs: &[(f64, f64)]| Ring::new(cs.iter().map(|&(x, y)| Coord::xy(x, y)).collect());
        let polygon = Geometry::Polygon {
            exterior: ring(&[(0.0, 0.0), (4.0, 0.0), (4.0, 3.0)]),
            interiors: vec![ring(&[(1.0, 1.0), (2.0, 1.0), (2.0, 2.0)])],
        };
        assert_eq!(wkb_bbox(&polygon.to_wkb()), Some([0.0, 0.0, 4.0, 3.0]));
        assert_eq!(wkb_bbox(&Geometry::point(-1.5, 2.0).to_wkb()), Some([-1.5, 2.0, -1.5, 2.0]));
        let multi = Geometry::MultiPolygon(vec![
            (ring(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0)]), vec![]),
            (ring(&[(10.0, -5.0), (11.0, -5.0), (11.0, -4.0)]), vec![]),
        ]);
        assert_eq!(wkb_bbox(&multi.to_wkb()), Some([0.0, -5.0, 11.0, 1.0]));
        // ISO LineString Z, big-endian
        let mut line = vec![0u8];
        line.extend(1002u32.to_be_bytes());
        line.extend(2u32.to_be_bytes());
        for v in [1.0f64, 2.0, 99.0, 3.0, -4.0, 99.0] {
            line.extend(v.to_be_bytes());
        }
        assert_eq!(wkb_bbox(&line), Some([1.0, -4.0, 3.0, 2.0]));
        // an empty point (NaN coordinates), and truncated or unknown input
        let mut empty = vec![1u8];
        empty.extend(1u32.to_le_bytes());
        empty.extend(f64::NAN.to_le_bytes());
        empty.extend(f64::NAN.to_le_bytes());
        assert_eq!(wkb_bbox(&empty), None);
        assert_eq!(wkb_bbox(&polygon.to_wkb()[..20]), None);
        assert_eq!(wkb_bbox(&[1, 99, 0, 0, 0]), None);
        assert_eq!(wkb_bbox(&[]), None);
    }
}
