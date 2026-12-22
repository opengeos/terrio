//! A read-only SQLite reader that reads pages from the file as it needs them, so that the
//! feature tables of GeoPackages larger than memory are read a leaf page at a time.

use crate::drivers::sqlite::{self, PageSet, SchemaEntry, Table, Value, bad, cell_pointer, varint};
use crate::drivers::sqlite_repack::RecordMode;
use crate::drivers::vector::gpkg_read::Tables;
use crate::vector::cursor::DecodeBudget;
use crate::{Error, Result};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;

/// Where the pages of a [`FileDb`] come from.
enum Pages {
    File(std::fs::File),
    /// A local file whose stamp (length, modification and status-change times) was taken at open,
    /// and is checked again after each page read, so that pages read after a writer changed the
    /// file are an error rather than rows from two versions of it. A file renamed over the path
    /// is never read in its place; unlinking the opened one changes its status-change time, so
    /// the next page read fails.
    Pinned(std::fs::File, FileStamp),
    /// A database image held in memory.
    Memory(Vec<u8>),
    /// A remote file, read by range requests through its cache of `cache_size` bytes in blocks
    /// of `block_size`; when `pinned`, a page read after a response showed another validator than
    /// the open's is an error.
    #[cfg(remote)]
    Http {
        reader: crate::http::RangeReader,
        cache_size: u64,
        block_size: u64,
        pinned: bool,
    },
}

impl Pages {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        fn read(r: &mut (impl Read + Seek), offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            r.seek(SeekFrom::Start(offset))?;
            r.read_exact(buf)
        }
        match self {
            Pages::File(f) => read(f, offset, buf),
            Pages::Pinned(f, stamp) => {
                read(f, offset, buf)?;
                if FileStamp::of(f)? != *stamp {
                    return Err(std::io::Error::other("the database file changed while it was being read"));
                }
                Ok(())
            }
            Pages::Memory(bytes) => {
                let start = usize::try_from(offset).ok().filter(|&start| start <= bytes.len());
                let src = start.and_then(|start| bytes.get(start..start.checked_add(buf.len())?));
                buf.copy_from_slice(src.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::UnexpectedEof))?);
                Ok(())
            }
            #[cfg(remote)]
            Pages::Http { reader, pinned, .. } => {
                read(reader, offset, buf)?;
                // A response with another validator than the open's: the pages may come from two
                // versions of the file. An HTTP error, as the reader's own for a changed file, so
                // that the GDAL fallback does not read the file's other version instead.
                if *pinned && reader.changed() {
                    let changed = crate::Error::Http("the remote database changed while it was being read".to_string());
                    return Err(std::io::Error::other(changed));
                }
                Ok(())
            }
        }
    }
}

/// What changes when an open file is written: its length, modification time and, on Unix, its
/// status-change time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    fn of(file: &std::fs::File) -> std::io::Result<Self> {
        let metadata = file.metadata()?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// An SQLite database file read page by page.
pub(crate) struct FileDb {
    file: Mutex<Pages>,
    page_size: usize,
    usable: usize,
    pages: u64,
    encoding: u32,
    schema: Vec<SchemaEntry>,
    /// The pages of the last [`Tables::lookup`], from the root down: lookups of ascending rowids
    /// (an R-tree's candidates) read each page on their way once, not once a row.
    lookup_path: Mutex<Vec<(u32, Vec<u8>)>>,
    /// The pages read, in order.
    #[cfg(test)]
    reads: Mutex<Vec<u32>>,
    /// The pages read that a remote file's cache did not hold: each a request of its own.
    #[cfg(test)]
    misses: Mutex<Vec<u32>>,
}

/// The most children of an interior index page fetched together.
#[cfg(remote)]
const INDEX_CHILDREN: usize = 4;

impl FileDb {
    /// Opens a database file, reading its header and schema.
    pub(crate) fn open(path: &str) -> Result<Self> {
        crate::drivers::sqlite_edit::ensure_no_wal(std::path::Path::new(path))?;
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Self::read(Pages::File(file), len, None)
    }

    /// Opens an unchanged local file supplied by the feature cursor, with a schema budget.
    pub(crate) fn open_bounded(file: std::fs::File, metadata_bytes: &mut usize) -> Result<Self> {
        let len = file.metadata()?.len();
        Self::read(Pages::File(file), len, Some(metadata_bytes))
    }

    /// Opens a local file as one consistent version of it, reading at most `schema_bytes` of
    /// schema records: a pending write-ahead log or a hot rollback journal is refused, and a
    /// change to the file while it is read (its length or times) fails the read of the page after
    /// it.
    pub(crate) fn open_pinned(path: &std::path::Path, schema_bytes: &mut usize) -> Result<Self> {
        // A FIFO or device would block or never end: only a regular file is opened.
        if !std::fs::metadata(path)?.is_file() {
            return Err(Error::InvalidArgument(format!("{}: not a regular file", path.display())));
        }
        // Without blocking, should the path have become a FIFO since the check above; the file type
        // of what was opened is checked again below.
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        let file = options.open(path)?;
        let stamp = FileStamp::of(&file)?;
        if !file.metadata()?.is_file() {
            return Err(Error::InvalidArgument(format!("{}: not a regular file", path.display())));
        }
        // The checks follow the stamp: a writer that began before it left a log or journal they
        // see, and one that begins after it changes the file, which fails the next page read.
        crate::drivers::sqlite_edit::ensure_no_wal(path)?;
        if crate::drivers::sqlite_edit::has_journal_header(path)? {
            return Err(Error::Unsupported(format!(
                "{}: the database has a hot rollback journal; open it with SQLite to roll it back first",
                path.display()
            )));
        }
        let len = stamp.len;
        Self::read(Pages::Pinned(file, stamp), len, Some(schema_bytes))
    }

    /// Opens a database image held in memory, reading at most `schema_bytes` of schema records.
    pub(crate) fn from_bytes(bytes: Vec<u8>, schema_bytes: &mut usize) -> Result<Self> {
        let len = bytes.len() as u64;
        Self::read(Pages::Memory(bytes), len, Some(schema_bytes))
    }

    /// Opens a remote database file, reading its header and schema by range requests through
    /// `reader`, opened with `options`. A `-wal` file beside it is not looked for: its pages are
    /// read as the file holds them.
    #[cfg(remote)]
    pub(crate) fn open_remote(reader: crate::http::RangeReader, options: &crate::http::HttpOptions) -> Result<Self> {
        Self::open_remote_with(reader, options, None, false)
    }

    /// [`FileDb::open_remote`], reading at most `schema_bytes` of schema records when given; when
    /// `pinned`, a page read after a response showed another validator than the open's fails.
    #[cfg(remote)]
    pub(crate) fn open_remote_with(
        reader: crate::http::RangeReader,
        options: &crate::http::HttpOptions,
        schema_bytes: Option<&mut usize>,
        pinned: bool,
    ) -> Result<Self> {
        let len = reader.len();
        let pages = Pages::Http { reader, cache_size: options.cache_size, block_size: options.block_size.max(1), pinned };
        Self::read(pages, len, schema_bytes)
    }

    /// Reads a database's header and schema from its pages; `len` is the file's length.
    fn read(mut file: Pages, len: u64, metadata_bytes: Option<&mut usize>) -> Result<Self> {
        let mut h = [0u8; 100];
        // Not a request that failed, or a remote file that changed.
        file.read_exact_at(0, &mut h).map_err(|e| if crate::error::is_http_io(&e) { e.into() } else { bad("not an SQLite database") })?;
        if !h.starts_with(b"SQLite format 3\0") {
            return Err(bad("not an SQLite database"));
        }
        let page_size = match u16::from_be_bytes([h[16], h[17]]) {
            1 => 65536,
            p if p >= 512 && p.is_power_of_two() => p as usize,
            _ => return Err(bad("invalid page size")),
        };
        // SQLite requires at least 480 usable bytes a page.
        let usable = page_size.checked_sub(h[20] as usize).filter(|&u| u >= 480).ok_or_else(|| bad("invalid reserved space"))?;
        let mut db = Self {
            file: Mutex::new(file),
            page_size,
            usable,
            pages: (len / page_size as u64).min(u64::from(u32::MAX)),
            encoding: sqlite::text_encoding(u32::from_be_bytes([h[56], h[57], h[58], h[59]])),
            schema: Vec::new(),
            lookup_path: Mutex::default(),
            #[cfg(test)]
            reads: Mutex::default(),
            #[cfg(test)]
            misses: Mutex::default(),
        };
        fn entry(r: &[Value]) -> SchemaEntry {
            let text = |i: usize| r.get(i).and_then(Value::as_str).unwrap_or_default().to_string();
            (text(0), text(1), text(2), r.get(3).and_then(Value::as_i64).unwrap_or(0) as u32, text(4))
        }
        let mut entries = Vec::new();
        if let Some(bytes) = metadata_bytes {
            let mut cursor = db.record_cursor(1);
            while let Some((_, size)) = cursor.peek(&db)? {
                spend_metadata(bytes, size)?;
                entries.push(entry(&db.decode_projected(&cursor.read(&db)?, RecordMode::Strict, 5, None, None)?));
                cursor.advance();
            }
        } else {
            let mut cursor = db.cursor(1);
            while let Some(rows) = cursor.next_leaf(&db)? {
                for (_, payload) in rows {
                    entries.push(entry(&db.decode_record(&payload)?));
                }
            }
        }
        db.schema = entries;
        // The GeoPackage tables an open reads, together.
        db.prefetch(
            db.schema.iter().filter(|e| e.0 == "table" && e.1.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("gpkg_"))).map(|e| e.3),
        )?;
        Ok(db)
    }

    /// The pages of the file (its length in whole pages).
    #[cfg(remote)]
    pub(crate) fn pages(&self) -> u64 {
        self.pages
    }

    /// The text encoding of the database: 1 for UTF-8, 2 and 3 for UTF-16LE and UTF-16BE.
    pub(crate) fn text_encoding(&self) -> u32 {
        self.encoding
    }

    /// Fetches pages together, before they are read, when they come over the network: runs of
    /// adjacent pages as one range each, through the block cache, which coalesces and fetches
    /// them in parallel. A no-op for a local file.
    #[cfg_attr(not(remote), allow(unused_variables))]
    fn prefetch(&self, pages: impl IntoIterator<Item = u32>) -> Result<()> {
        #[cfg(remote)]
        if let Pages::Http { reader, .. } = &*self.file.lock().map_err(|_| bad("file lock"))? {
            let mut pages: Vec<u32> = pages.into_iter().filter(|&n| n > 0 && n as u64 <= self.pages).collect();
            pages.sort_unstable();
            pages.dedup();
            let ps = self.page_size as u64;
            let mut ranges: Vec<(u64, u64)> = Vec::new();
            for n in pages {
                let at = (n as u64 - 1) * ps;
                match ranges.last_mut() {
                    Some((off, len)) if *off + *len == at => *len += ps,
                    _ => ranges.push((at, ps)),
                }
            }
            reader.prefetch(&ranges)?;
        }
        Ok(())
    }

    /// The most pages a prefetch asks for at once: those a quarter of the cache holds (a block
    /// each, when blocks are larger than pages), so that each prefetch is fetched in one batch
    /// and stays cached until it is read. `None` for a local file, which is not prefetched.
    fn prefetch_budget(&self) -> Option<usize> {
        match &*self.file.lock().ok()? {
            #[cfg(remote)]
            Pages::Http { cache_size, block_size, .. } => Some((cache_size / 4 / (*block_size).max(self.page_size as u64)).max(1) as usize),
            Pages::File(_) | Pages::Pinned(..) | Pages::Memory(_) => None,
        }
    }

    /// The first overflow page and the overflow page count of a cell's payload of `size` bytes
    /// starting at `start` on `page`; `None` when the payload fits on the page (or the cell is
    /// corrupt, which its read reports).
    fn overflow_chain(&self, page: &[u8], start: usize, size: usize) -> Option<(u32, usize)> {
        let u = self.usable;
        if size <= u - 35 {
            return None;
        }
        let local = sqlite::local_payload_size(u, size, u - 35);
        let first = u32::from_be_bytes(page.get(start + local..start + local + 4)?.try_into().ok()?);
        let count = (size - local).div_ceil(u - 4);
        (first != 0 && first as u64 <= self.pages && count as u64 <= self.pages).then_some((first, count))
    }

    /// Prefetches the pages of overflow chains `(first page, pages)`, at most `budget` pages: each
    /// chain's pages asked for as one run (where a file written in order holds them), and past a
    /// jump as runs from one page, twice as long each time it goes on in order (see
    /// [`next_run`]), so that a chain spread over the file costs rounds rather than many pages
    /// it does not hold. Callers give chains of at most half the budget, but for the first leaf's
    /// or row's and those of a window asked for as one range ([`FileDb::stretch`]), which the
    /// budget cuts.
    fn prefetch_chains(&self, chains: Vec<(u32, usize)>, budget: usize) -> Result<()> {
        // (next page, pages left in the chain, pages to ask for)
        let mut chains: Vec<(u32, usize, usize)> = chains.into_iter().map(|(p, left)| (p, left, left)).collect();
        let mut fetched = 0;
        while !chains.is_empty() && fetched < budget {
            let mut runs = Vec::new();
            for (p, left, ask) in chains {
                let n = ask.min(budget - fetched);
                if n == 0 {
                    break;
                }
                runs.push((p, left, n));
                fetched += n;
            }
            self.prefetch(runs.iter().flat_map(|&(p, _, n)| (p..=u32::MAX).take(n)))?;
            chains = Vec::new();
            for (mut p, left, n) in runs {
                for k in 0..n {
                    let page = self.page(p)?;
                    let to = u32::from_be_bytes([page[0], page[1], page[2], page[3]]);
                    // The end of the chain, or a page the read reports.
                    if to == 0 || k + 1 == left || to as u64 > self.pages {
                        break;
                    }
                    if to != p.wrapping_add(1) || k + 1 == n {
                        chains.push((to, left - k - 1, next_run(n, p, to, left - k - 1)));
                        break;
                    }
                    p = to;
                }
            }
        }
        Ok(())
    }

    /// How many of the first `pages` (leaves, in order) a scan asks for as one range, when rows
    /// longer than a page leave their overflow pages between the leaves: the leaves within two
    /// budgets of pages of the first (a prefetch may hold half the cache). `None` when the leaves
    /// lie close (they are asked for as they are), or when the gaps are not their own overflow
    /// pages' (a range could hold other tables' pages). `known` is what the scan has learned of
    /// that ([`FileDb::prefetch_scan`] checks it on each window); until then the first leaf is read
    /// to tell.
    fn stretch(&self, pages: &[u32], budget: usize, known: &mut Option<bool>) -> Option<usize> {
        let first = *pages.first()?;
        if !pages.is_sorted() || *known == Some(false) {
            return None;
        }
        let limit = first.saturating_add(u32::try_from(budget.saturating_mul(2)).unwrap_or(u32::MAX));
        let leaves = pages.partition_point(|&p| p < limit).max(1);
        let span = (pages[leaves - 1] - first) as usize + 1;
        if is_dense(span, leaves) {
            return None;
        }
        if *known == Some(true) {
            return Some(leaves);
        }
        self.prefetch([first]).ok()?;
        let page = self.page(first).ok()?;
        let cells = sqlite::table_leaf_cells(&page, first, self.usable).ok().filter(|_| page[if first == 1 { 100 } else { 0 }] == 0x0d)?;
        let own: usize = cells.iter().filter_map(|c| self.overflow_chain(&page, c.payload_start, c.payload_size)).map(|c| c.1).sum();
        let ordered = own > 0 && span <= leaves.saturating_mul(1 + own).saturating_mul(3) / 2;
        *known = Some(ordered);
        ordered.then_some(leaves)
    }

    /// Prefetches `pages` of a scan, then the overflow pages of the rows of the first of them
    /// that are table leaves, as many as half the `budget` holds (the first leaf's, whatever they
    /// take, up to the budget: the read of a longer chain fetches the rest a budget at a time).
    /// Returns how many of the first pages that covers (at least one). Pages that cannot be read
    /// are left for the scan to report.
    ///
    /// Leaves with overflow pages between them ([`FileDb::stretch`]) are asked for as one range
    /// with those pages, and all of them are covered: their chains are not cut at half the
    /// `budget`, but only by the budget itself in [`FileDb::prefetch_chains`]. Each window of leaves then tells `ordered`
    /// whether the gaps between them are their own overflow pages (at least two thirds of the
    /// pages of the span are leaves and their chains), so that a table written in turns with
    /// others, or whose rows grow longer, loses one window to a wrong answer, not the scan.
    ///
    /// The `extra` pages are fetched in the same request plan, to be read after it.
    fn prefetch_scan(&self, pages: &[u32], extra: &[u32], budget: usize, ordered: &mut Option<bool>) -> Result<usize> {
        let stretch = self.stretch(pages, budget, ordered);
        let pages = &pages[..stretch.unwrap_or(pages.len())];
        let wanted: Vec<u32> = match stretch {
            Some(_) => (pages[0]..=pages[pages.len() - 1]).collect(),
            None => pages.to_vec(),
        };
        // A failure of the extra pages, or of another table's pages in the range, must not hide the
        // rows of `pages`: they are asked for alone, and the scan reports the error of a page it
        // needs when it reaches it.
        if let Err(error) = self.prefetch(wanted.iter().chain(extra).copied()) {
            if extra.is_empty() && stretch.is_none() {
                return Err(error);
            }
            self.prefetch(pages.iter().copied())?;
        }
        let (mut chains, mut held, mut covered, mut leaves) = (Vec::new(), 0, 0, 0);
        for &n in pages {
            if let Ok(page) = self.page(n)
                && page[if n == 1 { 100 } else { 0 }] == 0x0d
                && let Ok(cells) = sqlite::table_leaf_cells(&page, n, self.usable)
            {
                let more: Vec<_> = cells.iter().filter_map(|c| self.overflow_chain(&page, c.payload_start, c.payload_size)).collect();
                let size: usize = more.iter().map(|c| c.1).sum();
                if stretch.is_none() && covered > 0 && held + size > budget / 2 {
                    break;
                }
                held += size;
                chains.extend(more);
                leaves += 1;
            }
            covered += 1;
        }
        if leaves == covered && covered > 1 && pages[..covered].is_sorted() {
            let span = (pages[covered - 1] - pages[0]) as usize + 1;
            if !is_dense(span, covered) {
                // Only the chains that start between the first leaf and the last fill the gaps.
                let within = pages[0]..=pages[covered - 1];
                let inside: usize = chains.iter().filter(|c| within.contains(&c.0)).map(|c| c.1).sum();
                *ordered = Some((covered + inside).saturating_mul(3) >= span.saturating_mul(2));
            }
        }
        // A chain page that cannot be read is left for the scan to report.
        let _ = self.prefetch_chains(chains, budget);
        Ok(covered.max(1))
    }

    /// [`Tables::prefetch_rows`]'s descent, counting in `covered` the first ids whose pages it
    /// fetched.
    fn descend_rows(&self, root: u32, ids: &[i64], budget: usize, covered: &mut usize) -> Result<()> {
        // A level of the tree: its pages, and the ids each holds (a run of `ids`).
        let mut level: Vec<(u32, &[i64])> = vec![(root, ids)];
        let (mut chains, mut held, mut full) = (Vec::new(), 0, false);
        // An interior page reached again (a corrupt tree) is not descended again, and the ids
        // past it are not counted: lookups report it.
        let mut interior = std::collections::HashSet::new();
        for _ in 0..64 {
            level.truncate(budget);
            self.prefetch(level.iter().map(|(n, _)| *n))?;
            let mut next = Vec::new();
            for (n, ids) in level {
                let page = self.page(n)?;
                let h = if n == 1 { 100 } else { 0 };
                match page[h] {
                    0x05 => {
                        if !interior.insert(n) {
                            full = true;
                            continue;
                        }
                        let mut ids = ids;
                        while let Some(&first) = ids.first() {
                            let c = child(&page, h, first)?;
                            // The ids under the same child: those below its key.
                            let k = ids.partition_point(|&id| child(&page, h, id).is_ok_and(|other| other == c));
                            next.push((c, &ids[..k.max(1)]));
                            ids = &ids[k.max(1)..];
                        }
                    }
                    0x0d => {
                        for &id in ids {
                            if full {
                                break;
                            }
                            if let Some(cell) = sqlite::table_leaf_find(&page, n, self.usable, id)?
                                && let Some(chain) = self.overflow_chain(&page, cell.payload_start, cell.payload_size)
                            {
                                if *covered > 0 && held + chain.1 > budget / 2 {
                                    full = true;
                                    break;
                                }
                                held += chain.1;
                                chains.push(chain);
                            }
                            *covered += 1;
                        }
                    }
                    _ => return Err(bad("unsupported page type")),
                }
            }
            if next.is_empty() || full {
                break;
            }
            level = next;
        }
        self.prefetch_chains(chains, budget)
    }

    /// Whether the first byte of page `n` of a remote file is cached (a local file's never is).
    #[cfg_attr(not(remote), allow(unused_variables))]
    fn is_cached(&self, n: u32) -> bool {
        match self.file.lock().as_deref() {
            #[cfg(remote)]
            Ok(Pages::Http { reader, .. }) => n > 0 && reader.is_cached((n as u64 - 1) * self.page_size as u64),
            _ => false,
        }
    }

    fn page(&self, n: u32) -> Result<Vec<u8>> {
        if n == 0 || n as u64 > self.pages {
            return Err(bad("page out of range"));
        }
        #[cfg(test)]
        self.reads.lock().map_err(|_| bad("page log lock"))?.push(n);
        #[cfg(test)]
        if !self.is_cached(n) {
            self.misses.lock().map_err(|_| bad("page log lock"))?.push(n);
        }
        let mut buf = vec![0u8; self.page_size];
        let mut f = self.file.lock().map_err(|_| bad("file lock"))?;
        f.read_exact_at((n as u64 - 1) * self.page_size as u64, &mut buf)?;
        Ok(buf)
    }

    /// A cell's payload, following overflow pages.
    fn payload(&self, page_num: u32, page: &[u8], start: usize, size: usize, bounded: bool) -> Result<Vec<u8>> {
        let mut seen = std::collections::HashSet::new();
        self.payload_checked(page, start, size, bounded, |p| {
            if p == page_num || !seen.insert(p) {
                return Err(bad("overflow page reached twice"));
            }
            Ok(())
        })
    }

    /// A cell's payload, following overflow pages and notifying `visit_overflow` for each overflow
    /// page before reading it so cycles and shared overflow pages are rejected.
    fn payload_checked(
        &self,
        page: &[u8],
        start: usize,
        size: usize,
        bounded: bool,
        mut visit_overflow: impl FnMut(u32) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let u = self.usable;
        let x = u - 35;
        if size <= x {
            return start.checked_add(size).and_then(|end| page.get(start..end)).map(<[u8]>::to_vec).ok_or_else(|| bad("payload"));
        }
        // Each overflow page holds `u - 4` bytes; a chain longer than the file is corrupt.
        if (size / (u - 4)) as u64 > self.pages {
            return Err(bad("payload"));
        }
        let local = sqlite::local_payload_size(u, size, x);
        let prefix = page.get(start..start + local).ok_or_else(|| bad("payload"))?;
        let mut next =
            u32::from_be_bytes(page.get(start + local..start + local + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("overflow"))?);
        let mut out = if bounded {
            let mut out = Vec::with_capacity(size);
            out.extend_from_slice(prefix);
            out
        } else {
            prefix.to_vec()
        };
        // Over the network, the pages of a chain no prefetch fetched (one longer than a
        // prefetch's budget) are asked for as runs: from its first page, the rest of it (at most
        // a budget); past a jump, a page, then runs twice as long while it goes on in order.
        let budget = self.prefetch_budget();
        let (mut asked, mut run, mut prev) = (0..0, 0, 0u32);
        while out.len() < size && next != 0 {
            visit_overflow(next)?;
            if let Some(budget) = budget
                && !asked.contains(&next)
                && !self.is_cached(next)
            {
                let left = (size - out.len()).div_ceil(u - 4);
                run = next_run(run, prev, next, left);
                asked = next..next.saturating_add(run.min(budget) as u32);
                self.prefetch(asked.clone())?;
            }
            prev = next;
            let p = self.page(next)?;
            next = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
            let take = (size - out.len()).min(u - 4);
            out.extend_from_slice(&p[4..4 + take]);
        }
        if out.len() < size || next != 0 {
            return Err(bad("payload"));
        }
        Ok(out)
    }

    /// A cursor over the rows of the table b-tree rooted at `root`, in rowid order.
    pub(crate) fn cursor(&self, root: u32) -> Cursor {
        Cursor {
            stack: vec![Level::new(vec![root], 0)],
            visited: Some(PageSet::new(self.pages)),
            pages_left: self.pages,
            leaf_depth: None,
            ordered: None,
        }
    }

    /// A bounded read-only record scan. The stack holds only the path to the current leaf.
    pub(crate) fn record_cursor(&self, root: u32) -> RecordCursor {
        RecordCursor {
            tree: Cursor { stack: vec![Level::new(vec![root], 0)], visited: None, pages_left: self.pages, leaf_depth: None, ordered: None },
            leaf: None,
            index: 0,
            previous: None,
        }
    }

    /// Reads one metadata table with a shared raw record budget.
    pub(crate) fn table_bounded(&self, name: &str, bytes: &mut usize) -> Result<Option<Table>> {
        if !self.schema.iter().any(|(kind, table, ..)| kind == "table" && table.eq_ignore_ascii_case(name)) {
            return Ok(None);
        }
        let (root, sql) = self.table_root(name)?;
        let schema = crate::gpkg_validation::schema::Schema::parse(&sql)?;
        let columns: Vec<_> = schema.columns.into_iter().map(|c| c.name).collect();
        let mut cursor = self.record_cursor(root);
        let mut rows = Vec::new();
        while let Some((rowid, size)) = cursor.peek(self)? {
            spend_metadata(bytes, size)?;
            let mut values = self.decode_projected(&cursor.read(self)?, RecordMode::Strict, columns.len(), None, None)?;
            if let Some(i) = schema.rowid_alias {
                values.resize(columns.len(), Value::Null);
                values[i] = Value::Int(rowid);
            }
            rows.push(values);
            cursor.advance();
        }
        Ok(Some(Table { columns, rows }))
    }

    /// Decodes at most `columns` fields as `mode` says, with an optional field omitted before
    /// allocating its value.
    pub(crate) fn decode_projected(
        &self,
        payload: &[u8],
        mode: RecordMode,
        columns: usize,
        omit: Option<usize>,
        budget: Option<&mut DecodeBudget>,
    ) -> Result<Vec<Value>> {
        crate::drivers::sqlite_repack::decode_record_projected(payload, self.encoding, mode, columns, omit, budget)
    }

    /// Decodes a record for reading, as [`crate::drivers::sqlite::Db::decode_record`] does.
    pub(crate) fn decode_record(&self, payload: &[u8]) -> Result<Vec<Value>> {
        crate::drivers::sqlite_repack::decode_record_lossy(payload, self.encoding)
    }

    /// Calls `visit` with each record of the index b-tree rooted at `root` that starts with
    /// `prefix`, in order, until it returns `false`, as [`crate::drivers::sqlite::Db::index_prefix`]
    /// does for a database in memory. Over the network, the children of an interior page that can
    /// hold the prefix are fetched together, so a descent costs a round trip a level.
    #[cfg(remote)]
    pub(crate) fn index_prefix(&self, root: u32, prefix: &[Value], visit: &mut dyn FnMut(Vec<Value>) -> bool) -> Result<()> {
        self.index_walk(root, prefix, visit, &mut std::collections::HashSet::new(), 0).map(drop)
    }

    /// The decoded record of the index cell at `off` of `page`. A key that has overflow pages (one
    /// longer than the index leaves hold) is refused: an index of tile keys has none.
    #[cfg(remote)]
    fn index_cell(&self, page: &[u8], off: usize, interior: bool) -> Result<Vec<Value>> {
        let start = if interior { off + 4 } else { off };
        let (size, n) = varint(page, start).ok_or_else(|| bad("cell"))?;
        let size = usize::try_from(size).map_err(|_| bad("cell"))?;
        let end = (start + n).checked_add(size).filter(|&end| size <= (self.usable - 12) * 64 / 255 - 23 && end <= page.len());
        let payload = end.map(|end| &page[start + n..end]).ok_or_else(|| Error::Unsupported("an index key with overflow pages".into()))?;
        self.decode_record(payload)
    }

    /// [`FileDb::index_prefix`] from page `n`: `false` once the walk is over (past the prefix, or
    /// stopped by `visit`). `visited` holds the pages already read: a page reached twice is corrupt.
    #[cfg(remote)]
    fn index_walk(
        &self,
        n: u32,
        prefix: &[Value],
        visit: &mut dyn FnMut(Vec<Value>) -> bool,
        visited: &mut std::collections::HashSet<u32>,
        depth: usize,
    ) -> Result<bool> {
        use std::cmp::Ordering;
        if depth > 64 {
            return Err(bad("b-tree too deep"));
        }
        if !visited.insert(n) {
            return Err(bad("b-tree page reached twice"));
        }
        let page = self.page(n)?;
        let h = if n == 1 { 100 } else { 0 };
        let interior = match page[h] {
            0x02 => true,
            0x0a => false,
            _ => return Err(bad("unsupported page type")),
        };
        let cells = u16::from_be_bytes([page[h + 3], page[h + 4]]) as usize;
        let header = if interior { 12 } else { 8 };
        let offset = |c: usize| cell_pointer(&page, h + header + 2 * c);
        // The first cell not ordered before the prefix, and the first ordered after it: the
        // children from the first cell's through the second's can hold the prefix.
        let order = |c: usize| -> Result<Ordering> {
            Ok(sqlite::compare_prefix(&self.index_cell(&page, offset(c)?, interior)?, prefix, self.encoding))
        };
        let (mut lo, mut hi) = (0, cells);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if order(mid)? == Ordering::Less { lo = mid + 1 } else { hi = mid }
        }
        let (mut end, mut top) = (lo, cells);
        while end < top {
            let mid = (end + top) / 2;
            if order(mid)? == Ordering::Greater { top = mid } else { end = mid + 1 }
        }
        let child = |c: usize| -> Result<u32> {
            let off = offset(c)?;
            Ok(u32::from_be_bytes(page.get(off..off + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("cell"))?))
        };
        let right = if interior { u32::from_be_bytes(page[h + 8..h + 12].try_into().map_err(|_| bad("page"))?) } else { 0 };
        if interior && let Some(budget) = self.prefetch_budget() {
            let mut children = (lo..cells.min(end + 1)).map(&child).collect::<Result<Vec<_>>>()?;
            if end >= cells {
                children.push(right);
            }
            // Not all of them: a walk that stops early (one record of a zoom level, a column's
            // rows) reads the first ones alone, and the others are fetched as it reaches them.
            children.truncate(budget.min(INDEX_CHILDREN));
            self.prefetch(children)?;
        }
        for c in lo..cells {
            let off = offset(c)?;
            if interior && !self.index_walk(child(c)?, prefix, visit, visited, depth + 1)? {
                return Ok(false);
            }
            let record = self.index_cell(&page, off, interior)?;
            if sqlite::compare_prefix(&record, prefix, self.encoding) != Ordering::Equal || !visit(record) {
                return Ok(false);
            }
        }
        if interior {
            return self.index_walk(right, prefix, visit, visited, depth + 1);
        }
        Ok(true)
    }

    /// The root page and `CREATE TABLE` statement of a rowid table.
    pub(crate) fn table_root(&self, name: &str) -> Result<(u32, String)> {
        for (kind, table, _, root, sql) in &self.schema {
            if kind != "table" || !table.eq_ignore_ascii_case(name) {
                continue;
            }
            if *root == 0 {
                return Err(bad(&format!("'{name}' is a virtual table")));
            }
            if sql.to_ascii_uppercase().split_whitespace().collect::<Vec<_>>().join(" ").contains("WITHOUT ROWID") {
                return Err(bad(&format!("'{name}' is a WITHOUT ROWID table, which is not supported")));
            }
            return Ok((*root, sql.clone()));
        }
        Err(bad(&format!("no table '{name}'")))
    }
}

/// Rows `(rowid, payload)`.
pub(crate) type Rows = Vec<(i64, Vec<u8>)>;

/// A position in a table b-tree: for each level from the root down, the pages still to visit
/// (each interior page is visited once).
pub(crate) struct Cursor {
    stack: Vec<Level>,
    /// The pages visited: a b-tree reaches each page once, so a page reached twice is corrupt
    /// (a cycle, or interior pages sharing children, which would otherwise visit exponentially
    /// many leaves).
    visited: Option<PageSet>,
    /// A bounded traversal caps page visits without keeping a dataset-sized visited set.
    pages_left: u64,
    /// The depth (in levels from the root, which is 1) of the leaf pages, once one was reached or
    /// looked at.
    leaf_depth: Option<usize>,
    /// Whether the gaps between a window's leaves are their rows' overflow pages, once the scan
    /// has looked (see [`FileDb::stretch`]).
    ordered: Option<bool>,
}

/// The pages fetched with a window of `ahead` for the next one, from the next window's interior
/// pages `extra`: those that lie within two budgets past the window's pages come with the pages
/// between, as one range, scattered each is a request that waits for a place behind the data's;
/// the others, kept as they are.
fn fill_extra(mut extra: Vec<u32>, ahead: &[u32], budget: usize) -> Vec<u32> {
    if let (Some(&from), Some(&to)) = (ahead.iter().max(), extra.iter().max())
        && ahead.is_sorted()
        && to > from
        && ((to - from) as usize) <= 2 * budget
    {
        extra.retain(|&p| p <= from);
        extra.extend(from + 1..=to);
    }
    extra
}

/// Whether `leaves` leaf pages in a span of `span` pages lie close: rows no longer than a page,
/// with now and then a row's overflow pages or an interior page between them.
fn is_dense(span: usize, leaves: usize) -> bool {
    span <= leaves.saturating_add(leaves / 2)
}

/// The longest level of interior pages whose pages the scan fetches all together, at its first.
const SHORT_LEVEL: usize = 32;
/// How many of the first pages of a longer level the scan fetches at its first.
const PROBE_PAGES: usize = 8;

/// How many of the first children of an interior page the scan fetches to learn what they are,
/// at most one budget of pages.
fn probe_len(children: usize, budget: usize) -> usize {
    (if children <= SHORT_LEVEL { children } else { PROBE_PAGES }).min(budget).max(1)
}

/// The pages of a level of a [`Cursor`]: `pages[next..]` are still to visit. A remote file's
/// pages are fetched a window at a time: those before `fetched`, and the children of those
/// before `children_fetched`.
struct Level {
    pages: Vec<u32>,
    next: usize,
    fetched: usize,
    children_fetched: usize,
    /// The children of the interior pages of `pages` whose own pages were fetched, and read, with
    /// an earlier window's data, by their index in `pages`: the next window of leaf pages is chosen
    /// from them without reading those pages again, whatever the cache has evicted. They are kept
    /// until the scan reaches the page, so as many as one window reads ahead.
    lookahead: std::collections::BTreeMap<usize, Vec<u32>>,
    /// How many windows of this level were fetched.
    windows: usize,
}

impl Level {
    fn new(pages: Vec<u32>, fetched: usize) -> Self {
        Level { pages, next: 0, fetched, children_fetched: 0, lookahead: Default::default(), windows: 0 }
    }

    /// Fetches, in one round, the window of leaf pages that starts with the `children` of this
    /// level's interior page `at`: those of the next interior pages of the level that fit the
    /// budget come with them, and, from the third window on, the next window's interior pages.
    /// Returns how many of `children` the window holds. Nothing is fetched when an earlier window
    /// held them.
    fn fetch_window(&mut self, db: &FileDb, at: usize, children: &[u32], budget: usize, ordered: &mut Option<bool>) -> Result<usize> {
        // The children of this page and, while they fit, of the next pages of its
        // level fetched with it, in one prefetch: a round for many leaf pages.
        let mut fetched = children.len().min(budget);
        if at < self.children_fetched {
            return Ok(fetched);
        }
        // The next pages of the level that the scan reads, fetched together: about as many as the
        // budget left holds at this page's fanout, and the one it stops at. Those fetched with the
        // previous window are held. A page that cannot be fetched is left for the scan to report.
        let reads = if fetched < budget { 1 + (budget - fetched) / fetched.max(1) } else { 0 };
        let sibling_end = self.pages.len().min(at + 1 + reads);
        let missing = (at + 1..sibling_end).filter(|i| !self.lookahead.contains_key(i)).map(|i| self.pages[i]);
        let _ = db.prefetch(missing);
        let mut ahead = children[..fetched].to_vec();
        let mut end = at + 1;
        while end < sibling_end && ahead.len() < budget {
            let more = match self.lookahead.get(&end) {
                Some(held) => held.clone(),
                None => {
                    // A page that cannot be read is left for the scan to report.
                    let Ok(sibling) = db.page(self.pages[end]) else { break };
                    let sh = if self.pages[end] == 1 { 100 } else { 0 };
                    if sibling[sh] == 0x05 { interior_children(&sibling, sh).unwrap_or_default() } else { Vec::new() }
                }
            };
            if more.is_empty() || ahead.len() + more.len() > budget {
                break;
            }
            ahead.extend(more);
            end += 1;
        }
        // From the third window on (so that a read that stops early, with a limit, fetches no
        // more than it did), the interior pages of the next window come with this one's data, in
        // the same round, and are kept: the next window then needs no round of its own. A table
        // written in order holds them among the next window's leaves, so when they lie within two
        // budgets past this window's pages, those pages are asked for with them: scattered, each
        // is a request that waits for a place behind the data's. One more than the next window
        // reads (see `reads`), which asks for it first.
        let next_end = self.pages.len().min(end + reads + 1);
        // Leaves with overflow pages between them fill a window by themselves (see `stretch`): the
        // next window's interior pages come alone, without the pages up to them.
        let sparse = ahead.is_sorted()
            && ahead.last().zip(ahead.first()).is_some_and(|(l, f)| !is_dense(((l - f) as usize).saturating_add(1), ahead.len()));
        let next: Vec<usize> =
            if self.windows < 2 { Vec::new() } else { (end..next_end).filter(|i| !self.lookahead.contains_key(i)).collect() };
        let next_pages = next.iter().map(|&i| self.pages[i]).collect();
        let extra = if sparse { next_pages } else { fill_extra(next_pages, &ahead, budget) };
        // Where the rows' overflow pages did not all fit, the pages past them are fetched again
        // with theirs.
        let covered = db.prefetch_scan(&ahead, &extra, budget, ordered)?;
        if covered < ahead.len() {
            (end, fetched) = (at + 1, fetched.min(covered));
        }
        for i in next {
            let Ok(sibling) = db.page(self.pages[i]) else { break };
            let sh = if self.pages[i] == 1 { 100 } else { 0 };
            if sibling[sh] == 0x05
                && let Ok(held) = interior_children(&sibling, sh)
            {
                self.lookahead.insert(i, held);
            }
        }
        self.children_fetched = end;
        self.windows += 1;
        Ok(fetched)
    }
}

impl Cursor {
    /// The rows `(rowid, payload)` of the next leaf page; `None` past the last.
    pub(crate) fn next_leaf(&mut self, db: &FileDb) -> Result<Option<Rows>> {
        let Some(LeafPage { page, cells, .. }) = self.next_leaf_page(db)? else { return Ok(None) };
        let mut out = Vec::with_capacity(cells.len());
        for cell in cells {
            let payload = db.payload_checked(&page, cell.payload_start, cell.payload_size, false, |p| match self.visited.as_mut() {
                Some(visited) => visited.insert(p),
                None => Err(bad("missing page tracking")),
            })?;
            out.push((cell.rowid, payload));
        }
        Ok(Some(out))
    }

    /// Whether the children of an interior page at `depth` are leaves: known once a leaf was
    /// reached, else by reading the first child, which the scan reads next whatever they are. The
    /// first children are fetched together (all of a short level, which then stays cached as the
    /// scan goes on): the whole level of a long one would cost a round trip for every 8 of its
    /// pages before any data.
    fn children_are_leaves(leaf_depth: &mut Option<usize>, db: &FileDb, depth: usize, children: &[u32], budget: usize) -> bool {
        if let Some(leaf_depth) = *leaf_depth {
            return depth + 1 >= leaf_depth;
        }
        let _ = db.prefetch(children[..probe_len(children.len(), budget)].iter().copied());
        // A page that cannot be read is left for the scan to report, and tells nothing of the depth.
        let Ok(first) = db.page(children[0]) else { return true };
        let leaves = first[if children[0] == 1 { 100 } else { 0 }] == 0x0d;
        if leaves {
            *leaf_depth = Some(depth + 1);
        }
        leaves
    }

    fn next_leaf_page(&mut self, db: &FileDb) -> Result<Option<LeafPage>> {
        loop {
            let depth = self.stack.len();
            let Some(level) = self.stack.last_mut() else { break };
            let Some(&n) = level.pages.get(level.next) else {
                self.stack.pop();
                continue;
            };
            if level.next == level.fetched
                && let Some(budget) = db.prefetch_budget()
            {
                let end = level.pages.len().min(level.next + budget);
                level.fetched = level.next + db.prefetch_scan(&level.pages[level.next..end], &[], budget, &mut self.ordered)?;
            }
            let at = level.next;
            level.next += 1;
            if depth > 64 {
                return Err(bad("b-tree too deep"));
            }
            if let Some(visited) = &mut self.visited {
                visited.insert(n)?;
            } else {
                self.pages_left =
                    self.pages_left.checked_sub(1).ok_or_else(|| bad("b-tree visits more pages than the database contains"))?;
            }
            // An interior page read with an earlier window is not read again.
            let children = match level.lookahead.remove(&at) {
                Some(children) => children,
                None => {
                    let page = db.page(n)?;
                    let h = if n == 1 { 100 } else { 0 };
                    match page[h] {
                        0x05 => interior_children(&page, h)?,
                        0x0d => {
                            self.leaf_depth = Some(depth);
                            let cells = sqlite::table_leaf_cells(&page, n, db.usable)?;
                            return Ok(Some(LeafPage { number: n, page, cells }));
                        }
                        _ => return Err(bad("unsupported page type")),
                    }
                }
            };
            let mut fetched = 0;
            if let Some(budget) = db.prefetch_budget() {
                if Self::children_are_leaves(&mut self.leaf_depth, db, depth, &children, budget) {
                    fetched = level.fetch_window(db, at, &children, budget, &mut self.ordered)?;
                } else {
                    // The interior pages below are fetched as the leaves' parents ask for them,
                    // with the data: only the first, which tells the scan what the level holds.
                    let _ = db.prefetch(children[..probe_len(children.len(), budget)].iter().copied());
                    fetched = children.len();
                }
            }
            self.stack.push(Level::new(children, fetched));
        }
        Ok(None)
    }
}

struct LeafPage {
    number: u32,
    page: Vec<u8>,
    cells: Vec<sqlite::TableLeafCell>,
}

/// A cursor that inspects one leaf's rowid and payload lengths before reading overflow pages.
pub(crate) struct RecordCursor {
    tree: Cursor,
    leaf: Option<LeafPage>,
    index: usize,
    previous: Option<i64>,
}

impl RecordCursor {
    pub(crate) fn peek(&mut self, db: &FileDb) -> Result<Option<(i64, usize)>> {
        loop {
            if let Some(cell) = self.leaf.as_ref().and_then(|leaf| leaf.cells.get(self.index)) {
                if self.previous.is_some_and(|previous| cell.rowid <= previous) {
                    return Err(bad("table rowids are not strictly increasing"));
                }
                return Ok(Some((cell.rowid, cell.payload_size)));
            }
            self.leaf = self.tree.next_leaf_page(db)?;
            self.index = 0;
            if self.leaf.is_none() {
                return Ok(None);
            }
        }
    }

    pub(crate) fn read(&self, db: &FileDb) -> Result<Vec<u8>> {
        let leaf = self.leaf.as_ref().ok_or_else(|| bad("no current leaf page"))?;
        let cell = leaf.cells.get(self.index).ok_or_else(|| bad("no current row"))?;
        db.payload(leaf.number, &leaf.page, cell.payload_start, cell.payload_size, true)
    }

    pub(crate) fn advance(&mut self) {
        self.previous = self.leaf.as_ref().and_then(|leaf| leaf.cells.get(self.index)).map(|cell| cell.rowid);
        self.index += 1;
    }
}

fn spend_metadata(remaining: &mut usize, size: usize) -> Result<()> {
    *remaining =
        remaining.checked_sub(size).ok_or_else(|| Error::ResourceLimit("SQLite metadata exceeds the feature cursor limit".into()))?;
    Ok(())
}

impl Tables for FileDb {
    fn schema(&self) -> Result<Vec<SchemaEntry>> {
        Ok(self.schema.clone())
    }

    fn table(&self, name: &str) -> Result<Table> {
        let (root, sql) = self.table_root(name)?;
        let columns: Vec<String> = sqlite::column_types(&sql).into_iter().map(|(n, _)| n).collect();
        let rowid_col = sqlite::rowid_column(&sql);
        let mut rows = Vec::new();
        let mut cursor = self.cursor(root);
        while let Some(leaf) = cursor.next_leaf(self)? {
            for (rowid, payload) in leaf {
                rows.push(row_values(self, &payload, rowid, columns.len(), rowid_col)?);
            }
        }
        Ok(Table { columns, rows })
    }

    /// A level of the tree at a time from the root down, then the overflow pages of the rows
    /// found ([`FileDb::prefetch_chains`]). Each prefetch asks for at most
    /// [`FileDb::prefetch_budget`] pages, so only the leaves of the first ids, and the overflow
    /// pages of those that half the budget holds (the first id's, whatever they take), may be
    /// fetched.
    fn prefetch_rows(&self, root: u32, ids: &[i64]) -> Result<usize> {
        let Some(budget) = self.prefetch_budget() else { return Ok(ids.len()) };
        // A page that cannot be read ends the prefetch: the lookups report it if they reach it.
        let mut covered = 0;
        let _ = self.descend_rows(root, ids, budget, &mut covered);
        Ok(covered)
    }

    fn lookup(&self, root: u32, rowid: i64) -> Result<Option<Vec<u8>>> {
        self.lookup_bounded(root, rowid, None).map(|record| record.map(|(_, payload)| payload))
    }
}

impl FileDb {
    /// Looks up an encoded record. A payload `limit`, when given, is checked before overflow
    /// allocation, and the payload buffer is then allocated once at its full size.
    pub(crate) fn lookup_bounded(&self, root: u32, rowid: i64, limit: Option<usize>) -> Result<Option<(usize, Vec<u8>)>> {
        let mut path = self.lookup_path.lock().map_err(|_| bad("page path lock"))?;
        let mut n = root;
        for depth in 0..64 {
            if path.get(depth).is_none_or(|(p, _)| *p != n) {
                path.truncate(depth);
                path.push((n, self.page(n)?));
            }
            let page = &path[depth].1;
            let h = if n == 1 { 100 } else { 0 };
            match page[h] {
                0x05 => n = child(page, h, rowid)?,
                0x0d => {
                    return match sqlite::table_leaf_find(page, n, self.usable, rowid)? {
                        Some(cell) => {
                            if let Some(limit) = limit {
                                crate::vector::cursor::check_size(cell.payload_size, limit, "stored GeoPackage feature record")?;
                            }
                            self.payload(n, page, cell.payload_start, cell.payload_size, limit.is_some())
                                .map(|payload| Some((cell.payload_size, payload)))
                        }
                        None => Ok(None),
                    };
                }
                _ => return Err(bad("unsupported page type")),
            }
        }
        Err(bad("b-tree too deep"))
    }
}

/// How many pages of an overflow chain to ask for from page `next`, `left` of them left, after
/// asking for `run` pages (0 for none: a prefetch fetched those before) and reading page `prev`
/// (0 before the first): the rest of the chain from its first page, or where it goes on in
/// order from pages a prefetch fetched (a file written in order holds them together); one page
/// past a jump, then twice the last run while it goes on in order. The pages asked for and not
/// held stay fewer than three times those held.
fn next_run(run: usize, prev: u32, next: u32, left: usize) -> usize {
    let run = if prev == 0 || (run == 0 && next == prev.wrapping_add(1)) {
        left
    } else if next == prev.wrapping_add(1) {
        run * 2
    } else {
        1
    };
    run.clamp(1, left.max(1))
}

/// The children of interior table b-tree page `page` (its header at `h`): its cells' left
/// children, then its right-most pointer.
fn interior_children(page: &[u8], h: usize) -> Result<Vec<u32>> {
    let cells = u16::from_be_bytes([page[h + 3], page[h + 4]]) as usize;
    let mut children = Vec::with_capacity(cells + 1);
    for c in 0..cells {
        let off = cell_pointer(page, h + 12 + 2 * c)?;
        children.push(u32::from_be_bytes(page.get(off..off + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("cell"))?));
    }
    children.push(u32::from_be_bytes(page[h + 8..h + 12].try_into().map_err(|_| bad("page"))?));
    Ok(children)
}

/// The child of interior table b-tree page `page` (its header at `h`) whose rows hold `rowid`.
fn child(page: &[u8], h: usize, rowid: i64) -> Result<u32> {
    let cells = u16::from_be_bytes([page[h + 3], page[h + 4]]) as usize;
    let cell = |c: usize| cell_pointer(page, h + 12 + 2 * c);
    let (mut lo, mut hi) = (0, cells);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let (key, _) = varint(page, cell(mid)? + 4).ok_or_else(|| bad("cell"))?;
        if key < rowid { lo = mid + 1 } else { hi = mid }
    }
    if lo < cells {
        let off = cell(lo)?;
        Ok(u32::from_be_bytes(page.get(off..off + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("cell"))?))
    } else {
        Ok(u32::from_be_bytes(page[h + 8..h + 12].try_into().map_err(|_| bad("page"))?))
    }
}

/// A row's values from its record, as [`crate::drivers::sqlite::Db::table`] gives them: padded to the table's columns,
/// the rowid alias column filled in.
pub(crate) fn row_values(db: &FileDb, payload: &[u8], rowid: i64, columns: usize, rowid_col: Option<usize>) -> Result<Vec<Value>> {
    let mut v = db.decode_record(payload)?;
    v.resize(columns.max(v.len()), Value::Null);
    if let Some(c) = rowid_col
        && v[c] == Value::Null
    {
        v[c] = Value::Int(rowid);
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Interior pages that share children (each page's cell and right-most pointer naming the
    /// next page) are an error, as in the in-memory reader: a cursor over them would visit
    /// 2^depth leaves. Five levels here would visit the leaf 32 times.
    #[test]
    fn b_tree_pages_reached_twice_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dag.gpkg");
        std::fs::write(&path, crate::drivers::sqlite::fixtures::shared_children(5)).unwrap();
        let error = FileDb::open(path.to_str().unwrap()).err().expect("an error");
        assert!(error.to_string().contains("reached twice"), "{error}");
    }

    #[test]
    fn cyclic_overflow_chains_are_errors() {
        use crate::drivers::sqlite::fixtures;
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("self.gpkg", fixtures::cyclic_overflow_self()),
            ("pair.gpkg", fixtures::cyclic_overflow_pair()),
            ("single.gpkg", fixtures::cyclic_overflow_single_page()),
            ("shared.gpkg", fixtures::shared_overflow_cells()),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let db = open_raw_without_schema(&path);
            let mut cursor = db.cursor(1);
            assert!(cursor.next_leaf(&db).is_err(), "{name}: cursor should reject cyclic/shared overflow");
            if name != "shared.gpkg" {
                assert!(db.lookup(1, 1).is_err(), "{name}: lookup should reject cyclic overflow");
            }
        }

        // Cross-leaf shared overflow page across cursor leaf steps.
        let shared_leaves_path = dir.path().join("shared_leaves.gpkg");
        std::fs::write(&shared_leaves_path, fixtures::shared_overflow_leaves()).unwrap();
        let db = open_raw_without_schema(&shared_leaves_path);
        let mut cursor = db.cursor(1);
        assert!(cursor.next_leaf(&db).unwrap().is_some());
        assert!(cursor.next_leaf(&db).is_err());

        // Cross-leaf disjoint overflow chains succeed across cursor leaf steps and lookup.
        let disjoint_leaves_path = dir.path().join("disjoint_leaves.gpkg");
        std::fs::write(&disjoint_leaves_path, fixtures::disjoint_overflow_leaves()).unwrap();
        let db = open_raw_without_schema(&disjoint_leaves_path);
        let mut cursor = db.cursor(1);
        let leaf1 = cursor.next_leaf(&db).unwrap().unwrap();
        let leaf2 = cursor.next_leaf(&db).unwrap().unwrap();
        assert!(cursor.next_leaf(&db).unwrap().is_none());
        assert_eq!((leaf1.len(), leaf1[0].0, leaf1[0].1[3]), (1, 1, 1));
        assert_eq!((leaf2.len(), leaf2[0].0, leaf2[0].1[3]), (1, 2, 2));
        assert_eq!(db.lookup(1, 1).unwrap().unwrap()[3], 1);
        assert_eq!(db.lookup(1, 2).unwrap().unwrap()[3], 2);
        assert!(db.lookup(1, 3).unwrap().is_none());

        // Also test FileDb::lookup directly on a valid empty-schema DB with a cyclic overflow
        // leaf on page 2 (`3 -> 3`).
        let mut b = fixtures::database(3);
        b[100] = 0x0d; // empty valid schema leaf on page 1
        b[512] = 0x0d; // leaf table on page 2
        b[512 + 3..512 + 5].copy_from_slice(&1u16.to_be_bytes());
        b[512 + 8..512 + 10].copy_from_slice(&200u16.to_be_bytes());
        let start = fixtures::write_leaf_cell(&mut b, 2, 200, 1, 92 + 2 * 508);
        b[start + 92..start + 96].copy_from_slice(&3u32.to_be_bytes());
        b[1024..1028].copy_from_slice(&3u32.to_be_bytes());
        let path = dir.path().join("lookup_cycle.gpkg");
        std::fs::write(&path, b).unwrap();
        let db = FileDb::open(path.to_str().unwrap()).unwrap();
        assert!(db.lookup(2, 1).is_err());
    }

    #[test]
    fn aliased_and_overlapping_leaf_cells_are_errors() {
        use crate::drivers::sqlite::fixtures;
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [("aliased.gpkg", fixtures::aliased_leaf_cells()), ("overlapping.gpkg", fixtures::overlapping_leaf_cells())] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let db = open_raw_without_schema(&path);
            let mut cursor = db.cursor(1);
            assert!(cursor.next_leaf(&db).is_err(), "{name}: cursor should reject aliased/overlapping cells");
            // A lookup reads one payload by binary search, so it returns the single matching cell.
            assert!(db.lookup(1, 1).unwrap().is_some(), "{name}: lookup returns one cell");
        }

        // Cell pointer falling inside the page header / cell pointer array (`104 < 110`).
        let mut b = fixtures::database(2);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&1u16.to_be_bytes());
        b[108..110].copy_from_slice(&104u16.to_be_bytes());
        let header_path = dir.path().join("header_overlap.gpkg");
        std::fs::write(&header_path, b).unwrap();
        let db = open_raw_without_schema(&header_path);
        assert!(db.lookup(1, 1).is_err());
    }

    /// A bbox read looks up the rows its R-tree finds in ascending rowid order, and reads each page
    /// on the way once, not the root and interior pages again for every row. Lookups return what a
    /// scan of the table returns, in any order, and nothing for a rowid the table lacks.
    #[test]
    fn rtree_lookups_read_each_page_once() {
        use crate::vector::{Feature, FieldDef, FieldType, FieldValue, Geometry, Layer};
        let mut layer = Layer::new("points");
        layer.add_field(FieldDef::new("name", FieldType::Text));
        for i in 0..3000 {
            layer.push(Feature {
                fid: i,
                geometry: Some(Geometry::point(i as f64, 0.0)),
                attributes: vec![FieldValue::Text(format!("row {i} {}", "x".repeat(120)))],
            });
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("points.gpkg");
        std::fs::write(&path, crate::drivers::vector::geopackage::to_bytes(&[layer]).unwrap()).unwrap();
        let db = FileDb::open(path.to_str().unwrap()).unwrap();
        let (root, _) = db.table_root("points").unwrap();
        assert_eq!(db.page(root).unwrap()[0], 0x05, "the table's root is an interior page");

        let ids =
            crate::drivers::vector::gpkg_read::rtree_candidates(&db, "rtree_points_geom", (100.0, -1.0, 1100.0, 1.0)).unwrap().unwrap();
        db.reads.lock().unwrap().clear();
        let found: Vec<(i64, Vec<u8>)> = ids.iter().map(|&id| (id, db.lookup(root, id).unwrap().unwrap())).collect();
        let reads = db.reads.lock().unwrap().clone();
        let distinct: std::collections::HashSet<_> = reads.iter().collect();
        assert_eq!(found.len(), 1001);
        assert_eq!(reads.len(), distinct.len(), "pages read more than once: {} reads of {} pages", reads.len(), distinct.len());

        let mut scanned = Vec::new();
        let mut cursor = db.cursor(root);
        while let Some(leaf) = cursor.next_leaf(&db).unwrap() {
            scanned.extend(leaf.into_iter().filter(|(id, _)| ids.contains(id)));
        }
        assert_eq!(found, scanned);
        // Backwards, and between rowids the table lacks.
        for (id, payload) in found.iter().rev() {
            assert!(db.lookup(root, -id).unwrap().is_none());
            assert_eq!(&db.lookup(root, *id).unwrap().unwrap(), payload);
            assert!(db.lookup(root, id + 1_000_000).unwrap().is_none());
        }
    }

    /// A remote row whose 40 overflow pages are spread over the file (a file whose free pages
    /// were reused) is read with its pages and few others, in fewer rounds where the chain goes
    /// on in order: a jump at every page, in pairs, once and then in order, or none. With a cache
    /// whose prefetch budget (16 pages) is shorter than the chain, the read fetches the rest
    /// itself, at once where it goes on in order.
    #[cfg(remote)]
    #[test]
    fn remote_overflow_chains_that_jump_fetch_their_pages() {
        use crate::drivers::sqlite::fixtures;
        let layouts: [(&str, Vec<u32>, usize); 4] = [
            ("every page", (0..40).map(|k| 1900 - 40 * k).collect(), 45),
            ("pairs", (0..40).map(|k| 1900 - 40 * (k / 2) + k % 2).collect(), 45),
            ("once", std::iter::once(1900).chain(100..139).collect(), 15),
            ("in order", (100..140).collect(), 4),
        ];
        for (name, chain, most_requests) in layouts {
            for cache_size in [1 << 20, 64 << 10] {
                let mut b = fixtures::database(2000);
                b[100] = 0x0d; // an empty schema
                b[512] = 0x0d; // page 2: a table leaf of one cell
                b[512 + 3..512 + 5].copy_from_slice(&1u16.to_be_bytes());
                b[512 + 8..512 + 10].copy_from_slice(&200u16.to_be_bytes());
                let start = fixtures::write_leaf_cell(&mut b, 2, 200, 1, 92 + 40 * 508);
                b[start + 92..start + 96].copy_from_slice(&chain[0].to_be_bytes());
                for (k, &p) in chain.iter().enumerate() {
                    let at = (p as usize - 1) * 512;
                    let next = chain.get(k + 1).copied().unwrap_or(0);
                    b[at..at + 4].copy_from_slice(&next.to_be_bytes());
                    b[at + 4..at + 512].fill(k as u8);
                }
                let size = b.len();
                let (base, seen) = crate::http::test_server(b);
                let http = crate::http::HttpOptions { block_size: 1024, cache_size, ..Default::default() };
                let remote = crate::http::Remote::Url(format!("{base}/chain.gpkg"));
                let db = FileDb::open_remote(crate::http::RangeReader::open_with(&remote, http.clone()).unwrap(), &http).unwrap();
                let rows = db.cursor(2).next_leaf(&db).unwrap().unwrap();
                assert_eq!((rows.len(), rows[0].1.len()), (1, 92 + 40 * 508), "{name}");
                assert!(rows[0].1[92..].chunks(508).enumerate().all(|(k, c)| c.iter().all(|&v| v == k as u8)), "{name}");
                let ranges: Vec<usize> = seen
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|r| {
                        let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                        b.parse::<usize>().unwrap().min(size - 1) + 1 - a.parse::<usize>().unwrap()
                    })
                    .collect();
                let fetched: usize = ranges.iter().sum();
                // The 40 pages in blocks of two, a run of 40 pages from the first, and the open.
                assert!(fetched <= 120 * 1024, "{name}, cache {cache_size}: fetched {fetched} bytes for 40 pages of 512");
                assert!(ranges.len() <= most_requests, "{name}, cache {cache_size}: {} requests", ranges.len());
            }
        }
    }

    /// A 4096-byte-page file of a table: a root (page 2) over `parents` interior pages of 8 leaves
    /// each, a row of a 10-byte payload to a leaf, rowids from 1. Each group's leaves are numbered
    /// in turn; its interior page follows them (`lead` 0, as SQLite writes a table) or comes after
    /// the leaves of the group `lead` before it. Returns the file and the last rowid.
    #[cfg(remote)]
    fn interior_tree_file(parents: usize, lead: usize) -> (Vec<u8>, i64) {
        use crate::drivers::vector::sqlite::varint;
        const PAGE: usize = 4096;
        let leaves_each = 8usize;
        let pages = 2 + parents * (leaves_each + 1);
        let mut b = vec![0u8; PAGE * pages];
        b[..16].copy_from_slice(b"SQLite format 3\0");
        b[16..18].copy_from_slice(&(PAGE as u16).to_be_bytes());
        (b[18], b[19], b[21], b[22], b[23]) = (1, 1, 64, 32, 32);
        b[28..32].copy_from_slice(&(pages as u32).to_be_bytes());
        b[44..48].copy_from_slice(&4u32.to_be_bytes());
        b[56..60].copy_from_slice(&1u32.to_be_bytes());
        b[100] = 0x0d; // page 1: an empty schema
        // Page `n` of `kind` with `cells` (bytes, written from the middle of the page).
        let write = |b: &mut [u8], n: usize, kind: u8, cells: &[Vec<u8>]| {
            let page = (n - 1) * PAGE;
            b[page] = kind;
            b[page + 3..page + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
            let first = if kind == 0x05 { 12 } else { 8 };
            let mut off = PAGE / 2;
            for (i, cell) in cells.iter().enumerate() {
                b[page + first + 2 * i..page + first + 2 + 2 * i].copy_from_slice(&(off as u16).to_be_bytes());
                b[page + off..page + off + cell.len()].copy_from_slice(cell);
                off += cell.len();
            }
        };
        // An interior page over `children` (page, largest rowid), the last one right-most.
        let interior = |b: &mut [u8], n: usize, children: &[(u32, i64)]| {
            let (last, cells) = children.split_last().unwrap();
            let cells: Vec<Vec<u8>> = cells
                .iter()
                .map(|&(child, key)| {
                    let mut cell = child.to_be_bytes().to_vec();
                    varint(&mut cell, key as u64);
                    cell
                })
                .collect();
            write(b, n, 0x05, &cells);
            b[(n - 1) * PAGE + 8..(n - 1) * PAGE + 12].copy_from_slice(&last.0.to_be_bytes());
        };
        // Page 2 is the root.
        let (mut parent_page, mut first_leaf, mut next) = (vec![0; parents], vec![0; parents], 3);
        for page in parent_page.iter_mut().take(lead) {
            (*page, next) = (next, next + 1);
        }
        for p in 0..parents {
            (first_leaf[p], next) = (next, next + leaves_each);
            if p + lead < parents {
                (parent_page[p + lead], next) = (next, next + 1);
            }
        }
        let (mut root, mut rowid) = (Vec::new(), 0i64);
        for p in 0..parents {
            let mut children = Vec::new();
            for k in 0..leaves_each {
                let n = first_leaf[p] + k;
                rowid += 1;
                // A row of a 10-byte payload.
                let mut cell = Vec::new();
                varint(&mut cell, 10);
                varint(&mut cell, rowid as u64);
                cell.extend([0; 10]);
                write(&mut b, n, 0x0d, &[cell]);
                children.push((n as u32, rowid));
            }
            interior(&mut b, parent_page[p], &children);
            root.push((parent_page[p] as u32, rowid));
        }
        interior(&mut b, 2, &root);
        (b, rowid)
    }

    /// A remote scan of a table with two levels of interior pages fetches together the interior
    /// pages each window's lookahead reads: those the root's prefetch fetched first have left the
    /// cache by the later windows (as in a file several times the cache), and read one by one,
    /// each was a round trip. Here interior pages of 8 leaves each, under a cache of four windows of
    /// 96 leaves: with 96 of them, the later windows' lookaheads read 49 evicted pages one by one;
    /// now at most 2 pages are read on their own (a window's first interior page).
    #[cfg(remote)]
    #[test]
    fn remote_scans_fetch_the_interior_pages_of_a_window_together() {
        const PAGE: usize = 4096;
        // A level of interior pages that fits a prefetch's budget, and one of several budgets; the
        // interior pages follow their leaves, or come 4 groups of leaves ahead of them, so that
        // the next window's lie partly before the pages of this one.
        for (parents, lead) in [(96usize, 0usize), (300, 0), (300, 4)] {
            let (b, rowid) = interior_tree_file(parents, lead);
            let (base, seen) = crate::http::test_server(b);
            // A prefetch budget of 96 pages, a quarter of the 384 the cache holds.
            let http = crate::http::HttpOptions { block_size: PAGE as u64, cache_size: 384 * PAGE as u64, ..Default::default() };
            let remote = crate::http::Remote::Url(format!("{base}/tree.gpkg"));
            let db = FileDb::open_remote(crate::http::RangeReader::open_with(&remote, http.clone()).unwrap(), &http).unwrap();
            let mut cursor = db.cursor(2);
            let mut rowids = Vec::new();
            while let Some(rows) = cursor.next_leaf(&db).unwrap() {
                rowids.extend(rows.into_iter().map(|(id, _)| id));
            }
            assert_eq!(rowids, (1..=rowid).collect::<Vec<_>>());
            let misses = db.misses.lock().unwrap().clone();
            assert!(misses.len() <= 2, "{} pages read alone: {misses:?}", misses.len());
            let requests = seen.lock().unwrap().len();
            assert!(requests <= 20 + parents / 3, "{requests} requests for {parents} interior pages");
        }
    }

    /// A scan that stops in its second window fetches only what two windows hold: the interior
    /// pages of the next window and the leaf pages between come with the data from the third window
    /// on, so that a read with a limit costs no more than it did.
    #[cfg(remote)]
    #[test]
    fn remote_scans_that_stop_in_the_second_window_fetch_nothing_ahead() {
        const PAGE: usize = 4096;
        for lead in [0usize, 4] {
            let (b, _) = interior_tree_file(300, lead);
            let size = b.len();
            let (base, seen) = crate::http::test_server(b);
            let http = crate::http::HttpOptions { block_size: PAGE as u64, cache_size: 384 * PAGE as u64, ..Default::default() };
            let remote = crate::http::Remote::Url(format!("{base}/tree.gpkg"));
            let db = FileDb::open_remote(crate::http::RangeReader::open_with(&remote, http.clone()).unwrap(), &http).unwrap();
            let mut cursor = db.cursor(2);
            // The first window holds the first 96 rows, the second the next 96.
            while let Some(rows) = cursor.next_leaf(&db).unwrap() {
                if rows[0].0 > 100 {
                    break;
                }
            }
            let bytes: usize = seen
                .lock()
                .unwrap()
                .iter()
                .map(|r| {
                    let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    b.parse::<usize>().unwrap().min(size - 1) + 1 - a.parse::<usize>().unwrap()
                })
                .sum();
            // Two windows of 96 leaves and their interior pages, and the root: 240 pages (347 when
            // the next window's pages are fetched with the second).
            assert!(bytes <= 256 * PAGE, "a read that stopped in the second window fetched {} pages, lead {lead}", bytes / PAGE);
        }
    }

    /// The pages asked for with a window for the next one keep the next window's interior pages
    /// that lie before the window's last page, and add the range past it.
    #[test]
    fn next_window_pages_fill_a_range_and_keep_the_pages_before_it() {
        let ahead = [10u32, 11, 12, 100];
        assert_eq!(fill_extra(vec![5, 50, 103, 104], &ahead, 96), [5, 50, 101, 102, 103, 104]);
        // Past two budgets, or from a window not in order: as they are.
        assert_eq!(fill_extra(vec![5, 300], &ahead, 96), [5, 300]);
        assert_eq!(fill_extra(vec![5, 103], &[100, 10], 96), [5, 103]);
    }

    /// The first children a scan probes are at most a budget of pages, and at least one.
    #[test]
    fn probes_are_bounded_by_the_budget() {
        assert_eq!((probe_len(100, 3), probe_len(100, 64), probe_len(5, 64), probe_len(5, 3), probe_len(5, 0)), (3, PROBE_PAGES, 5, 3, 1));
    }

    /// A table of rows with overflow pages, `layout[r]` being `(overflow, foreign)`: row `r` takes
    /// `overflow` overflow pages, and `foreign` pages of other tables (empty here) come before them.
    /// Written in order, the pages of a row come before its leaf, as SQLite lays them out; else
    /// all the overflow pages are at the end of the file, after the leaves and the other pages. Interior pages of 10
    /// leaves each come after them, and a root (page 2). Returns the file and the payload sizes.
    #[cfg(remote)]
    fn long_rows_file(layout: &[(usize, usize)], in_order: bool) -> (Vec<u8>, Vec<usize>) {
        use crate::drivers::vector::sqlite::varint;
        const PAGE: usize = 4096;
        // A payload that leaves exactly `overflow` full overflow pages after its local part.
        let local = ((PAGE - 12) * 32 / 255) - 23;
        let rows = layout.len();
        let sizes: Vec<usize> = layout.iter().map(|&(overflow, _)| local + overflow * (PAGE - 4)).collect();
        let parents = rows.div_ceil(10);
        let taken: usize = layout.iter().map(|&(overflow, foreign)| overflow + foreign + 1).sum();
        let foreign_total: usize = layout.iter().map(|&(_, foreign)| foreign).sum();
        let pages = 2 + taken + parents;
        let mut b = vec![0u8; PAGE * pages];
        b[..16].copy_from_slice(b"SQLite format 3\0");
        b[16..18].copy_from_slice(&(PAGE as u16).to_be_bytes());
        (b[18], b[19], b[21], b[22], b[23]) = (1, 1, 64, 32, 32);
        b[28..32].copy_from_slice(&(pages as u32).to_be_bytes());
        b[44..48].copy_from_slice(&4u32.to_be_bytes());
        b[56..60].copy_from_slice(&1u32.to_be_bytes());
        b[100] = 0x0d; // page 1: an empty schema
        // An interior page `n` over `children` (page, largest rowid), the last one right-most.
        let interior = |b: &mut [u8], n: usize, children: &[(u32, i64)]| {
            let (last, cells) = children.split_last().unwrap();
            let page = (n - 1) * PAGE;
            b[page] = 0x05;
            b[page + 3..page + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
            for (i, &(child, key)) in cells.iter().enumerate() {
                let mut cell = child.to_be_bytes().to_vec();
                varint(&mut cell, key as u64);
                b[page + 12 + 2 * i..page + 14 + 2 * i].copy_from_slice(&((PAGE / 2 + i * 6) as u16).to_be_bytes());
                b[page + PAGE / 2 + i * 6..page + PAGE / 2 + i * 6 + cell.len()].copy_from_slice(&cell);
            }
            b[page + 8..page + 12].copy_from_slice(&last.0.to_be_bytes());
        };
        let mut leaves = Vec::new();
        let (mut next_page, mut next_overflow) = (3, 3 + rows + foreign_total);
        for (r, &(overflow, foreign)) in layout.iter().enumerate() {
            // The leaves, each after its row's overflow pages, from page 3; or the leaves first
            // and the overflow pages after them.
            let (first_overflow, leaf) = if in_order {
                let first = next_page + foreign;
                next_page = first + overflow + 1;
                (first, first + overflow)
            } else {
                next_overflow += overflow;
                next_page += foreign + 1;
                (next_overflow - overflow, next_page - 1)
            };
            for k in 0..overflow {
                let page = (first_overflow + k - 1) * PAGE;
                let next = if k + 1 < overflow { (first_overflow + k + 1) as u32 } else { 0 };
                b[page..page + 4].copy_from_slice(&next.to_be_bytes());
            }
            let mut cell = Vec::new();
            varint(&mut cell, sizes[r] as u64);
            varint(&mut cell, r as u64 + 1);
            cell.extend(vec![0u8; local]);
            if overflow > 0 {
                cell.extend((first_overflow as u32).to_be_bytes());
            }
            let page = (leaf - 1) * PAGE;
            b[page] = 0x0d;
            b[page + 3..page + 5].copy_from_slice(&1u16.to_be_bytes());
            b[page + 8..page + 10].copy_from_slice(&((PAGE / 2) as u16).to_be_bytes());
            b[page + PAGE / 2..page + PAGE / 2 + cell.len()].copy_from_slice(&cell);
            leaves.push((leaf as u32, r as i64 + 1));
        }
        let first_parent = pages - parents + 1;
        let mut root = Vec::new();
        for (g, group) in leaves.chunks(10).enumerate() {
            interior(&mut b, first_parent + g, group);
            root.push(((first_parent + g) as u32, group.last().unwrap().1));
        }
        interior(&mut b, 2, &root);
        (b, sizes)
    }

    /// Scans a table of `layout` ([`long_rows_file`]) behind a test server, with a cache of 384
    /// pages (a prefetch budget of 96): checks the rows and returns the requests, the bytes they
    /// asked for and the size of the file.
    #[cfg(remote)]
    fn scan_long_rows(layout: &[(usize, usize)], in_order: bool) -> (usize, usize, usize) {
        let (b, sizes) = long_rows_file(layout, in_order);
        let file = b.len();
        let (base, seen) = crate::http::test_server(b);
        let http = crate::http::HttpOptions { block_size: 4096, cache_size: 384 * 4096, ..Default::default() };
        let remote = crate::http::Remote::Url(format!("{base}/long.gpkg"));
        let db = FileDb::open_remote(crate::http::RangeReader::open_with(&remote, http.clone()).unwrap(), &http).unwrap();
        let mut cursor = db.cursor(2);
        let mut found = Vec::new();
        while let Some(rows) = cursor.next_leaf(&db).unwrap() {
            found.extend(rows.into_iter().map(|(id, payload)| (id, payload.len())));
        }
        assert_eq!(found, (1..).zip(sizes).collect::<Vec<_>>());
        let seen = seen.lock().unwrap();
        let bytes = seen
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                b.parse::<usize>().unwrap().min(file - 1) + 1 - a.parse::<usize>().unwrap()
            })
            .sum();
        (seen.len(), bytes, file)
    }

    /// Rows of several overflow pages each: whether the overflow pages lie among the leaves or
    /// apart from them, a scan reads every row and fetches little more than the file; with them
    /// among the leaves it asks for a window's range at once, not a request for each leaf.
    #[cfg(remote)]
    #[test]
    fn remote_scans_of_long_rows_fetch_ranges() {
        // With the overflow pages apart, the scan is what it was: the pages of a window are asked
        // for by leaf, and the bytes vary a little with the order the requests are served in.
        for (in_order, most_requests, slack) in [(true, 80, 16), (false, 260, 4)] {
            let (requests, bytes, file) = scan_long_rows(&vec![(3, 0); 400], in_order);
            assert!(requests <= most_requests, "{requests} requests for 400 rows, in order: {in_order}");
            assert!(bytes < file + file / slack, "{bytes} bytes of {file}, in order: {in_order}");
        }
    }

    /// A table written in turns with others, from its 100th row on (9 pages of another table
    /// before each row's 3 overflow pages), has its leaves' gaps filled by pages that are not its
    /// own: the scan then goes by the leaves as it did, after one window of a range.
    #[cfg(remote)]
    #[test]
    fn remote_scans_of_long_rows_written_in_turns_stop_asking_for_ranges() {
        let layout: Vec<_> = (0..400).map(|r| (3, if r < 100 { 0 } else { 9 })).collect();
        let (requests, bytes, file) = scan_long_rows(&layout, true);
        // The table's 1,600 pages and one range of two budgets (the whole file is 4,300).
        assert!(bytes <= (1600 + 192) * 4096 * 11 / 10, "{bytes} bytes of {file}");
        assert!(requests <= 700, "{requests} requests");
    }

    /// A table whose rows grew after other tables were written has its overflow pages after the
    /// leaves, and other tables' pages between the leaves: the scan stops asking for ranges after
    /// one window, which the first leaf's 3 overflow pages let through.
    #[cfg(remote)]
    #[test]
    fn remote_scans_of_long_rows_whose_overflow_pages_lie_elsewhere_stop_asking_for_ranges() {
        let (requests, bytes, file) = scan_long_rows(&vec![(3, 4); 400], false);
        // The table's 1,600 pages and one range of two budgets (the whole file is 3,600).
        assert!(bytes <= (1600 + 192) * 4096 * 11 / 10, "{bytes} bytes of {file}, {requests} requests");
    }

    /// A table that starts with a short row (no overflow page) and goes on with long ones is
    /// asked for by range from its second window on.
    #[cfg(remote)]
    #[test]
    fn remote_scans_of_long_rows_after_a_short_row_fetch_ranges() {
        let layout: Vec<_> = (0..400).map(|r| (if r == 0 { 0 } else { 3 }, 0)).collect();
        let (requests, bytes, file) = scan_long_rows(&layout, true);
        // A range for each window, and the next window's 9 interior pages with it.
        assert!(requests <= 200, "{requests} requests");
        assert!(bytes < file + file / 10, "{bytes} bytes of {file}");
    }

    /// A range of a table written in order with a page of another table before each row: a request
    /// that holds one of those pages fails, from the 100th row on, and the rows are still read.
    #[cfg(remote)]
    #[test]
    fn remote_scans_of_long_rows_read_past_other_tables_pages_that_fail() {
        let (b, sizes) = long_rows_file(&vec![(3, 1); 400], true);
        // Row `r`'s foreign page is page 3 + 5r, at the byte offset of page 2 + 5r from 0.
        let foreign =
            |first: usize, last: usize| (first / 4096..=last / 4096).any(|p| (2 + 500..2 + 5 * 400).contains(&p) && (p - 2) % 5 == 0);
        let (base, _) = crate::http::test_server_failing(b, foreign);
        let http = crate::http::HttpOptions { block_size: 4096, cache_size: 384 * 4096, max_retry: 0, ..Default::default() };
        let remote = crate::http::Remote::Url(format!("{base}/long.gpkg"));
        let db = FileDb::open_remote(crate::http::RangeReader::open_with(&remote, http.clone()).unwrap(), &http).unwrap();
        let mut cursor = db.cursor(2);
        let mut found = Vec::new();
        while let Some(rows) = cursor.next_leaf(&db).unwrap() {
            found.extend(rows.into_iter().map(|(id, payload)| (id, payload.len())));
        }
        assert_eq!(found, (1..).zip(sizes).collect::<Vec<_>>());
    }

    /// Scans a table of `layout` ([`long_rows_file`]) behind a test server, with the cache of
    /// [`scan_long_rows`], and returns the level of the leaves' parents as it is after each leaf.
    #[cfg(remote)]
    fn parents_while_scanning(layout: &[(usize, usize)], in_order: bool) -> Vec<(usize, usize, usize)> {
        let (b, _) = long_rows_file(layout, in_order);
        let (base, _) = crate::http::test_server(b);
        let http = crate::http::HttpOptions { block_size: 4096, cache_size: 384 * 4096, ..Default::default() };
        let remote = crate::http::Remote::Url(format!("{base}/long.gpkg"));
        let db = FileDb::open_remote(crate::http::RangeReader::open_with(&remote, http.clone()).unwrap(), &http).unwrap();
        let mut cursor = db.cursor(2);
        let mut seen = Vec::new();
        while cursor.next_leaf(&db).unwrap().is_some() {
            if let Some(level) = cursor.stack.get(1) {
                seen.push((level.next, level.children_fetched, level.lookahead.len()));
            }
        }
        seen
    }

    /// Rows with overflow pages between their leaves still have the next window's interior pages
    /// asked for with a window's data, so that the next window needs no round of its own.
    #[cfg(remote)]
    #[test]
    fn remote_scans_of_long_rows_fetch_the_next_window_with_this_one() {
        let seen = parents_while_scanning(&vec![(1, 0); 400], true);
        assert!(seen.iter().any(|&(_, _, held)| held > 0), "no interior page fetched ahead");
    }

    /// A window that its rows' overflow pages cut short ends with its first interior page, as for
    /// short rows: the next window asks for the pages fetched ahead again, which keeps them in the
    /// cache until the scan reaches them.
    #[cfg(remote)]
    #[test]
    fn remote_scans_of_long_rows_cut_short_go_on_one_interior_page_at_a_time() {
        let seen = parents_while_scanning(&vec![(2, 9); 400], true);
        // Up to the last windows, which hold the rest of the table.
        assert!(seen[..300].iter().all(|&(next, children, _)| children <= next), "{seen:?}");
    }

    /// Opens a synthetic 512-byte-page `FileDb` without decoding `sqlite_master` records, so tests
    /// can exercise `Cursor::next_leaf` on raw payloads directly.
    fn open_raw_without_schema(path: &std::path::Path) -> FileDb {
        let file = std::fs::File::open(path).unwrap();
        let len = file.metadata().unwrap().len();
        FileDb {
            file: Mutex::new(Pages::File(file)),
            page_size: 512,
            usable: 512,
            pages: len / 512,
            encoding: 1,
            schema: Vec::new(),
            lookup_path: Mutex::default(),
            reads: Mutex::default(),
            misses: Mutex::default(),
        }
    }

    #[test]
    fn file_db_caps_page_count_at_u32_max() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.gpkg");
        let mut bytes = crate::drivers::sqlite::fixtures::database(1);
        bytes[100] = 0x0d; // empty schema leaf on page 1
        std::fs::write(&path, bytes).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let db = FileDb::read(Pages::File(file), (u64::from(u32::MAX) + 100) * 512, None).unwrap();
        assert_eq!(db.pages, u64::from(u32::MAX));

        let file = std::fs::File::open(&path).unwrap();
        let db = FileDb::read(Pages::File(file), u64::MAX, None).unwrap();
        assert_eq!(db.pages, u64::from(u32::MAX));
    }
}
