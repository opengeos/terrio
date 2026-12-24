//! A read-only SQLite reader: rowid-table scans, bounded row visitors and index lookups
//! for GeoPackage features and tile pyramids.

use crate::{Error, Result};

/// A value in a row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    pub(crate) fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(v) => Some(*v),
            Value::Real(v) => Some(*v as i64),
            _ => None,
        }
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(v) => Some(*v as f64),
            Value::Real(v) => Some(*v),
            Value::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }
}

/// A table's rows, with its column names.
pub(crate) struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl Table {
    /// The index of a column (case-insensitive).
    pub(crate) fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.eq_ignore_ascii_case(name))
    }

    /// A value by row and column name.
    pub(crate) fn get<'a>(&self, row: &'a [Value], name: &str) -> Option<&'a Value> {
        row.get(self.column(name)?)
    }
}

/// A callback borrowing one encoded table record.
type TableRecordVisitor<'a> = dyn FnMut(usize, i64, &[u8]) -> Result<bool> + 'a;

/// A borrowed record whose attributes are decoded only after selection.
pub(crate) struct TableRow<'a> {
    db: &'a Db,
    payload: &'a [u8],
    rowid: i64,
    rowid_col: Option<usize>,
    columns: usize,
}

impl TableRow<'_> {
    /// Materialize all values and restore an INTEGER PRIMARY KEY alias.
    pub(crate) fn values(&self) -> Result<Vec<Value>> {
        let mut values = self.db.decode_record(self.payload)?;
        values.resize(self.columns.max(values.len()), Value::Null);
        if let Some(c) = self.rowid_col
            && values[c] == Value::Null
        {
            values[c] = Value::Int(self.rowid);
        }
        Ok(values)
    }

    /// Borrow one blob without decoding or allocating any other field, in any text encoding.
    pub(crate) fn blob(&self, column: usize) -> Result<Option<&[u8]>> {
        let (header, mut cursor) = varint(self.payload, 0).ok_or_else(|| bad("record header"))?;
        let header =
            usize::try_from(header).ok().filter(|&n| n >= cursor && n <= self.payload.len()).ok_or_else(|| bad("record header"))?;
        let mut offset = header;
        let mut index = 0;
        while cursor < header {
            let (kind, size) = varint(self.payload, cursor).filter(|&(_, n)| n <= header - cursor).ok_or_else(|| bad("record type"))?;
            let len =
                if kind >= 12 { usize::try_from((kind - 12) / 2).map_err(|_| bad("record value size"))? } else { Db::value_len(kind) };
            if index == column {
                if kind < 12 || kind % 2 != 0 {
                    return Ok(None);
                }
                let end = offset.checked_add(len).ok_or_else(|| bad("record value"))?;
                return self.payload.get(offset..end).map(Some).ok_or_else(|| bad("record value"));
            }
            offset = offset.checked_add(len).ok_or_else(|| bad("record value"))?;
            cursor += size;
            index += 1;
        }
        Ok(None)
    }
}

/// State of an ordered, early-stopping rowid-table traversal.
struct TableScan<'a> {
    skip: usize,
    remaining: Option<usize>,
    ordinal: usize,
    visited: PageSet,
    visit: &'a mut TableRecordVisitor<'a>,
}

/// A schema entry: `(type, name, table, root page, sql)`.
pub(crate) type SchemaEntry = (String, String, String, u32, String);

/// An SQLite database file in memory.
pub(crate) struct Db {
    data: Bytes,
    page_size: usize,
    usable: usize,
    #[cfg(test)]
    decoded_records: std::sync::atomic::AtomicUsize,
}

/// A database's bytes: in memory, or a file mapped into memory (native builds), which reads only
/// the pages used and keeps them out of the process's own memory.
enum Bytes {
    Owned(Vec<u8>),
    #[cfg(not(target_family = "wasm"))]
    Mapped(memmap2::Mmap),
}

impl std::ops::Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v,
            #[cfg(not(target_family = "wasm"))]
            Self::Mapped(m) => m,
        }
    }
}

pub(crate) fn bad(msg: &str) -> Error {
    Error::InvalidData(format!("SQLite: {msg}"))
}

/// The text encoding of a database header's encoding field, as SQLite reads it: its two low bits,
/// 0 meaning UTF-8. 1 for UTF-8, 2 and 3 for UTF-16LE and UTF-16BE.
pub(crate) fn text_encoding(field: u32) -> u32 {
    match field & 3 {
        0 => 1,
        encoding => encoding,
    }
}

/// Read the effective SQLite encoding once at the header boundary, including its UTF-8 default.
pub(crate) fn header_text_encoding(bytes: &[u8]) -> Result<u32> {
    let raw = bytes.get(56..60).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("truncated header encoding"))?;
    Ok(text_encoding(u32::from_be_bytes(raw)))
}

/// The records decoded in one parallel step. Each step wakes the pool's threads: with a few hundred
/// records a step, that takes longer than decoding them.
const RECORD_BATCH: usize = 65_536;

/// Decode bounded batches in input order, stopping before the next batch after an error.
/// The page scan has already collected raw records; this bounds speculative value decoding,
/// not the memory used by the whole-table API.
fn decode_table_records(rows: &[(i64, Vec<u8>)], decode: impl Fn(&[u8]) -> Result<Vec<Value>> + Sync) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut decoded = Vec::new();
    for batch in rows.chunks(RECORD_BATCH) {
        let values = crate::par::map_range(batch.len(), |i| decode(&batch[i].1).map(|v| (batch[i].0, v)));
        decoded.extend(values.into_iter().collect::<Result<Vec<_>>>()?);
    }
    Ok(decoded)
}

/// Reads a varint at `i`: `(value, length)`.
pub(crate) fn varint(b: &[u8], i: usize) -> Option<(i64, usize)> {
    let mut v: u64 = 0;
    for k in 0..9 {
        let byte = *b.get(i + k)?;
        if k == 8 {
            v = (v << 8) | byte as u64;
            return Some((v as i64, 9));
        }
        v = (v << 7) | (byte & 0x7f) as u64;
        if byte & 0x80 == 0 {
            return Some((v as i64, k + 1));
        }
    }
    None
}

/// Up to this many pages, [`PageSet`] uses a dense bitset (8 KiB); larger databases allocate
/// 64-page bitmap words on demand so huge sparse or remote files do not allocate up front.
const DENSE_PAGE_LIMIT: u64 = 65_536;

enum PageBits {
    Dense(Vec<u64>),
    Sparse(std::collections::HashMap<u32, u64>),
}

enum SharedPageBits {
    Dense(Vec<std::sync::atomic::AtomicU64>),
    Sparse(std::sync::Mutex<std::collections::HashMap<u32, u64>>),
}

/// The pages of a database a b-tree walk has reached: a dense bitset for small databases and
/// demand-allocated 64-page bitmap words for larger ones, so a page reached twice (a cycle, or
/// interior pages sharing children) is found without up-front allocation proportional to file size.
pub(crate) struct PageSet {
    bits: PageBits,
    pages: u64,
}

/// A [`PageSet`] that parallel leaf decoders share: dense sets use lock-free atomic `fetch_or`,
/// while large sparse sets synchronize on-demand word allocation.
pub(crate) struct SharedPageSet {
    bits: SharedPageBits,
    pages: u64,
}

impl SharedPageSet {
    /// Adds page `n` (1-based). An error when it was there already, or is not a page of the file.
    pub(crate) fn insert(&self, n: u32) -> Result<()> {
        if n == 0 || u64::from(n) > self.pages {
            return Err(bad("page out of range"));
        }
        let i = n - 1;
        let word_idx = i / 64;
        let bit = 1u64 << (i % 64);
        match &self.bits {
            SharedPageBits::Dense(bits) => {
                let word = bits.get(word_idx as usize).ok_or_else(|| bad("page out of range"))?;
                if word.fetch_or(bit, std::sync::atomic::Ordering::Relaxed) & bit != 0 {
                    return Err(bad("overflow page reached twice"));
                }
            }
            SharedPageBits::Sparse(words) => {
                let mut words = words.lock().map_err(|_| bad("page set lock"))?;
                let word = words.entry(word_idx).or_insert(0);
                if *word & bit != 0 {
                    return Err(bad("overflow page reached twice"));
                }
                *word |= bit;
            }
        }
        Ok(())
    }
}

impl PageSet {
    /// The set as one that parallel decoders can add to.
    pub(crate) fn into_shared(self) -> SharedPageSet {
        let bits = match self.bits {
            PageBits::Dense(bits) => SharedPageBits::Dense(bits.into_iter().map(std::sync::atomic::AtomicU64::new).collect()),
            PageBits::Sparse(words) => SharedPageBits::Sparse(std::sync::Mutex::new(words)),
        };
        SharedPageSet { bits, pages: self.pages }
    }

    /// An empty set for a file of `pages` pages (capped at SQLite's 32-bit page number limit).
    pub(crate) fn new(pages: u64) -> Self {
        let pages = pages.min(u64::from(u32::MAX));
        let bits = if pages <= DENSE_PAGE_LIMIT {
            PageBits::Dense(vec![0; (pages as usize).div_ceil(64)])
        } else {
            PageBits::Sparse(std::collections::HashMap::new())
        };
        PageSet { bits, pages }
    }

    /// Adds page `n` (1-based). An error when it was there already, or is not a page of the file.
    pub(crate) fn insert(&mut self, n: u32) -> Result<()> {
        if n == 0 || u64::from(n) > self.pages {
            return Err(bad("page out of range"));
        }
        let i = n - 1;
        let word_idx = i / 64;
        let bit = 1u64 << (i % 64);
        match &mut self.bits {
            PageBits::Dense(bits) => {
                let word = bits.get_mut(word_idx as usize).ok_or_else(|| bad("page out of range"))?;
                if *word & bit != 0 {
                    return Err(bad("b-tree page reached twice"));
                }
                *word |= bit;
            }
            PageBits::Sparse(words) => {
                let word = words.entry(word_idx).or_insert(0);
                if *word & bit != 0 {
                    return Err(bad("b-tree page reached twice"));
                }
                *word |= bit;
            }
        }
        Ok(())
    }
}

/// Orders two values as SQLite's BINARY collation does in a database whose text is in
/// `encoding` (1 for UTF-8, 2 and 3 for UTF-16LE and UTF-16BE): NULL, then numbers (an integer
/// and a real compared exactly), text (by its encoded bytes) and blobs.
pub(crate) fn compare_values(a: &Value, b: &Value, encoding: u32) -> std::cmp::Ordering {
    let rank = |v: &Value| match v {
        Value::Null => 0,
        Value::Int(_) | Value::Real(_) => 1,
        Value::Text(_) => 2,
        Value::Blob(_) => 3,
    };
    match (a, b) {
        (Value::Int(p), Value::Int(q)) => p.cmp(q),
        // -0.0 and 0.0 are equal, as in SQLite and in `compare_int_real`; NaN is stored as NULL.
        (Value::Real(p), Value::Real(q)) => p.partial_cmp(q).unwrap_or(std::cmp::Ordering::Equal),
        (Value::Int(p), Value::Real(q)) => compare_int_real(*p, *q),
        (Value::Real(p), Value::Int(q)) => compare_int_real(*q, *p).reverse(),
        (Value::Text(p), Value::Text(q)) => match encoding {
            2 => p.encode_utf16().flat_map(u16::to_le_bytes).cmp(q.encode_utf16().flat_map(u16::to_le_bytes)),
            3 => p.encode_utf16().flat_map(u16::to_be_bytes).cmp(q.encode_utf16().flat_map(u16::to_be_bytes)),
            _ => p.as_bytes().cmp(q.as_bytes()),
        },
        (Value::Blob(p), Value::Blob(q)) => p.cmp(q),
        _ => rank(a).cmp(&rank(b)),
    }
}

/// Orders an integer against a real without rounding the integer, as SQLite does: integers past
/// 2^53 are not made equal to a nearby real.
fn compare_int_real(i: i64, r: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    // 2^63: every i64 is below it, and at least -2^63.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if r.is_nan() {
        return Ordering::Greater;
    }
    if r >= LIMIT {
        return Ordering::Less;
    }
    if r < -LIMIT {
        return Ordering::Greater;
    }
    let floor = r.floor();
    match i.cmp(&(floor as i64)) {
        Ordering::Equal if floor < r => Ordering::Less,
        o => o,
    }
}

/// Orders an index record's leading values against `prefix`.
pub(crate) fn compare_prefix(record: &[Value], prefix: &[Value], encoding: u32) -> std::cmp::Ordering {
    prefix
        .iter()
        .enumerate()
        .map(|(i, p)| compare_values(record.get(i).unwrap_or(&Value::Null), p, encoding))
        .find(|o| o.is_ne())
        .unwrap_or(std::cmp::Ordering::Equal)
}

/// The values of `columns` decoded from the part of a record kept on its page, `None` when the
/// header or one of them lies past it (or is text, when the database's text is not UTF-8).
fn local_columns(local: &[u8], columns: &[usize], utf8: bool) -> Option<Vec<Value>> {
    let (header_len, n) = varint(local, 0)?;
    let header_len = usize::try_from(header_len).ok().filter(|&len| len >= n && len <= local.len())?;
    let (mut types, mut i) = (Vec::new(), n);
    while i < header_len {
        let (t, k) = varint(local, i).filter(|&(_, k)| i + k <= header_len)?;
        types.push(t);
        i += k;
    }
    columns
        .iter()
        .map(|&c| {
            let Some(&t) = types.get(c) else { return Some(Value::Null) };
            if !utf8 && t >= 13 && t % 2 == 1 {
                return None;
            }
            let pos = types[..c].iter().try_fold(header_len, |pos, &t| pos.checked_add(Db::value_len(t)))?;
            Db::value(local, t, pos).ok().map(|(v, _)| v)
        })
        .collect()
}

/// The cell offset stored at `p` in a page's cell pointer array.
pub(crate) fn cell_pointer(page: &[u8], p: usize) -> Result<usize> {
    let b = page.get(p..p + 2).ok_or_else(|| bad("cell pointer"))?;
    Ok(u16::from_be_bytes([b[0], b[1]]) as usize)
}

/// A validated cell on a table b-tree leaf page (`0x0d`).
pub(crate) struct TableLeafCell {
    pub(crate) rowid: i64,
    pub(crate) payload_start: usize,
    pub(crate) payload_size: usize,
}

/// How many bytes of a payload of `size` bytes a cell keeps on its page, when the usable page
/// size is `usable` and the most a cell keeps is `x` (`usable - 35` in table leaves, less in
/// indexes).
pub(crate) fn local_payload_size(usable: usize, size: usize, x: usize) -> usize {
    if size <= x {
        return size;
    }
    let m = ((usable - 12) * 32 / 255) - 23;
    let k = m + (size - m) % (usable - 4);
    if k <= x { k } else { m }
}

/// The header offset and the end of the cell pointer array of table b-tree leaf page
/// `page_num` (`0x0d`), checked against the usable page size.
fn table_leaf_header(page: &[u8], page_num: u32, usable: usize) -> Result<(usize, usize, usize)> {
    let h = if page_num == 1 { 100 } else { 0 };
    if usable < 480 || usable > page.len() {
        return Err(bad("page"));
    }
    if page[h] != 0x0d {
        return Err(bad("unsupported page type"));
    }
    let cells = u16::from_be_bytes([page[h + 3], page[h + 4]]) as usize;
    let header_end = h + 8 + 2 * cells;
    if header_end > usable {
        return Err(bad("cell pointer"));
    }
    Ok((h, cells, header_end))
}

/// Parses the `c`-th cell of a table leaf page, rejecting a cell that starts inside the page
/// header or cell pointer array or runs past `usable`. Returns the cell, its offset and the end
/// of its on-page bytes.
fn table_leaf_cell(page: &[u8], h: usize, header_end: usize, usable: usize, c: usize) -> Result<(TableLeafCell, usize, usize)> {
    let off = cell_pointer(page, h + 8 + 2 * c)?;
    if off < header_end {
        return Err(bad("cell overlaps page header"));
    }
    let (size, n1) = varint(page, off).ok_or_else(|| bad("cell"))?;
    let (rowid, n2) = varint(page, off + n1).ok_or_else(|| bad("cell"))?;
    let size = usize::try_from(size).map_err(|_| bad("cell"))?;
    let payload_start = off + n1 + n2;
    let x = usable - 35;
    let local = local_payload_size(usable, size, x);
    let overflow_ptr = if size > x { 4 } else { 0 };
    let cell_end = payload_start.checked_add(local).and_then(|end| end.checked_add(overflow_ptr)).ok_or_else(|| bad("cell"))?;
    if cell_end > usable {
        return Err(bad("cell runs past page"));
    }
    Ok((TableLeafCell { rowid, payload_start, payload_size: size }, off, cell_end))
}

/// Parses and validates all cells on a table b-tree leaf page (`0x0d`), returning them in cell
/// pointer order. Rejects cell pointers that fall inside the page header or cell pointer array,
/// run past `usable`, or alias/overlap another cell on the page.
pub(crate) fn table_leaf_cells(page: &[u8], page_num: u32, usable: usize) -> Result<Vec<TableLeafCell>> {
    let (h, cells, header_end) = table_leaf_header(page, page_num, usable)?;
    let mut out = Vec::with_capacity(cells);
    let mut spans = Vec::with_capacity(cells);
    for c in 0..cells {
        let (cell, off, cell_end) = table_leaf_cell(page, h, header_end, usable, c)?;
        spans.push((off, cell_end));
        out.push(cell);
    }
    // SQLite fills a page from its end, so cell pointers usually run in decreasing offset order.
    if spans.windows(2).all(|w| w[0].0 > w[1].0) {
        spans.reverse();
    } else {
        spans.sort_unstable_by_key(|&(start, _)| start);
    }
    for pair in spans.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(bad("overlapping leaf cells"));
        }
    }
    Ok(out)
}

/// The cell with `rowid` on a table b-tree leaf page, found by binary search over the cell
/// pointers. Only the cells the search reads are parsed, each checked as in
/// [`table_leaf_cells`], so a lookup stays O(log cells) on the per-feature R-tree query path.
/// Aliased cells cannot amplify work here: one lookup returns at most one payload.
pub(crate) fn table_leaf_find(page: &[u8], page_num: u32, usable: usize, rowid: i64) -> Result<Option<TableLeafCell>> {
    let (h, cells, header_end) = table_leaf_header(page, page_num, usable)?;
    let (mut lo, mut hi) = (0, cells);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let (cell, _, _) = table_leaf_cell(page, h, header_end, usable, mid)?;
        match cell.rowid.cmp(&rowid) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(Some(cell)),
        }
    }
    Ok(None)
}

impl Db {
    /// Opens a database from its bytes.
    pub(crate) fn new(data: Vec<u8>) -> Result<Self> {
        Self::from_bytes(Bytes::Owned(data))
    }

    /// Opens a database file. Native builds map it into memory rather than reading it: a
    /// GeoPackage's pages are then read as they are used, and a summary of a multi-gigabyte file
    /// reads only its metadata. The file must not be changed while it is open, as with any
    /// SQLite reader that does not lock it. A file with a pending write-ahead log is refused.
    pub(crate) fn open(path: &std::path::Path) -> Result<Self> {
        super::sqlite_edit::ensure_no_wal(path)?;
        #[cfg(not(target_family = "wasm"))]
        {
            let file = std::fs::File::open(path)?;
            // SAFETY: the map is read-only, and lives as long as `Db`; a file changed or
            // truncated by another process while it is open is outside what terrio supports.
            if let Ok(map) = unsafe { memmap2::Mmap::map(&file) } {
                return Self::from_bytes(Bytes::Mapped(map));
            }
        }
        Self::new(std::fs::read(path)?)
    }

    fn from_bytes(data: Bytes) -> Result<Self> {
        if data.len() < 100 || !data.starts_with(b"SQLite format 3\0") {
            return Err(bad("not an SQLite database"));
        }
        let page_size = match u16::from_be_bytes([data[16], data[17]]) {
            1 => 65536,
            p if p >= 512 && p.is_power_of_two() => p as usize,
            _ => return Err(bad("invalid page size")),
        };
        // SQLite requires at least 480 usable bytes a page.
        let usable = page_size.checked_sub(data[20] as usize).filter(|&u| u >= 480).ok_or_else(|| bad("invalid reserved space"))?;
        Ok(Self {
            data,
            page_size,
            usable,
            #[cfg(test)]
            decoded_records: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Whether the database is a file mapped into memory, not bytes read.
    #[cfg(test)]
    pub(crate) fn is_mapped(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            matches!(self.data, Bytes::Mapped(_))
        }
        #[cfg(target_family = "wasm")]
        false
    }

    /// The number of whole pages in the file.
    fn pages(&self) -> usize {
        self.data.len() / self.page_size
    }

    fn page(&self, n: u32) -> Result<&[u8]> {
        let start = (n as usize).checked_sub(1).ok_or_else(|| bad("page 0"))?.checked_mul(self.page_size);
        start.and_then(|start| self.data.get(start..start.checked_add(self.page_size)?)).ok_or_else(|| bad("page out of range"))
    }

    /// Every row of the b-tree rooted at `root`, as `(rowid, payload)`. The interior pages are
    /// walked first, then the leaf pages are decoded in parallel.
    fn scan(&self, root: u32, out: &mut Vec<(i64, Vec<u8>)>, depth: usize) -> Result<()> {
        let mut leaves = Vec::new();
        let mut visited = PageSet::new(self.pages() as u64);
        let failure = self.leaves(root, &mut leaves, &mut visited, depth).err();
        // Overflow pages are claimed in the walk's set, so a chain shared between leaves (or with
        // a b-tree page) is an error, without a lock between the parallel decoders.
        let visited = visited.into_shared();
        let rows = crate::par::map_range(leaves.len(), |i| self.leaf_rows_with(leaves[i], |p| visited.insert(p)));
        // The first error in page order, as a sequential scan would meet it.
        for r in rows {
            out.extend(r?);
        }
        failure.map_or(Ok(()), Err)
    }

    /// The pages holding rows of the b-tree rooted at `root`, in order, until an error.
    /// `visited` holds the pages already walked: a b-tree reaches each page once, so a page
    /// reached twice is corrupt (a cycle, or interior pages sharing children, which would
    /// otherwise visit exponentially many leaves).
    fn leaves(&self, root: u32, out: &mut Vec<u32>, visited: &mut PageSet, depth: usize) -> Result<()> {
        if depth > 64 {
            return Err(bad("b-tree too deep"));
        }
        visited.insert(root)?;
        let page = self.page(root)?;
        let h = if root == 1 { 100 } else { 0 };
        if page[h] != 0x05 {
            // A leaf, or a page of another type that decoding it reports.
            out.push(root);
            return Ok(());
        }
        let cells = u16::from_be_bytes([page[h + 3], page[h + 4]]) as usize;
        for c in 0..cells {
            let off = cell_pointer(page, h + 12 + 2 * c)?;
            let child = u32::from_be_bytes(page.get(off..off + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("cell"))?);
            self.leaves(child, out, visited, depth + 1)?;
        }
        let right = u32::from_be_bytes(page[h + 8..h + 12].try_into().map_err(|_| bad("page"))?);
        self.leaves(right, out, visited, depth + 1)
    }

    /// Walk only as far as the requested rows. Skipped leaf cells do not read their payloads
    /// or overflow chains, and reaching a limit does not visit subsequent tree branches.
    fn walk_table(&self, root: u32, scan: &mut TableScan<'_>, depth: usize) -> Result<bool> {
        if depth > 64 {
            return Err(bad("b-tree too deep"));
        }
        scan.visited.insert(root)?;
        let page = self.page(root)?;
        let h = if root == 1 { 100 } else { 0 };
        let cells = u16::from_be_bytes([page[h + 3], page[h + 4]]) as usize;
        match page[h] {
            0x05 => {
                for c in 0..cells {
                    let off = cell_pointer(page, h + 12 + 2 * c)?;
                    let child = u32::from_be_bytes(page.get(off..off + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("cell"))?);
                    if !self.walk_table(child, scan, depth + 1)? {
                        return Ok(false);
                    }
                }
                let right = u32::from_be_bytes(page[h + 8..h + 12].try_into().map_err(|_| bad("page"))?);
                self.walk_table(right, scan, depth + 1)
            }
            0x0d => {
                let cells = table_leaf_cells(page, root, self.usable)?;
                let skipped = scan.skip.min(cells.len());
                scan.skip -= skipped;
                scan.ordinal += skipped;
                let x = self.usable - 35;
                for cell in &cells[skipped..] {
                    let payload =
                        self.payload_within_checked(page, cell.payload_start, cell.payload_size, x, |p| scan.visited.insert(p))?;
                    let ordinal = scan.ordinal;
                    scan.ordinal += 1;
                    if let Some(left) = &mut scan.remaining {
                        *left -= 1;
                    }
                    if !(scan.visit)(ordinal, cell.rowid, &payload)? || scan.remaining == Some(0) {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Err(bad("unsupported page type")),
        }
    }

    /// The first stored row of a table, descending only its leftmost b-tree branch.
    pub(crate) fn first_row(&self, mut n: u32) -> Result<Option<(i64, Vec<Value>)>> {
        for _ in 0..64 {
            let page = self.page(n)?;
            let h = if n == 1 { 100 } else { 0 };
            match page.get(h).copied() {
                Some(0x0d) => {
                    return self.leaf_rows(n)?.into_iter().next().map(|(id, payload)| Ok((id, self.decode_record(&payload)?))).transpose();
                }
                Some(0x05) => {
                    let count = u16::from_be_bytes(page.get(h + 3..h + 5).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("page"))?);
                    let offset = if count == 0 {
                        h + 8
                    } else {
                        u16::from_be_bytes(page.get(h + 12..h + 14).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("page"))?) as usize
                    };
                    n = u32::from_be_bytes(page.get(offset..offset + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("page"))?);
                }
                _ => return Err(bad("unsupported page type")),
            }
        }
        Err(bad("b-tree is too deep"))
    }

    /// The rows of a leaf page, as `(rowid, payload)`.
    fn leaf_rows(&self, n: u32) -> Result<Vec<(i64, Vec<u8>)>> {
        let mut seen_overflow = std::collections::HashSet::new();
        self.leaf_rows_with(n, |p| {
            if p == n || !seen_overflow.insert(p) {
                return Err(bad("overflow page reached twice"));
            }
            Ok(())
        })
    }

    /// The rows of leaf page `n`, checking each visited overflow page with `visit_overflow`.
    fn leaf_rows_with(&self, n: u32, mut visit_overflow: impl FnMut(u32) -> Result<()>) -> Result<Vec<(i64, Vec<u8>)>> {
        let page = self.page(n)?;
        let cells = table_leaf_cells(page, n, self.usable)?;
        let mut out = Vec::with_capacity(cells.len());
        let x = self.usable - 35;
        for cell in cells {
            let payload = self.payload_within_checked(page, cell.payload_start, cell.payload_size, x, &mut visit_overflow)?;
            out.push((cell.rowid, payload));
        }
        Ok(out)
    }

    /// A table cell's payload, following overflow pages.
    fn payload(&self, page_num: u32, page: &[u8], start: usize, size: usize) -> Result<Vec<u8>> {
        self.payload_within(page_num, page, start, size, self.usable - 35)
    }

    /// How many bytes of a payload of `size` bytes a cell keeps on its page, when the most a cell
    /// keeps is `x` (`usable - 35` in table leaves, less in indexes).
    fn local_size(&self, size: usize, x: usize) -> usize {
        local_payload_size(self.usable, size, x)
    }

    /// A cell's payload, following overflow pages, when the most a cell keeps on its page is `x`.
    fn payload_within(&self, page_num: u32, page: &[u8], start: usize, size: usize, x: usize) -> Result<Vec<u8>> {
        let mut seen = std::collections::HashSet::new();
        self.payload_within_checked(page, start, size, x, |p| {
            if p == page_num || !seen.insert(p) {
                return Err(bad("overflow page reached twice"));
            }
            Ok(())
        })
    }

    /// A cell's payload, following overflow pages and notifying `visit_overflow` for each overflow
    /// page before reading it so cycles and shared overflow pages are rejected.
    fn payload_within_checked(
        &self,
        page: &[u8],
        start: usize,
        size: usize,
        x: usize,
        mut visit_overflow: impl FnMut(u32) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let u = self.usable;
        if size <= x {
            return start.checked_add(size).and_then(|end| page.get(start..end)).map(<[u8]>::to_vec).ok_or_else(|| bad("payload"));
        }
        // Each overflow page holds `u - 4` bytes; a chain longer than the file is corrupt, and
        // its declared size must not size the allocation.
        if size / (u - 4) > self.pages() {
            return Err(bad("payload"));
        }
        let local = self.local_size(size, x);
        let mut out = page.get(start..start + local).ok_or_else(|| bad("payload"))?.to_vec();
        let mut next =
            u32::from_be_bytes(page.get(start + local..start + local + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("overflow"))?);
        while out.len() < size && next != 0 {
            visit_overflow(next)?;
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

    /// Decodes a record (a row's payload). A record whose values run past its end is an error.
    pub(crate) fn record_values(payload: &[u8]) -> Result<Vec<Value>> {
        let (types, mut pos) = Self::record_types(payload)?;
        let mut out = Vec::with_capacity(types.len());
        for t in types {
            let (value, len) = Self::value(payload, t, pos)?;
            pos += len;
            out.push(value);
        }
        Ok(out)
    }

    /// Checks a record's layout, as decoding it would, without decoding its values.
    pub(crate) fn check_record(payload: &[u8]) -> Result<()> {
        Self::record_types(payload).map(drop)
    }

    /// The serial types of a record's columns, and where its values start. An error when the
    /// header is incomplete or runs past the record, or the values it declares do.
    fn record_types(payload: &[u8]) -> Result<(Vec<i64>, usize)> {
        if payload.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (header_len, n) = varint(payload, 0).ok_or_else(|| bad("record header"))?;
        let header_len =
            usize::try_from(header_len).ok().filter(|&len| len >= n && len <= payload.len()).ok_or_else(|| bad("record header"))?;
        let mut types = Vec::new();
        let (mut i, mut end) = (n, header_len);
        while i < header_len {
            let (t, k) = varint(payload, i).filter(|&(_, k)| i + k <= header_len).ok_or_else(|| bad("record header"))?;
            end = end.checked_add(Self::value_len(t)).filter(|&end| end <= payload.len()).ok_or_else(|| bad("truncated record"))?;
            types.push(t);
            i += k;
        }
        Ok((types, header_len))
    }

    /// Decodes a value of serial type `t` at `pos`: the value and its length. A value that runs
    /// past the record is an error.
    fn value(payload: &[u8], t: i64, pos: usize) -> Result<(Value, usize)> {
        let len = Self::value_len(t);
        let b = pos.checked_add(len).and_then(|end| payload.get(pos..end)).ok_or_else(|| bad("truncated record"))?;
        let int = || -> i64 {
            let mut v: i64 = if b.first().is_some_and(|x| x & 0x80 != 0) { -1 } else { 0 };
            for x in b {
                v = (v << 8) | *x as i64;
            }
            v
        };
        let value = match t {
            0 => Value::Null,
            1..=6 => Value::Int(int()),
            7 => Value::Real(f64::from_bits(int() as u64)),
            8 => Value::Int(0),
            9 => Value::Int(1),
            t if t >= 12 && t % 2 == 0 => Value::Blob(b.to_vec()),
            t if t >= 13 => Value::Text(String::from_utf8_lossy(b).into_owned()),
            _ => Value::Null,
        };
        Ok((value, len))
    }

    /// The length of a value of serial type `t`.
    fn value_len(t: i64) -> usize {
        match t {
            1..=4 => t as usize,
            5 => 6,
            6 | 7 => 8,
            // A length no address space holds saturates, and fails the bounds check.
            t if t >= 12 => usize::try_from((t - 12) / 2).unwrap_or(usize::MAX),
            _ => 0,
        }
    }

    /// Decodes one column of a record, as [`Db::table`] reads it (`Null` past the record's last
    /// column; the rowid alias column is not filled in). A record whose header is incomplete, or
    /// any of whose values runs past its end, is an error, whichever column is asked for.
    pub(crate) fn record_column(payload: &[u8], column: usize) -> Result<Value> {
        let (types, mut pos) = Self::record_types(payload)?;
        let Some(&t) = types.get(column) else { return Ok(Value::Null) };
        // `record_types` has checked that every value lies within the record.
        for &t in &types[..column] {
            pos += Self::value_len(t);
        }
        Ok(Self::value(payload, t, pos)?.0)
    }

    /// The schema: `(type, name, table, root page, sql)` of every table, index, view and trigger.
    pub(crate) fn schema(&self) -> Result<Vec<SchemaEntry>> {
        let mut master = Vec::new();
        self.scan(1, &mut master, 0)?;
        master
            .into_iter()
            .map(|(_, payload)| {
                let r = self.decode_record(&payload)?;
                let text = |i: usize| r.get(i).and_then(Value::as_str).unwrap_or_default().to_string();
                Ok((text(0), text(1), text(2), r.get(3).and_then(Value::as_i64).unwrap_or(0) as u32, text(4)))
            })
            .collect()
    }

    /// The `CREATE TABLE` statement of a table.
    pub(crate) fn table_sql(&self, name: &str) -> Option<String> {
        self.schema().ok()?.into_iter().find(|(t, n, ..)| t == "table" && n.eq_ignore_ascii_case(name)).map(|r| r.4)
    }

    /// The payload of the row `rowid` of the table b-tree rooted at `root`, found by descending
    /// the b-tree (binary searches of its interior pages), or `None` when there is no such row.
    pub(crate) fn lookup(&self, root: u32, rowid: i64) -> Result<Option<Vec<u8>>> {
        let mut n = root;
        for _ in 0..64 {
            let page = self.page(n)?;
            let h = if n == 1 { 100 } else { 0 };
            match page[h] {
                // Interior: (left child, key) cells by increasing key; a child holds the rowids up to
                // its key, the right-most pointer the larger ones.
                0x05 => {
                    let cells = u16::from_be_bytes([page[h + 3], page[h + 4]]) as usize;
                    let cell = |c: usize| cell_pointer(page, h + 12 + 2 * c);
                    let (mut lo, mut hi) = (0, cells);
                    while lo < hi {
                        let mid = (lo + hi) / 2;
                        let off = cell(mid)?;
                        let (key, _) = varint(page, off + 4).ok_or_else(|| bad("cell"))?;
                        if key < rowid { lo = mid + 1 } else { hi = mid }
                    }
                    n = if lo < cells {
                        let off = cell(lo)?;
                        u32::from_be_bytes(page.get(off..off + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("cell"))?)
                    } else {
                        u32::from_be_bytes(page[h + 8..h + 12].try_into().map_err(|_| bad("page"))?)
                    };
                }
                0x0d => {
                    return match table_leaf_find(page, n, self.usable, rowid)? {
                        Some(cell) => self.payload(n, page, cell.payload_start, cell.payload_size).map(Some),
                        None => Ok(None),
                    };
                }
                _ => return Err(bad("unsupported page type")),
            }
        }
        Err(bad("b-tree too deep"))
    }

    /// The root page and `CREATE TABLE` statement of a rowid table.
    pub(crate) fn table_root(&self, name: &str) -> Result<(u32, String)> {
        for (kind, table, _, root, sql) in self.schema()? {
            if kind != "table" || !table.eq_ignore_ascii_case(name) {
                continue;
            }
            if root == 0 {
                return Err(bad(&format!("'{name}' is a virtual table")));
            }
            if sql.to_ascii_uppercase().split_whitespace().collect::<Vec<_>>().join(" ").contains("WITHOUT ROWID") {
                return Err(bad(&format!("'{name}' is a WITHOUT ROWID table, which is not supported")));
            }
            return Ok((root, sql));
        }
        Err(bad(&format!("no table '{name}'")))
    }

    /// Visits in order the records of the index b-tree rooted at `root` whose leading values equal
    /// `prefix` (a record holds the indexed columns, then the rowid), until `visit` returns
    /// `false`. Only the branches that can hold such records are read: finding one row of a large
    /// table reads a page per level of its index.
    pub(crate) fn index_prefix(&self, root: u32, prefix: &[Value], visit: &mut dyn FnMut(Vec<Value>) -> bool) -> Result<()> {
        self.index_walk(root, prefix, visit, &mut std::collections::HashSet::new(), 0).map(drop)
    }

    /// The decoded record of the index cell at `off`.
    fn index_cell(&self, page_num: u32, page: &[u8], off: usize, interior: bool) -> Result<Vec<Value>> {
        let start = if interior { off + 4 } else { off };
        let (size, n) = varint(page, start).ok_or_else(|| bad("cell"))?;
        let size = usize::try_from(size).map_err(|_| bad("cell"))?;
        let x = (self.usable - 12) * 64 / 255 - 23;
        self.decode_record(&self.payload_within(page_num, page, start + n, size, x)?)
    }

    /// [`Db::index_prefix`] from page `n`: `false` once the walk is over (past the prefix, or
    /// stopped by `visit`). `visited` holds the pages already read: a page reached twice is corrupt.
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
        let encoding = self.text_encoding();
        let page = self.page(n)?;
        let h = if n == 1 { 100 } else { 0 };
        let interior = match page[h] {
            0x02 => true,
            0x0a => false,
            _ => return Err(bad("unsupported page type")),
        };
        let cells = u16::from_be_bytes([page[h + 3], page[h + 4]]) as usize;
        let header = if interior { 12 } else { 8 };
        let offset = |c: usize| cell_pointer(page, h + header + 2 * c);
        // The first cell not ordered before the prefix: the children left of it hold smaller keys.
        let (mut lo, mut hi) = (0, cells);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if compare_prefix(&self.index_cell(n, page, offset(mid)?, interior)?, prefix, encoding) == Ordering::Less {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        for c in lo..cells {
            let off = offset(c)?;
            if interior {
                let child = u32::from_be_bytes(page.get(off..off + 4).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("cell"))?);
                if !self.index_walk(child, prefix, visit, visited, depth + 1)? {
                    return Ok(false);
                }
            }
            let record = self.index_cell(n, page, off, interior)?;
            if compare_prefix(&record, prefix, encoding) != Ordering::Equal || !visit(record) {
                return Ok(false);
            }
        }
        if interior {
            let right = u32::from_be_bytes(page[h + 8..h + 12].try_into().map_err(|_| bad("page"))?);
            return self.index_walk(right, prefix, visit, visited, depth + 1);
        }
        Ok(true)
    }

    /// Calls `f` with the rowid and the values of `columns` of each row of the table b-tree rooted
    /// at `root`, in rowid order. A row's overflow pages are read only when the columns do not all
    /// lie in the part of the row kept on its leaf page, so the leading key columns of a table of
    /// large blobs are read without the blobs.
    pub(crate) fn scan_columns(&self, root: u32, columns: &[usize], f: &mut dyn FnMut(i64, Vec<Value>)) -> Result<()> {
        let mut leaves = Vec::new();
        let mut visited = PageSet::new(self.pages() as u64);
        self.leaves(root, &mut leaves, &mut visited, 0)?;
        let utf8 = self.text_encoding() == 1;
        let x = self.usable - 35;
        for n in leaves {
            let page = self.page(n)?;
            let cells = table_leaf_cells(page, n, self.usable)?;
            for cell in cells {
                let start = cell.payload_start;
                let local = start.checked_add(self.local_size(cell.payload_size, x)).and_then(|end| page.get(start..end));
                let values = match local.and_then(|l| local_columns(l, columns, utf8)) {
                    Some(values) => values,
                    None => {
                        let payload = self.payload_within_checked(page, start, cell.payload_size, x, |p| visited.insert(p))?;
                        let all = self.decode_record(&payload)?;
                        columns.iter().map(|&c| all.get(c).cloned().unwrap_or(Value::Null)).collect()
                    }
                };
                f(cell.rowid, values);
            }
        }
        Ok(())
    }

    /// The rows of a table with the given rowids (in that order; missing rowids are skipped),
    /// read by b-tree lookups rather than a scan.
    pub(crate) fn table_rows(&self, name: &str, rowids: &[i64]) -> Result<Table> {
        let (root, sql) = self.table_root(name)?;
        let columns = columns(&sql);
        let rowid_col = integer_primary_key(&sql, &columns);
        let mut rows = Vec::with_capacity(rowids.len());
        for &rowid in rowids {
            let Some(payload) = self.lookup(root, rowid)? else { continue };
            let mut v = self.decode_record(&payload)?;
            v.resize(columns.len().max(v.len()), Value::Null);
            if let Some(c) = rowid_col
                && v[c] == Value::Null
            {
                v[c] = Value::Int(rowid);
            }
            rows.push(v);
        }
        Ok(Table { columns, rows })
    }

    /// Visit borrowed rows in table order, skipping payloads outside the range. Optional
    /// rowids restrict the traversal to those lookups (in the supplied order). The callback
    /// receives the ordinal including skipped rows (within the supplied sequence for rowid
    /// lookups), and can stop before reading another record.
    pub(crate) fn visit_table_rows(
        &self,
        name: &str,
        rowids: Option<&[i64]>,
        skip: usize,
        maximum: Option<usize>,
        visit: &mut dyn FnMut(usize, TableRow<'_>) -> Result<bool>,
    ) -> Result<()> {
        let (root, sql) = self.table_root(name)?;
        let columns = columns(&sql);
        let rowid_col = integer_primary_key(&sql, &columns);
        if maximum == Some(0) {
            return Ok(());
        }
        let mut decode =
            |ordinal, rowid, payload: &[u8]| visit(ordinal, TableRow { db: self, payload, rowid, rowid_col, columns: columns.len() });
        if let Some(ids) = rowids {
            let mut ordinal = 0;
            let mut kept = 0;
            for &rowid in ids {
                let Some(payload) = self.lookup(root, rowid)? else { continue };
                let current = ordinal;
                ordinal += 1;
                if current < skip {
                    continue;
                }
                kept += 1;
                if !decode(current, rowid, &payload)? || maximum.is_some_and(|m| kept == m) {
                    break;
                }
            }
        } else {
            let mut scan =
                TableScan { skip, remaining: maximum, ordinal: 0, visited: PageSet::new(self.pages() as u64), visit: &mut decode };
            self.walk_table(root, &mut scan, 0)?;
        }
        Ok(())
    }

    /// The raw rows of a table: `(rowid, values)` with a rowid alias column left NULL, as
    /// stored. For rewriting a database: invalid text is an error, not rewritten as U+FFFD.
    pub(crate) fn stored_rows(&self, root: u32) -> Result<Vec<(i64, Vec<Value>)>> {
        let mut rows = Vec::new();
        self.scan(root, &mut rows, 0)?;
        rows.into_iter().map(|(rowid, payload)| Ok((rowid, super::sqlite_repack::decode_record(&payload, self.text_encoding())?))).collect()
    }

    /// The rows of the table b-tree rooted at `root`, as [`Db::stored_rows`] gives them but
    /// decoded for reading, as [`Db::decode_record`] does.
    pub(crate) fn rows(&self, root: u32) -> Result<Vec<(i64, Vec<Value>)>> {
        let mut rows = Vec::new();
        self.scan(root, &mut rows, 0)?;
        rows.into_iter().map(|(rowid, payload)| Ok((rowid, self.decode_record(&payload)?))).collect()
    }

    /// Decodes a record for reading, its text in the database's encoding. Invalid text becomes
    /// U+FFFD, preserving the display reader's replacement policy; a malformed record is an error.
    pub(crate) fn decode_record(&self, payload: &[u8]) -> Result<Vec<Value>> {
        #[cfg(test)]
        self.decoded_records.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        super::sqlite_repack::decode_record_lossy(payload, self.text_encoding())
    }

    /// Actual decoder calls on this database, including calls from worker threads.
    #[cfg(test)]
    pub(crate) fn decoded_record_count(&self) -> usize {
        self.decoded_records.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The text encoding of the database: 1 for UTF-8, 2 and 3 for UTF-16.
    pub(crate) fn text_encoding(&self) -> u32 {
        text_encoding(u32::from_be_bytes([self.data[56], self.data[57], self.data[58], self.data[59]]))
    }

    /// A 32-bit header field at `offset` (`user_version` at 60, `application_id` at 68).
    pub(crate) fn header_u32(&self, offset: usize) -> u32 {
        u32::from_be_bytes([self.data[offset], self.data[offset + 1], self.data[offset + 2], self.data[offset + 3]])
    }

    /// Reads a whole table by name.
    pub(crate) fn table(&self, name: &str) -> Result<Table> {
        for (kind, table, _, root, sql) in self.schema()? {
            if kind != "table" || !table.eq_ignore_ascii_case(name) {
                continue;
            }
            if root == 0 {
                return Err(bad(&format!("'{name}' is a virtual table")));
            }
            let sql = sql.as_str();
            let columns = columns(sql);
            // An INTEGER PRIMARY KEY column is the rowid, stored as NULL.
            let rowid_col = integer_primary_key(sql, &columns);
            let without_rowid = sql.to_ascii_uppercase().split_whitespace().collect::<Vec<_>>().join(" ").contains("WITHOUT ROWID");
            if without_rowid {
                return Err(bad(&format!("'{name}' is a WITHOUT ROWID table, which is not supported")));
            }
            let mut rows = Vec::new();
            self.scan(root, &mut rows, 0)?;
            let rows = decode_table_records(&rows, |payload| self.decode_record(payload))?;
            let rows = rows
                .into_iter()
                .map(|(rowid, mut v)| {
                    v.resize(columns.len().max(v.len()), Value::Null);
                    if let Some(c) = rowid_col
                        && v[c] == Value::Null
                    {
                        v[c] = Value::Int(rowid);
                    }
                    v
                })
                .collect();
            return Ok(Table { columns, rows });
        }
        Err(bad(&format!("no table '{name}'")))
    }

    /// The rows of a table by name, as `(rowid, record)`, without decoding them.
    pub(crate) fn raw_rows(&self, name: &str) -> Result<Vec<(i64, Vec<u8>)>> {
        for (kind, table, _, root, sql) in self.schema()? {
            if kind != "table" || !table.eq_ignore_ascii_case(name) {
                continue;
            }
            if root == 0 {
                return Err(bad(&format!("'{name}' is a virtual table")));
            }
            let without_rowid = sql.to_ascii_uppercase().split_whitespace().collect::<Vec<_>>().join(" ").contains("WITHOUT ROWID");
            if without_rowid {
                return Err(bad(&format!("'{name}' is a WITHOUT ROWID table, which is not supported")));
            }
            let mut rows = Vec::new();
            self.scan(root, &mut rows, 0)?;
            return Ok(rows);
        }
        Err(bad(&format!("no table '{name}'")))
    }
}

/// The root of an index on `table` whose leading columns are `want`, as written (an automatic
/// index of a `UNIQUE` constraint, or a `CREATE INDEX` on plain columns).
pub(crate) fn find_index(schema: &[SchemaEntry], table: &str, table_sql: &str, want: &[usize]) -> Option<u32> {
    find_index_exact(schema, table, table_sql, want, false)
}

/// [`find_index`], with `exact` asking for an index of the `want` columns alone, not one that goes
/// on with others (a covering index holds whole rows, so a descent of it reads their overflow pages).
pub(crate) fn find_index_exact(schema: &[SchemaEntry], table: &str, table_sql: &str, want: &[usize], exact: bool) -> Option<u32> {
    // An index ordered otherwise than the search compares (a column's own collation) is not used.
    if want.iter().any(|&c| column_has_collation(table_sql, c)) {
        return None;
    }
    // Nor one of a statement with comments, which the parsing below does not skip (it would number
    // the automatic indexes otherwise than SQLite).
    let code = without_quoted(table_sql);
    if code.contains("/*") || code.contains("--") {
        return None;
    }
    // Nor an automatic index of a constraint with a descending column or a collation (such as
    // `UNIQUE (a, b COLLATE NOCASE)`), which `autoindex_columns` does not report. Other columns'
    // collations do not matter.
    let unusual = constraint_items(table_sql).iter().any(|item| {
        without_quoted(item)
            .to_ascii_uppercase()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| w == "DESC" || w == "COLLATE")
    });
    let automatic = if unusual { Vec::new() } else { autoindex_columns(table_sql) };
    schema.iter().filter(|e| e.0 == "index" && e.2.eq_ignore_ascii_case(table) && e.3 != 0).find_map(|(_, name, _, root, sql)| {
        let columns = if sql.trim().is_empty() {
            let n: usize = name.rsplit('_').next()?.parse().ok()?;
            automatic.get(n.checked_sub(1)?)?.clone()
        } else {
            index_columns(sql, table_sql)?
        };
        (columns.starts_with(want) && (!exact || columns.len() == want.len())).then_some(*root)
    })
}

/// `sql` without its quoted strings and identifiers, so that a word in them (`DEFAULT 'desc'`)
/// is not taken for a keyword.
fn without_quoted(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut quote = None;
    for c in sql.chars() {
        match quote {
            // A doubled quote ends one quoted span and starts the next, dropping both.
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if matches!(c, '\'' | '"' | '`') => quote = Some(c),
            None if c == '[' => quote = Some(']'),
            None => out.push(c),
        }
    }
    out
}

/// Whether column `i` of a `CREATE TABLE` statement declares a collation other than BINARY,
/// which orders its indexes otherwise than [`compare_values`] does.
pub(crate) fn column_has_collation(sql: &str, i: usize) -> bool {
    column_defs(sql).get(i).is_some_and(|d| {
        let k = keywords(d);
        k.match_indices("COLLATE").any(|(at, _)| !k[at + 7..].trim_start().starts_with("BINARY"))
    })
}

/// The column definitions of a `CREATE TABLE` statement.
fn column_defs(sql: &str) -> Vec<String> {
    let Some(open) = sql.find('(') else { return Vec::new() };
    let body = &sql[open + 1..sql.rfind(')').unwrap_or(sql.len())];
    let mut out = Vec::new();
    let mut depth = 0;
    let mut current = String::new();
    for ch in body.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    out.push(current);
    out.into_iter()
        .map(|d| d.trim().to_string())
        .filter(|d| {
            let first = d.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
            !d.is_empty() && !matches!(first.as_str(), "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "CHECK" | "FOREIGN")
        })
        .collect()
}

/// Splits a column definition into its (unquoted) name and the rest: the declared type and
/// constraints.
fn split_column(def: &str) -> (String, &str) {
    let def = def.trim();
    let close = match def.chars().next() {
        Some('"') => Some('"'),
        Some('`') => Some('`'),
        Some('[') => Some(']'),
        Some('\'') => Some('\''),
        _ => None,
    };
    match close {
        Some(c) => {
            // Quoted: up to the closing quote, a doubled quote standing for one.
            let mut name = String::new();
            let mut chars = def.char_indices().skip(1).peekable();
            while let Some((i, ch)) = chars.next() {
                if ch == c {
                    if c != ']' && chars.peek().is_some_and(|&(_, n)| n == c) {
                        chars.next();
                        name.push(c);
                        continue;
                    }
                    return (name, &def[i + ch.len_utf8()..]);
                }
                name.push(ch);
            }
            (name, "")
        }
        None => {
            let end = def.find(|c: char| c.is_whitespace()).unwrap_or(def.len());
            (def[..end].to_string(), &def[end..])
        }
    }
}

/// The columns of a `CREATE TABLE` statement: names and declared types (`TEXT(10)`, `MEDIUMINT`,
/// empty when none).
pub(crate) fn column_types(sql: &str) -> Vec<(String, String)> {
    const CONSTRAINTS: [&str; 9] = ["PRIMARY", "NOT", "NULL", "UNIQUE", "CHECK", "DEFAULT", "COLLATE", "REFERENCES", "CONSTRAINT"];
    column_defs(sql)
        .iter()
        .map(|d| {
            let (name, rest) = split_column(d);
            let mut ty = String::new();
            let mut depth = 0;
            for word in rest.split_whitespace() {
                if depth == 0 && CONSTRAINTS.contains(&word.to_ascii_uppercase().as_str()) {
                    break;
                }
                depth += word.matches('(').count() as i32 - word.matches(')').count() as i32;
                if !ty.is_empty() {
                    ty.push(' ');
                }
                ty.push_str(word);
            }
            (name, ty)
        })
        .collect()
}

/// The `NOT NULL` and `UNIQUE` constraints of each column of a `CREATE TABLE` statement (in the
/// order of [`column_types`]).
pub(crate) fn column_constraints(sql: &str) -> Vec<(bool, bool)> {
    column_defs(sql)
        .iter()
        .map(|d| {
            let (_, rest) = split_column(d);
            let k = keywords(rest);
            let words: Vec<&str> = k.split_whitespace().collect();
            (words.windows(2).any(|w| w == ["NOT", "NULL"]), words.contains(&"UNIQUE"))
        })
        .collect()
}

/// The column names of a `CREATE TABLE` statement.
fn columns(sql: &str) -> Vec<String> {
    column_types(sql).into_iter().map(|(n, _)| n).collect()
}

/// The column of a `CREATE TABLE` statement that aliases the rowid.
pub(crate) fn rowid_column(sql: &str) -> Option<usize> {
    integer_primary_key(sql, &columns(sql))
}

/// The column that aliases the rowid (`INTEGER PRIMARY KEY`), as SQLite decides it: a column
/// declared `INTEGER` with a `PRIMARY KEY` constraint, or named by a table `PRIMARY KEY (column)`
/// constraint.
fn integer_primary_key(sql: &str, columns: &[String]) -> Option<usize> {
    let types = column_types(sql);
    let pk_in_def = column_defs(sql)
        .iter()
        .zip(&types)
        .position(|(d, (_, t))| t.eq_ignore_ascii_case("INTEGER") && split_column(d).1.to_ascii_uppercase().contains("PRIMARY KEY"));
    pk_in_def.or_else(|| {
        // A table constraint `PRIMARY KEY (column)` on a single INTEGER column.
        let upper = sql.to_ascii_uppercase();
        let at = upper.rfind("PRIMARY KEY")?;
        let rest = &sql[at + 11..];
        let inner = rest.trim_start().strip_prefix('(')?.split(')').next()?;
        if inner.contains(',') {
            return None;
        }
        let (name, _) = split_column(inner);
        let i = columns.iter().position(|c| c.eq_ignore_ascii_case(&name))?;
        types[i].1.eq_ignore_ascii_case("INTEGER").then_some(i)
    })
}

/// The items of a `CREATE TABLE` body: column definitions and table constraints, in order.
/// The items of a `CREATE TABLE` statement that make an automatic index: column definitions and
/// table constraints with `PRIMARY KEY` or `UNIQUE`.
pub(crate) fn constraint_items(sql: &str) -> Vec<String> {
    table_items(sql)
        .into_iter()
        .filter(|item| {
            let k = keywords(item);
            k.contains("PRIMARY KEY") || k.split(' ').any(|w| w == "UNIQUE")
        })
        .collect()
}

fn table_items(sql: &str) -> Vec<String> {
    let Some(open) = sql.find('(') else { return Vec::new() };
    let body = &sql[open + 1..sql.rfind(')').unwrap_or(sql.len())];
    let mut out = Vec::new();
    let mut depth = 0;
    let mut quote: Option<char> = None;
    let mut current = String::new();
    for ch in body.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(ch),
            (None, '[') => quote = Some(']'),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, ',') if depth == 0 => {
                out.push(std::mem::take(&mut current).trim().to_string());
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    out.push(current.trim().to_string());
    out.retain(|s| !s.is_empty());
    out
}

/// Text with its quoted strings and parenthesized parts blanked out, uppercase: for finding
/// keywords.
fn keywords(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0;
    let mut quote: Option<char> = None;
    for ch in s.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(ch),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, c) if depth == 0 => out.push(c.to_ascii_uppercase()),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The column names in a parenthesized list such as `(a, "b c" ASC)`, with whether each has
/// only a name (no `DESC` or `COLLATE`).
fn column_list(s: &str) -> Option<Vec<(String, bool)>> {
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    let inner = s.get(open + 1..close)?;
    Some(
        inner
            .split(',')
            .map(|item| {
                let (name, rest) = split_column(item);
                let rest = rest.trim().to_ascii_uppercase();
                (name, rest.is_empty() || rest == "ASC")
            })
            .collect(),
    )
}

/// The columns of a table's automatic indexes (`sqlite_autoindex_<table>_N`), in the order
/// SQLite numbers them: one per `PRIMARY KEY` (unless it is the rowid alias) and `UNIQUE`
/// constraint, column constraints and table constraints in the order they are written, an index
/// over the same columns as an earlier one being reused.
pub(crate) fn autoindex_columns(sql: &str) -> Vec<Vec<usize>> {
    let types = column_types(sql);
    let names: Vec<String> = types.iter().map(|(n, _)| n.clone()).collect();
    let find = |n: &str| names.iter().position(|c| c.eq_ignore_ascii_case(n));
    let mut out: Vec<Vec<usize>> = Vec::new();
    let add = |cols: Vec<usize>, out: &mut Vec<Vec<usize>>| {
        if !cols.is_empty() && !out.contains(&cols) {
            out.push(cols);
        }
    };
    let mut column = 0;
    for item in table_items(sql) {
        let k = keywords(&item);
        let constraint = {
            let first = k.split(' ').next().unwrap_or_default();
            matches!(first, "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "CHECK" | "FOREIGN")
        };
        if constraint {
            let body = match k.find("PRIMARY KEY").or_else(|| k.find("UNIQUE")) {
                Some(_) => item.as_str(),
                None => continue,
            };
            let Some(list) = column_list(body) else { continue };
            let cols: Vec<usize> = list.iter().filter_map(|(n, _)| find(n)).collect();
            let rowid = k.contains("PRIMARY KEY") && cols.len() == 1 && list[0].1 && types[cols[0]].1.eq_ignore_ascii_case("INTEGER");
            if !rowid {
                add(cols, &mut out);
            }
            continue;
        }
        let i = column;
        column += 1;
        let (_, rest) = split_column(&item);
        let rest = keywords(rest);
        // Constraints in the order they are written.
        let pk = rest.find("PRIMARY KEY");
        let unique = rest.find("UNIQUE");
        let mut found: Vec<(usize, bool)> = Vec::new();
        if let Some(p) = pk {
            found.push((p, true));
        }
        if let Some(u) = unique {
            found.push((u, false));
        }
        found.sort();
        for (at, is_pk) in found {
            if is_pk {
                let desc = rest[at..].starts_with("PRIMARY KEY DESC");
                if types.get(i).is_some_and(|(_, t)| t.eq_ignore_ascii_case("INTEGER")) && !desc {
                    continue;
                }
            }
            add(vec![i], &mut out);
        }
    }
    out
}

/// The columns a `CREATE [UNIQUE] INDEX name ON table (columns)` statement indexes, for an index
/// on plain columns (no expressions, `DESC`, `COLLATE` or `WHERE`). `None` otherwise.
pub(crate) fn index_columns(sql: &str, table_sql: &str) -> Option<Vec<usize>> {
    let names: Vec<String> = column_types(table_sql).into_iter().map(|(n, _)| n).collect();
    // A partial index (`WHERE`, however it is spaced) lacks rows, so it is not one.
    if keywords(sql).split(|c: char| !c.is_ascii_alphanumeric() && c != '_').any(|w| w == "WHERE") {
        return None;
    }
    let list = column_list(sql)?;
    list.iter().map(|(n, plain)| if *plain { names.iter().position(|c| c.eq_ignore_ascii_case(n)) } else { None }).collect()
}

/// The constant `DEFAULT` of each column of a `CREATE TABLE` statement: a number, a string or
/// NULL (`None` for columns without one, or whose default is an expression).
pub(crate) fn column_defaults(sql: &str) -> Vec<Option<Value>> {
    column_defs(sql)
        .iter()
        .map(|d| {
            let (_, rest) = split_column(d);
            let upper = rest.to_ascii_uppercase();
            let at = keywords(rest).find("DEFAULT").and(upper.find("DEFAULT"))?;
            let value = rest[at + 7..].trim_start();
            if let Some(s) = value.strip_prefix('\'') {
                let mut out = String::new();
                let mut chars = s.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\'' {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                            out.push(c);
                            continue;
                        }
                        return Some(Value::Text(out));
                    }
                    out.push(c);
                }
                return None;
            }
            let token: String = value.chars().take_while(|c| !c.is_whitespace() && *c != ',').collect();
            if token.eq_ignore_ascii_case("NULL") {
                return Some(Value::Null);
            }
            // SQLite stores the TRUE and FALSE keywords as the integers 1 and 0.
            if token.eq_ignore_ascii_case("TRUE") {
                return Some(Value::Int(1));
            }
            if token.eq_ignore_ascii_case("FALSE") {
                return Some(Value::Int(0));
            }
            if let Ok(i) = token.parse::<i64>() {
                return Some(Value::Int(i));
            }
            token.parse::<f64>().ok().map(Value::Real)
        })
        .collect()
}

/// Hostile SQLite page layouts shared by the readers' and the editor's tests.
#[cfg(test)]
pub(crate) mod fixtures {
    /// A database of `pages` zeroed 512-byte pages behind an SQLite header.
    pub(crate) fn database(pages: usize) -> Vec<u8> {
        let mut b = vec![0u8; 512 * pages];
        b[..16].copy_from_slice(b"SQLite format 3\0");
        b[16..18].copy_from_slice(&512u16.to_be_bytes());
        (b[18], b[19], b[21], b[22], b[23]) = (1, 1, 64, 32, 32);
        b[28..32].copy_from_slice(&(pages as u32).to_be_bytes());
        b[44..48].copy_from_slice(&4u32.to_be_bytes());
        b[56..60].copy_from_slice(&1u32.to_be_bytes());
        b
    }

    /// Makes page `n` an interior table page whose one cell child and right-most pointer both
    /// name `child`.
    pub(crate) fn interior(b: &mut [u8], n: usize, child: u32) {
        let (page, h) = ((n - 1) * 512, if n == 1 { 100 } else { 0 });
        b[page + h] = 0x05;
        b[page + h + 3..page + h + 5].copy_from_slice(&1u16.to_be_bytes());
        b[page + h + 8..page + h + 12].copy_from_slice(&child.to_be_bytes());
        b[page + h + 12..page + h + 14].copy_from_slice(&400u16.to_be_bytes());
        b[page + 400..page + 404].copy_from_slice(&child.to_be_bytes());
        b[page + 404] = 1;
    }

    /// A b-tree rooted at page 1 of `levels` interior pages, each page's cell and right-most
    /// pointer both naming the next page, over an empty leaf: a walk that does not notice a
    /// page reached twice visits the leaf 2^levels times.
    pub(crate) fn shared_children(levels: usize) -> Vec<u8> {
        let mut b = database(levels + 1);
        for n in 1..=levels {
            interior(&mut b, n, n as u32 + 1);
        }
        b[levels * 512] = 0x0d;
        b
    }

    /// Writes a table leaf cell at `off` on `page_num` (1-based) with `rowid` and payload `size`,
    /// returning the byte offset in `b` where the cell's local payload starts.
    pub(crate) fn write_leaf_cell(b: &mut [u8], page_num: usize, off: usize, rowid: u64, size: usize) -> usize {
        let page = (page_num - 1) * 512;
        let mut head = Vec::new();
        crate::drivers::vector::sqlite::varint(&mut head, size as u64);
        crate::drivers::vector::sqlite::varint(&mut head, rowid);
        b[page + off..page + off + head.len()].copy_from_slice(&head);
        page + off + head.len()
    }

    /// A 3-page database whose page-1 leaf cell declares 2 overflow pages within the file's
    /// length, with overflow page 2 pointing back to itself (`2 -> 2`).
    pub(crate) fn cyclic_overflow_self() -> Vec<u8> {
        let mut b = database(3);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&1u16.to_be_bytes());
        b[108..110].copy_from_slice(&200u16.to_be_bytes());
        let start = write_leaf_cell(&mut b, 1, 200, 1, 92 + 2 * 508);
        b[start + 92..start + 96].copy_from_slice(&2u32.to_be_bytes());
        b[512..516].copy_from_slice(&2u32.to_be_bytes());
        b
    }

    /// A 4-page database whose page-1 leaf cell declares 3 overflow pages within the file's
    /// length, with overflow pages forming a 2-page cycle (`2 -> 3 -> 2`).
    pub(crate) fn cyclic_overflow_pair() -> Vec<u8> {
        let mut b = database(4);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&1u16.to_be_bytes());
        b[108..110].copy_from_slice(&200u16.to_be_bytes());
        let start = write_leaf_cell(&mut b, 1, 200, 1, 92 + 3 * 508);
        b[start + 92..start + 96].copy_from_slice(&2u32.to_be_bytes());
        b[512..516].copy_from_slice(&3u32.to_be_bytes());
        b[1024..1028].copy_from_slice(&2u32.to_be_bytes());
        b
    }

    /// A 3-page database whose page-1 leaf has two cell pointers both naming the same valid
    /// overflow cell at offset 200 (with overflow chain `2 -> 3`).
    pub(crate) fn aliased_leaf_cells() -> Vec<u8> {
        let mut b = database(3);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&2u16.to_be_bytes());
        b[108..110].copy_from_slice(&200u16.to_be_bytes());
        b[110..112].copy_from_slice(&200u16.to_be_bytes());
        let start = write_leaf_cell(&mut b, 1, 200, 1, 92 + 2 * 508);
        b[start + 92..start + 96].copy_from_slice(&2u32.to_be_bytes());
        b[512..516].copy_from_slice(&3u32.to_be_bytes());
        b
    }

    /// A 2-page database whose page-1 leaf has two cells whose on-page byte ranges overlap
    /// (`[200, 222)` and `[210, 232)`).
    pub(crate) fn overlapping_leaf_cells() -> Vec<u8> {
        let mut b = database(2);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&2u16.to_be_bytes());
        b[108..110].copy_from_slice(&200u16.to_be_bytes());
        b[110..112].copy_from_slice(&210u16.to_be_bytes());
        write_leaf_cell(&mut b, 1, 200, 1, 20);
        write_leaf_cell(&mut b, 1, 210, 2, 20);
        b
    }

    /// A 3-page database whose page-1 leaf has two disjoint cells that both point to the same
    /// overflow page 2.
    pub(crate) fn shared_overflow_cells() -> Vec<u8> {
        let mut b = database(3);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&2u16.to_be_bytes());
        b[108..110].copy_from_slice(&150u16.to_be_bytes());
        b[110..112].copy_from_slice(&300u16.to_be_bytes());
        let start1 = write_leaf_cell(&mut b, 1, 150, 1, 92 + 508);
        b[start1 + 92..start1 + 96].copy_from_slice(&2u32.to_be_bytes());
        let start2 = write_leaf_cell(&mut b, 1, 300, 2, 92 + 508);
        b[start2 + 92..start2 + 96].copy_from_slice(&2u32.to_be_bytes());
        b
    }

    /// A 2-page database whose page-1 leaf cell needs exactly 1 overflow page (page 2), but
    /// page 2's next-overflow pointer loops back to itself (`2 -> 2`) instead of ending with 0.
    pub(crate) fn cyclic_overflow_single_page() -> Vec<u8> {
        let mut b = database(2);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&1u16.to_be_bytes());
        b[108..110].copy_from_slice(&200u16.to_be_bytes());
        let start = write_leaf_cell(&mut b, 1, 200, 1, 92 + 508);
        b[start + 92..start + 96].copy_from_slice(&2u32.to_be_bytes());
        b[512..516].copy_from_slice(&2u32.to_be_bytes());
        b
    }

    /// A 4-page database with interior page 1 pointing to two distinct leaves (pages 2 and 3)
    /// whose cells both reference the same overflow page 4.
    pub(crate) fn shared_overflow_leaves() -> Vec<u8> {
        let mut b = database(4);
        b[100] = 0x05;
        b[103..105].copy_from_slice(&1u16.to_be_bytes());
        b[108..112].copy_from_slice(&3u32.to_be_bytes());
        b[112..114].copy_from_slice(&400u16.to_be_bytes());
        b[400..404].copy_from_slice(&2u32.to_be_bytes());
        b[404] = 1;
        for (page, rowid) in [(2usize, 1u64), (3usize, 2u64)] {
            let p = (page - 1) * 512;
            b[p] = 0x0d;
            b[p + 3..p + 5].copy_from_slice(&1u16.to_be_bytes());
            b[p + 8..p + 10].copy_from_slice(&200u16.to_be_bytes());
            let start = write_leaf_cell(&mut b, page, 200, rowid, 92 + 508);
            b[start + 92..start + 96].copy_from_slice(&4u32.to_be_bytes());
        }
        b
    }

    /// A 5-page database with interior page 1 pointing to two distinct leaves (pages 2 and 3)
    /// whose cells reference disjoint overflow pages (4 and 5) with valid 1-column BLOB records.
    pub(crate) fn disjoint_overflow_leaves() -> Vec<u8> {
        let mut b = database(5);
        b[100] = 0x05;
        b[103..105].copy_from_slice(&1u16.to_be_bytes());
        b[108..112].copy_from_slice(&3u32.to_be_bytes());
        b[112..114].copy_from_slice(&400u16.to_be_bytes());
        b[400..404].copy_from_slice(&2u32.to_be_bytes());
        b[404] = 1;
        for (page, rowid, overflow) in [(2usize, 1u64, 4u32), (3usize, 2u64, 5u32)] {
            let p = (page - 1) * 512;
            b[p] = 0x0d;
            b[p + 3..p + 5].copy_from_slice(&1u16.to_be_bytes());
            b[p + 8..p + 10].copy_from_slice(&200u16.to_be_bytes());
            let start = write_leaf_cell(&mut b, page, 200, rowid, 92 + 508);
            // 3-byte record header + 597-byte BLOB (serial type 12 + 2*597 = 1206 -> [0x89, 0x36]).
            b[start..start + 3].copy_from_slice(&[3, 0x89, 0x36]);
            b[start + 3] = rowid as u8;
            b[start + 92..start + 96].copy_from_slice(&overflow.to_be_bytes());
        }
        b
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{database, interior, shared_children};
    use super::*;

    /// GDAL 3.13.3 table order is preserved without decoding skipped overflow records.
    #[test]
    fn table_pages_preserve_row_ordinals_and_primary_keys() {
        use crate::drivers::vector::sqlite as writer;
        let table = writer::Table {
            name: "records".into(),
            sql: "CREATE TABLE records(fid INTEGER PRIMARY KEY,name TEXT,payload BLOB)".into(),
            rows: (0..1800)
                .map(|i| {
                    (
                        i * 3 + 11,
                        vec![
                            writer::Value::Null,
                            writer::Value::Text(format!("café水-{i}")),
                            writer::Value::Blob(vec![i as u8; if i % 7 == 0 { 8192 } else { 3 }]),
                        ],
                    )
                })
                .collect(),
            autoindexes: vec![],
        };
        let db = Db::new(writer::write_database(&[table], &[], 0, 0).unwrap()).unwrap();
        let all = db.table("records").unwrap();
        let before_schema = db.decoded_record_count();
        db.visit_table_rows("records", None, 0, Some(0), &mut |_, _| panic!("zero limit visited a record")).unwrap();
        let schema_decodes = db.decoded_record_count() - before_schema;
        assert_eq!(schema_decodes, 1, "even a zero limit reads the one-row schema to find the table");
        for (skip, limit) in [(0, Some(0)), (1, Some(2)), (497, Some(5)), (1799, None), (1800, None), (usize::MAX, Some(usize::MAX))] {
            let mut rows = Vec::new();
            let mut ordinals = Vec::new();
            let before = db.decoded_record_count();
            db.visit_table_rows("records", None, skip, limit, &mut |ordinal, row| {
                ordinals.push(ordinal);
                rows.push(row.values()?);
                Ok(true)
            })
            .unwrap();
            let start = skip.min(all.rows.len());
            let end = limit.map_or(all.rows.len(), |m| start.saturating_add(m).min(all.rows.len()));
            assert_eq!(rows, all.rows[start..end]);
            assert_eq!(ordinals, (start..end).collect::<Vec<_>>());
            assert_eq!(db.decoded_record_count() - before - schema_decodes, end - start);
        }
        let mut rows = Vec::new();
        db.visit_table_rows("records", Some(&[11, 14, 15, 35]), 1, Some(2), &mut |_, row| {
            rows.push(row.values()?);
            Ok(true)
        })
        .unwrap();
        assert_eq!(rows, [all.rows[1].clone(), all.rows[8].clone()]);
    }

    /// Geometry projection does not materialize neighboring text, including UTF-16 databases.
    #[test]
    fn borrowed_blob_projection_leaves_other_values_undecoded() {
        use crate::drivers::vector::sqlite as writer;
        let payload = writer::record(&[
            writer::Value::Text("café水".repeat(2000)),
            writer::Value::Blob(vec![1, 2, 3, 255]),
            writer::Value::Null,
            writer::Value::Blob(Vec::new()),
        ]);
        for encoding in 1u32..=3 {
            let mut bytes = database(2);
            bytes[56..60].copy_from_slice(&encoding.to_be_bytes());
            let db = Db::new(bytes).unwrap();
            let row = TableRow { db: &db, payload: &payload, rowid: 1, rowid_col: None, columns: 4 };
            let blob = row.blob(1).unwrap().unwrap();
            assert_eq!(blob, &[1, 2, 3, 255]);
            assert!(blob.as_ptr() >= payload.as_ptr() && blob.as_ptr() < payload.as_ptr_range().end);
            assert!(row.blob(0).unwrap().is_none());
            assert!(row.blob(2).unwrap().is_none());
            assert_eq!(row.blob(3).unwrap(), Some([].as_slice()));
            assert!(row.blob(4).unwrap().is_none());
            assert_eq!(db.decoded_record_count(), 0);
            let truncated = TableRow { payload: &payload[..payload.len() - 2], ..row };
            assert!(truncated.blob(1).is_err());
        }
    }

    #[test]
    fn paged_table_walk_rejects_shared_children() {
        let db = Db::new(shared_children(4)).unwrap();
        let mut visit = |_, _, _: &[u8]| Ok(true);
        let mut scan = TableScan { skip: 0, remaining: None, ordinal: 0, visited: PageSet::new(db.pages() as u64), visit: &mut visit };
        assert!(db.walk_table(1, &mut scan, 0).is_err());
    }

    /// Makes page 1 a table leaf with one cell at offset 200 of rowid 1 and payload `size`,
    /// returning where its local payload starts.
    fn leaf_cell(b: &mut [u8], size: usize) -> usize {
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&1u16.to_be_bytes());
        b[108..110].copy_from_slice(&200u16.to_be_bytes());
        let mut cell = Vec::new();
        crate::drivers::vector::sqlite::varint(&mut cell, size as u64);
        cell.push(1);
        b[200..200 + cell.len()].copy_from_slice(&cell);
        200 + cell.len()
    }

    /// Page sizes that are not a power of two from 512, and reserved space leaving fewer than
    /// 480 usable bytes, are errors, not an arithmetic underflow or out-of-range page index.
    #[test]
    fn invalid_page_sizes_are_errors() {
        for (size, reserved) in [(0u16, 0u8), (2, 0), (256, 0), (513, 0), (512, 40), (512, 255)] {
            let mut b = database(2);
            b[16..18].copy_from_slice(&size.to_be_bytes());
            b[20] = reserved;
            assert!(Db::new(b).is_err(), "page size {size}, reserved {reserved}");
        }
        let mut b = database(2);
        b[20] = 32;
        assert!(Db::new(b).is_ok());
    }

    /// An overflow chain cannot be longer than the file: a payload size implying more overflow
    /// pages than it has is an error before anything is allocated for it (a 64 GiB payload over
    /// a self-referencing page would allocate until out of memory), and a chain that ends short
    /// of its payload is an error. Cyclic overflow chains within the file's length are also
    /// rejected (see `cyclic_overflow_chains_are_errors`).
    #[test]
    fn overflow_chains_longer_than_the_file_are_errors() {
        // Ten pages of overflow over a page that names itself as the next one, rejected by the
        // size check before the chain is walked.
        let mut b = database(2);
        let start = leaf_cell(&mut b, 10 * 508);
        // The local part is 39 bytes for this size (`k` exceeds the 477-byte maximum, so it is
        // the minimum `m`), then the first overflow page number.
        b[start + 39..start + 43].copy_from_slice(&2u32.to_be_bytes());
        b[512..516].copy_from_slice(&2u32.to_be_bytes());
        assert!(Db::new(b).unwrap().leaf_rows(1).is_err());

        // Two pages of overflow within the file's length, passing the size check, but the chain
        // ends after one: the walk stops short of the payload. The local part is 92 bytes here
        // (`k` is 39 + 1069 % 508).
        let mut b = database(3);
        let start = leaf_cell(&mut b, 92 + 2 * 508);
        b[start + 92..start + 96].copy_from_slice(&2u32.to_be_bytes());
        assert!(Db::new(b).unwrap().leaf_rows(1).is_err());

        // The same, with the chain pointing past the file's last page.
        let mut b = database(3);
        let start = leaf_cell(&mut b, 92 + 2 * 508);
        b[start + 92..start + 96].copy_from_slice(&2u32.to_be_bytes());
        b[512..516].copy_from_slice(&9u32.to_be_bytes());
        assert!(Db::new(b).unwrap().leaf_rows(1).is_err());

        // A chain that holds the payload reads it.
        let mut b = database(3);
        let start = leaf_cell(&mut b, 92 + 2 * 508);
        b[start + 92..start + 96].copy_from_slice(&2u32.to_be_bytes());
        b[512..516].copy_from_slice(&3u32.to_be_bytes());
        assert_eq!(Db::new(b).unwrap().leaf_rows(1).unwrap()[0].1.len(), 92 + 2 * 508);
    }

    /// Cyclic overflow chains (a page referencing itself, a multi-page loop, or an overflow page
    /// referencing the leaf page itself) and cells sharing an overflow page are rejected even when
    /// the declared payload size fits within the file's page count.
    #[test]
    fn cyclic_overflow_chains_are_errors() {
        for bytes in [fixtures::cyclic_overflow_self(), fixtures::cyclic_overflow_pair(), fixtures::cyclic_overflow_single_page()] {
            let db = Db::new(bytes).unwrap();
            assert!(db.leaf_rows(1).is_err());
            assert!(db.lookup(1, 1).is_err());
            assert!(db.rows(1).is_err());
            let mut visit = |_, _, _: &[u8]| Ok(true);
            let mut scan = TableScan { skip: 0, remaining: None, ordinal: 0, visited: PageSet::new(db.pages() as u64), visit: &mut visit };
            assert!(db.walk_table(1, &mut scan, 0).is_err());
            assert!(db.scan_columns(1, &[0], &mut |_, _| {}).is_err());
        }

        // Leaf page 2 pointing to itself as its own overflow page.
        let mut b = database(2);
        b[512] = 0x0d;
        b[512 + 3..512 + 5].copy_from_slice(&1u16.to_be_bytes());
        b[512 + 8..512 + 10].copy_from_slice(&200u16.to_be_bytes());
        let start = fixtures::write_leaf_cell(&mut b, 2, 200, 1, 92 + 508);
        b[start + 92..start + 96].copy_from_slice(&2u32.to_be_bytes());
        let db = Db::new(b).unwrap();
        assert!(db.leaf_rows(2).is_err());
        assert!(db.lookup(2, 1).is_err());

        // Two disjoint cells on the same leaf pointing to the same overflow page, and two
        // distinct leaves sharing an overflow page across parallel Db::scan decoding.
        for bytes in [fixtures::shared_overflow_cells(), fixtures::shared_overflow_leaves()] {
            let db = Db::new(bytes).unwrap();
            assert!(db.rows(1).is_err());
            let mut visit = |_, _, _: &[u8]| Ok(true);
            let mut scan = TableScan { skip: 0, remaining: None, ordinal: 0, visited: PageSet::new(db.pages() as u64), visit: &mut visit };
            assert!(db.walk_table(1, &mut scan, 0).is_err());
            assert!(db.scan_columns(1, &[0], &mut |_, _| {}).is_err());
        }

        // Two distinct leaves with disjoint overflow chains must succeed across full scan,
        // streamed table walk, column projection, and key lookup.
        let db = Db::new(fixtures::disjoint_overflow_leaves()).unwrap();
        let rows = db.rows(1).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0], (1, vals) if matches!(vals.as_slice(), [Value::Blob(b)] if b.len() == 597 && b[0] == 1)));
        assert!(matches!(&rows[1], (2, vals) if matches!(vals.as_slice(), [Value::Blob(b)] if b.len() == 597 && b[0] == 2)));
        let mut seen = Vec::new();
        let mut visit = |_, rowid, payload: &[u8]| {
            seen.push((rowid, payload[3]));
            Ok(true)
        };
        let mut scan = TableScan { skip: 0, remaining: None, ordinal: 0, visited: PageSet::new(db.pages() as u64), visit: &mut visit };
        db.walk_table(1, &mut scan, 0).unwrap();
        assert_eq!(seen, vec![(1, 1), (2, 2)]);
        let mut col_rowids = Vec::new();
        db.scan_columns(1, &[0], &mut |rowid, vals| col_rowids.push((rowid, vals.len()))).unwrap();
        assert_eq!(col_rowids, vec![(1, 1), (2, 1)]);
        assert_eq!(db.lookup(1, 1).unwrap().unwrap()[3], 1);
        assert_eq!(db.lookup(1, 2).unwrap().unwrap()[3], 2);
        assert!(db.lookup(1, 3).unwrap().is_none());
    }

    /// Leaf cell pointers that alias, overlap another cell's on-page bytes, or overlap the page
    /// header / cell pointer array are errors; disjoint adjacent cells in arbitrary physical order
    /// still decode in cell-pointer order.
    #[test]
    fn aliased_and_overlapping_leaf_cells_are_errors() {
        for bytes in [fixtures::aliased_leaf_cells(), fixtures::overlapping_leaf_cells()] {
            let db = Db::new(bytes).unwrap();
            assert!(db.leaf_rows(1).is_err());
            // A lookup binary-searches the cell pointers and reads one payload, so aliased cells
            // cannot duplicate rows or amplify work there; it returns the single matching cell.
            assert!(db.lookup(1, 1).unwrap().is_some());
            let mut visit = |_, _, _: &[u8]| Ok(true);
            let mut scan = TableScan { skip: 0, remaining: None, ordinal: 0, visited: PageSet::new(db.pages() as u64), visit: &mut visit };
            assert!(db.walk_table(1, &mut scan, 0).is_err());
            assert!(db.scan_columns(1, &[0], &mut |_, _| {}).is_err());
        }

        // Cell pointer falling inside the page header / cell pointer array (`104 < 110`).
        let mut b = database(2);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&1u16.to_be_bytes());
        b[108..110].copy_from_slice(&104u16.to_be_bytes());
        let db = Db::new(b).unwrap();
        assert!(db.leaf_rows(1).is_err());
        assert!(db.lookup(1, 1).is_err());

        // Two adjacent non-overlapping cells stored in reverse physical offset order still read in
        // cell-pointer order.
        let mut b = database(2);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&2u16.to_be_bytes());
        b[108..110].copy_from_slice(&300u16.to_be_bytes());
        b[110..112].copy_from_slice(&278u16.to_be_bytes());
        let s1 = fixtures::write_leaf_cell(&mut b, 1, 300, 10, 20);
        b[s1..s1 + 20].fill(0xaa);
        let s2 = fixtures::write_leaf_cell(&mut b, 1, 278, 20, 20);
        b[s2..s2 + 20].fill(0xbb);
        let rows = Db::new(b).unwrap().leaf_rows(1).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], (10, vec![0xaa; 20]));
        assert_eq!(rows[1], (20, vec![0xbb; 20]));
    }

    /// Interior pages that share children (each page's cell and right-most pointer naming the
    /// next page) are an error: walking them would visit 2^depth leaves, so that a 31 KB file
    /// ran forever. Five levels here would visit the leaf 32 times.
    #[test]
    fn b_tree_pages_reached_twice_are_errors() {
        let db = Db::new(shared_children(5)).unwrap();
        let error = db.schema().unwrap_err();
        assert!(error.to_string().contains("reached twice"), "{error}");
        assert!(db.raw_rows("t").is_err());
    }

    /// Cell pointers and cell offsets past the end of a page are errors, not slice panics.
    #[test]
    fn cell_offsets_past_the_page_are_errors() {
        // An interior cell at the page's last bytes.
        let mut b = database(3);
        interior(&mut b, 1, 2);
        b[112..114].copy_from_slice(&510u16.to_be_bytes());
        b[512] = 0x0d;
        let db = Db::new(b).unwrap();
        assert!(db.schema().is_err());
        assert!(db.lookup(1, 1).is_err());
        // A leaf with more cell pointers than its page holds.
        let mut b = database(2);
        b[100] = 0x0d;
        b[103..105].copy_from_slice(&u16::MAX.to_be_bytes());
        let db = Db::new(b).unwrap();
        assert!(db.schema().is_err());
        assert!(db.lookup(1, 1).is_err());
    }

    /// A record whose header declares values longer than the record is an error: an earlier
    /// column's length once moved the next column's start past the record, a slice panic.
    #[test]
    fn records_running_past_their_end_are_errors() {
        // A header of three bytes: a 57-byte BLOB, then a one-byte integer; seven value bytes.
        let record = [3u8, 12 + 2 * 57, 1, 0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 7];
        assert!(Db::record_column(&record, 1).is_err());
        assert!(Db::record_column(&record, 0).is_err());
        assert!(Db::record_values(&record).is_err());
        // Serial types whose lengths would overflow a sum of them.
        let mut record = vec![0u8];
        for _ in 0..3 {
            crate::drivers::vector::sqlite::varint(&mut record, i64::MAX as u64);
        }
        record[0] = record.len() as u8;
        assert!(Db::record_column(&record, 2).is_err());
        assert!(Db::record_values(&record).is_err());
        // A header longer than the record.
        assert!(Db::record_values(&[9, 1, 1]).is_err());
        // A record that holds its values decodes.
        let record = [3u8, 12 + 2 * 2, 1, 0xab, 0xcd, 7];
        assert_eq!(Db::record_column(&record, 1).unwrap(), Value::Int(7));
        assert_eq!(Db::record_values(&record).unwrap(), [Value::Blob(vec![0xab, 0xcd]), Value::Int(7)]);
        assert_eq!(Db::record_column(&record, 2).unwrap(), Value::Null);
    }

    #[test]
    fn display_reads_replace_invalid_text_but_rewrites_remain_strict() {
        mod fixtures {
            include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sqlite_encodings/fixtures.rs"));
        }
        for (name, bytes) in fixtures::DATABASES.iter().filter(|(name, _)| name.ends_with("-invalid")) {
            let db = Db::new(bytes.to_vec()).unwrap();
            let root = db.schema().unwrap().iter().find(|e| e.1 == "couches_é水").unwrap().3;
            assert_eq!(db.rows(root).unwrap()[1].1[2], Value::Text("\u{fffd}".into()), "{name}");
            assert!(db.stored_rows(root).is_err(), "{name}");
        }
    }

    #[test]
    fn table_record_errors_stop_before_later_batches_in_row_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let rows: Vec<_> = (0..RECORD_BATCH as i64 + 600).map(|i| (i, i.to_be_bytes().to_vec())).collect();
        let calls = AtomicUsize::new(0);
        let error = decode_table_records(&rows, |bytes| {
            calls.fetch_add(1, Ordering::Relaxed);
            let row = i64::from_be_bytes(bytes.try_into().unwrap());
            if row == 2 || row == 100 {
                return Err(bad(&format!("row {row}")));
            }
            Ok(vec![Value::Int(row)])
        })
        .unwrap_err();
        assert!(error.to_string().contains("row 2"));
        assert_eq!(calls.load(Ordering::Relaxed), RECORD_BATCH);
        let decoded = decode_table_records(&rows, |bytes| Ok(vec![Value::Int(i64::from_be_bytes(bytes.try_into().unwrap()))])).unwrap();
        assert_eq!(decoded.len(), rows.len());
        for (id, values) in decoded {
            assert_eq!(values, [Value::Int(id)]);
        }
    }

    #[test]
    fn parses_quoted_columns_and_types() {
        let sql = r#"CREATE TABLE "a b" ( "fid" INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, "geom" MULTIPOLYGON, "my ""x"" col" TEXT(10) NOT NULL DEFAULT 'a', n MEDIUMINT, d DATETIME DEFAULT (strftime('%Y','now')))"#;
        let t = column_types(sql);
        assert_eq!(
            t,
            vec![
                ("fid".to_string(), "INTEGER".to_string()),
                ("geom".into(), "MULTIPOLYGON".into()),
                ("my \"x\" col".into(), "TEXT(10)".into()),
                ("n".into(), "MEDIUMINT".into()),
                ("d".into(), "DATETIME".into())
            ]
        );
        assert_eq!(integer_primary_key(sql, &columns(sql)), Some(0));
        let sql = "CREATE TABLE t (id INTEGER NOT NULL, v TEXT, CONSTRAINT pk PRIMARY KEY (id))";
        assert_eq!(integer_primary_key(sql, &columns(sql)), Some(0));
    }

    #[test]
    fn finds_automatic_indexes_as_sqlite() {
        // GDAL's GeoPackage tables.
        let contents = "CREATE TABLE gpkg_contents (table_name TEXT NOT NULL PRIMARY KEY,data_type TEXT NOT NULL,identifier TEXT UNIQUE,description TEXT DEFAULT '',last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),min_x DOUBLE, min_y DOUBLE,max_x DOUBLE, max_y DOUBLE,srs_id INTEGER,CONSTRAINT fk_gc_r_srs_id FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id))";
        assert_eq!(autoindex_columns(contents), vec![vec![0], vec![2]]);
        let geometry_columns = "CREATE TABLE gpkg_geometry_columns (table_name TEXT NOT NULL,column_name TEXT NOT NULL,geometry_type_name TEXT NOT NULL,srs_id INTEGER NOT NULL,z TINYINT NOT NULL,m TINYINT NOT NULL,CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name),CONSTRAINT uk_gc_table_name UNIQUE (table_name),CONSTRAINT fk_gc_tn FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name),CONSTRAINT fk_gc_srs FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys (srs_id))";
        assert_eq!(autoindex_columns(geometry_columns), vec![vec![0, 1], vec![0]]);
        let metadata =
            "CREATE TABLE gpkg_metadata (id INTEGER CONSTRAINT m_pk PRIMARY KEY ASC NOT NULL,md_scope TEXT NOT NULL DEFAULT 'dataset')";
        assert!(autoindex_columns(metadata).is_empty());
        let tiles = "CREATE TABLE \"t\" (id INTEGER PRIMARY KEY AUTOINCREMENT,zoom_level INTEGER NOT NULL,tile_column INTEGER NOT NULL,tile_row INTEGER NOT NULL,tile_data BLOB NOT NULL,UNIQUE (zoom_level, tile_column, tile_row))";
        assert_eq!(autoindex_columns(tiles), vec![vec![1, 2, 3]]);
        assert_eq!(autoindex_columns("CREATE TABLE t (a TEXT PRIMARY KEY, b TEXT UNIQUE, UNIQUE (a))"), vec![vec![0], vec![1]]);
        assert_eq!(index_columns("CREATE INDEX i ON t (b, \"a\")", "CREATE TABLE t (a, b)"), Some(vec![1, 0]));
        assert_eq!(index_columns("CREATE INDEX i ON t (b DESC)", "CREATE TABLE t (a, b)"), None);
        assert_eq!(
            column_defaults("CREATE TABLE t (a TEXT DEFAULT 'it''s', b INTEGER DEFAULT 3, c REAL DEFAULT (1+1), d TEXT)"),
            vec![Some(Value::Text("it's".into())), Some(Value::Int(3)), None, None]
        );
        assert_eq!(
            column_defaults("CREATE TABLE t (a BOOLEAN DEFAULT TRUE, b BOOLEAN DEFAULT false, c BOOLEAN NOT NULL DEFAULT True)"),
            vec![Some(Value::Int(1)), Some(Value::Int(0)), Some(Value::Int(1))]
        );
    }

    /// No index is taken from a table whose statement has comments, which the statement parser
    /// does not skip: SQLite numbers `UNIQUE/* note */ (note)`'s automatic index first, which the
    /// parser does not see as a constraint.
    #[test]
    fn indexes_are_not_guessed_past_comments() {
        let schema: Vec<SchemaEntry> = [("sqlite_autoindex_t_1", 3), ("sqlite_autoindex_t_2", 4)]
            .map(|(n, root)| ("index".into(), n.into(), "t".into(), root, String::new()))
            .into();
        let sql = "CREATE TABLE t (id INTEGER PRIMARY KEY, zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB, note TEXT, UNIQUE/* note */ (note), UNIQUE (zoom_level, tile_column, tile_row))";
        assert_eq!(find_index(&schema, "t", sql, &[1, 2, 3]), None);
        assert_eq!(find_index(&schema, "t", &sql.replace("/* note */", " -- note\n"), &[1, 2, 3]), None);
        assert_eq!(find_index(&schema, "t", &sql.replace("/* note */", " "), &[1, 2, 3]), Some(4));
        // In a quoted name, `--` is no comment.
        let quoted = sql.replace("note TEXT", "\"a--b\" TEXT").replace("/* note */ (note)", " (\"a--b\")");
        assert_eq!(find_index(&schema, "t", &quoted, &[1, 2, 3]), Some(4));
    }

    /// Index keys are compared as SQLite orders them: an integer past 2^53 and a real exactly,
    /// and text by its bytes in the database's encoding.
    #[test]
    fn compares_index_keys_as_sqlite() {
        use std::cmp::Ordering::*;
        let big = 1i64 << 53;
        assert_eq!(compare_values(&Value::Int(big + 1), &Value::Real(big as f64), 1), Greater);
        assert_eq!(compare_values(&Value::Real(big as f64), &Value::Int(big + 1), 1), Less);
        assert_eq!(compare_values(&Value::Int(big), &Value::Real(big as f64), 1), Equal);
        assert_eq!(compare_values(&Value::Int(1), &Value::Real(1.5), 1), Less);
        assert_eq!(compare_values(&Value::Int(-2), &Value::Real(-1.5), 1), Less);
        assert_eq!(compare_values(&Value::Int(i64::MAX), &Value::Real(9.3e18), 1), Less);
        assert_eq!(compare_values(&Value::Real(-0.0), &Value::Real(0.0), 1), Equal);
        assert_eq!(compare_values(&Value::Int(0), &Value::Real(-0.0), 1), Equal);
        // U+0100 is after 'B' in UTF-8 and UTF-16BE, but before it in UTF-16LE.
        let (b, a) = (Value::Text("B".into()), Value::Text("\u{100}".into()));
        assert_eq!(compare_values(&b, &a, 1), Less);
        assert_eq!(compare_values(&b, &a, 3), Less);
        assert_eq!(compare_values(&b, &a, 2), Greater);
        assert!(column_has_collation("CREATE TABLE t (a TEXT COLLATE NOCASE, b TEXT COLLATE BINARY, c TEXT)", 0));
        assert!(!column_has_collation("CREATE TABLE t (a TEXT COLLATE NOCASE, b TEXT COLLATE BINARY, c TEXT)", 1));
        assert!(!column_has_collation("CREATE TABLE t (a TEXT COLLATE NOCASE, b TEXT COLLATE BINARY, c TEXT)", 2));
    }

    #[test]
    fn parses_column_lists() {
        assert_eq!(
            columns(
                "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, zoom_level INTEGER NOT NULL, tile_data BLOB, UNIQUE (zoom_level))"
            ),
            vec!["id", "zoom_level", "tile_data"]
        );
        assert_eq!(varint(&[0x81, 0x00], 0), Some((128, 2)));
    }

    #[test]
    fn page_set_handles_large_page_counts_on_demand() {
        // Dense path: boundary checks and duplicate detection across mutable and shared sets.
        let mut dense = PageSet::new(100);
        assert!(dense.insert(0).is_err());
        assert!(dense.insert(101).is_err());
        dense.insert(1).unwrap();
        assert!(dense.insert(1).unwrap_err().to_string().contains("b-tree page reached twice"));
        dense.insert(100).unwrap();
        let shared = dense.into_shared();
        assert!(shared.insert(0).is_err());
        assert!(shared.insert(101).is_err());
        assert!(shared.insert(1).unwrap_err().to_string().contains("overflow page reached twice"));
        shared.insert(2).unwrap();
        assert!(shared.insert(2).unwrap_err().to_string().contains("overflow page reached twice"));

        // Large page counts are capped to SQLite's 32-bit page range and allocated on demand.
        let mut large = PageSet::new(u64::from(u32::MAX) + 1024);
        assert_eq!(large.pages, u64::from(u32::MAX));
        large.insert(1).unwrap();
        large.insert(u32::MAX).unwrap();
        assert!(large.insert(u32::MAX).unwrap_err().to_string().contains("b-tree page reached twice"));
        let shared = large.into_shared();
        assert!(shared.insert(0).is_err());
        assert!(shared.insert(u32::MAX).unwrap_err().to_string().contains("overflow page reached twice"));
        shared.insert(u32::MAX - 1).unwrap();
        assert!(shared.insert(u32::MAX - 1).unwrap_err().to_string().contains("overflow page reached twice"));

        // Even u64::MAX does not allocate up front.
        let mut max_set = PageSet::new(u64::MAX);
        assert_eq!(max_set.pages, u64::from(u32::MAX));
        max_set.insert(u32::MAX).unwrap();
    }
}
