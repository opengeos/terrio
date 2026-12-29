//! Data elements: where the bytes that a tag and reference number stand for are, and how to get
//! them.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use super::coders::{self, Coder, NBit, Szip};
use super::source::{Error, Result, Source, check_ends, format_error, zeroed};
use super::table::{Field, Vdata};
use super::values::Type;

/// Metadata is read in blocks of this many bytes.
const BLOCK: u64 = 1 << 12;
/// Blocks this many bytes apart are asked for as one.
const GAP: u64 = 1 << 14;
/// The start of a file, asked for first.
pub(super) const HEAD: u64 = 1 << 16;
/// Where the first block of descriptors is.
const FIRST: u64 = 4;
/// The largest piece of metadata.
const MAX_META: u64 = 1 << 26;
/// The most bytes of one value in a chunk: all the colours of a point are one there.
const MAX_VALUE: usize = 1 << 16;
/// Elements inside elements.
const MAX_DEPTH: u32 = 4;

const NULL: u16 = 1;
const LINKED: u16 = 20;
pub(super) const COMPRESSED: u16 = 40;
/// A chunk of an array.
pub(super) const CHUNK: u16 = 61;
pub(super) const VDATA: u16 = 1962;
pub(super) const VDATA_BYTES: u16 = 1963;

/// A tag, which says what kind of thing an element is, and a reference number.
pub(super) type Id = (u16, u16);

/// A big-endian record, taken from the front.
pub(super) struct Record<'a>(pub &'a [u8]);

impl<'a> Record<'a> {
    pub fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        match self.0.split_at_checked(len) {
            Some((bytes, rest)) => {
                self.0 = rest;
                Ok(bytes)
            }
            None => format_error("a record in the file's directory ends early"),
        }
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?.iter().fold(0, |_, &b| b))
    }

    pub fn u16(&mut self) -> Result<u16> {
        Ok(self.take(2)?.iter().fold(0, |n, &b| n << 8 | u16::from(b)))
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(self.take(4)?.iter().fold(0, |n, &b| n << 8 | u32::from(b)))
    }

    pub fn id(&mut self) -> Result<Id> {
        Ok((self.u16()?, self.u16()?))
    }

    /// Text after its length.
    pub fn text(&mut self) -> Result<String> {
        let len = self.u16()?;
        Ok(text(self.take(len.into())?))
    }
}

/// Text up to a zero: UTF-8, or else Latin-1.
pub(super) fn text(bytes: &[u8]) -> String {
    let bytes = bytes.split(|&b| b == 0).next().unwrap_or_default();
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// Reads metadata: in blocks that are kept while a file is opened, or just the bytes asked for.
pub(super) struct Meta<'a> {
    src: &'a dyn Source,
    blocks: Option<RefCell<HashMap<u64, Rc<[u8]>>>>,
    /// The bytes read, however often: records that overlap could make far more of them than the file has.
    taken: Cell<u64>,
}

impl<'a> Meta<'a> {
    pub fn in_blocks(src: &'a dyn Source) -> Self {
        Self { src, blocks: Some(RefCell::default()), taken: Cell::new(0) }
    }

    pub fn exact(src: &'a dyn Source) -> Self {
        Self { src, blocks: None, taken: Cell::new(0) }
    }

    /// Charges `len` metadata bytes against both the per-record limit and the cumulative budget.
    pub fn charge(&self, len: u64) -> Result<()> {
        if len > MAX_META {
            return Err(Error::TooLarge(format!("a record of {len} bytes in the file's directory")));
        }
        // Records of a sound file don't overlap, and few are looked at more than once.
        let taken = self.taken.get().saturating_add(len);
        if taken > self.src.len().saturating_mul(4).saturating_add(MAX_META / 8) {
            return Err(Error::Overrun(
                "the records of the file's directory, and the names in them each time they are used, are together far larger than the file"
                    .into(),
            ));
        }
        self.taken.set(taken);
        Ok(())
    }

    pub fn bytes(&self, at: u64, len: u64) -> Result<Vec<u8>> {
        let end = at.checked_add(len).ok_or(Error::Truncated { at })?;
        if end > self.src.len() {
            return Err(Error::Truncated { at });
        }
        self.charge(len)?;
        let Some(blocks) = &self.blocks else { return Ok(self.src.read(at, len as usize)?.into_owned()) };
        let file = self.src.len();
        let mut out = Vec::new();
        out.try_reserve_exact(len as usize).map_err(|_| Error::TooLarge(format!("no memory for {len} bytes")))?;
        for n in at / BLOCK..end.div_ceil(BLOCK) {
            let start = n * BLOCK;
            let held = blocks.borrow().get(&n).cloned();
            let block = match held {
                Some(block) => block,
                None => {
                    let block: Rc<[u8]> = self.src.read(start, (file - start).min(BLOCK) as usize)?.into();
                    blocks.borrow_mut().insert(n, Rc::clone(&block));
                    block
                }
            };
            let part = (at.max(start) - start) as usize..(end.min(start + BLOCK) - start) as usize;
            out.extend_from_slice(block.get(part).ok_or(Error::Truncated { at })?);
        }
        Ok(out)
    }

    /// Tells the source which bytes are needed next, so it can get them together.
    pub fn prepare(&self, ranges: impl Iterator<Item = Range<u64>>) -> Result<()> {
        let Some(blocks) = &self.blocks else { return Ok(()) };
        let file = self.src.len();
        let mut wanted = HashSet::new();
        for range in ranges.filter(|r| r.end <= file && r.start < r.end && r.end - r.start <= MAX_META) {
            wanted.extend((range.start / BLOCK..range.end.div_ceil(BLOCK)).filter(|n| !blocks.borrow().contains_key(n)));
        }
        let mut wanted: Vec<Range<u64>> = wanted.into_iter().map(|n| n * BLOCK..((n + 1) * BLOCK).min(file)).collect();
        wanted.sort_unstable_by_key(|r| r.start);
        let mut joined: Vec<Range<u64>> = Vec::new();
        for range in wanted {
            match joined.last_mut() {
                Some(last) if range.start <= last.end + GAP => last.end = range.end,
                _ => joined.push(range),
            }
        }
        self.src.prepare(&joined)
    }
}

/// The descriptors of the block at `at` and the place of the next block. Blocks mostly have as many
/// as the one before, so that `count` saves a read.
fn descriptors(src: &dyn Source, at: u64, count: u16) -> Result<(u16, u64, Vec<u8>)> {
    let len = |count: u16| 6 + 12 * usize::from(count);
    let end = at.checked_add(len(count) as u64).ok_or(Error::Truncated { at })?;
    let mut bytes = src.read(at, if end <= src.len() { len(count) } else { 6 })?;
    let mut head = Record(&bytes);
    let (count, next) = (head.u16()?, head.u32()?);
    if bytes.len() < len(count) {
        bytes = src.read(at, len(count))?;
    }
    Ok((count, next.into(), bytes.get(6..len(count)).unwrap_or_default().to_vec()))
}

/// Adds a range, joined to the last one when they touch.
fn add(ranges: &mut Vec<Range<u64>>, more: Range<u64>) {
    match ranges.last_mut() {
        _ if more.is_empty() => {}
        Some(last) if last.end == more.start => last.end = more.end,
        _ => ranges.push(more),
    }
}

/// Where an element is.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place {
    at: u32,
    len: u32,
    /// Whether what is there describes how the element is stored.
    pub special: bool,
}

impl Place {
    pub fn range(&self) -> Range<u64> {
        u64::from(self.at)..u64::from(self.at) + u64::from(self.len)
    }
}

/// The file's list of data descriptors.
#[derive(Debug, Clone, Default)]
pub(super) struct Directory {
    places: HashMap<Id, Place>,
    /// The elements in the order of the list.
    pub order: Vec<Id>,
    /// Where compressed bytes start, in rising order, and how many there are: they mostly follow the
    /// header that names them.
    compressed: Vec<(u32, u32)>,
    /// The tables of chunks, found when the file is opened, so that a read needs only their bytes.
    tables: HashMap<u16, (Vdata, Body)>,
}

impl Directory {
    pub fn read(meta: &Meta<'_>) -> Result<Self> {
        let mut out = Self::default();
        let mut at = FIRST;
        let mut seen = HashSet::new();
        let mut count = 0;
        let len = meta.src.len();
        // The blocks of a sound file don't overlap, so together they are no longer than it.
        let mut listed = 0_u64;
        meta.src.prepare(std::slice::from_ref(&(0..if len <= meta.src.small() { len } else { HEAD })))?;
        let mut guessed = false;
        while at != 0 {
            if !seen.insert(at) {
                return format_error("the file's list of data descriptors goes in a circle");
            }
            if !guessed && !meta.src.holds(&(at..at.saturating_add(6).min(len))) {
                guessed = true;
                super::chain::prefetch(meta.src, FIRST)?;
            }
            let (here, next, list) = descriptors(meta.src, at, count)?;
            count = here;
            listed = listed.saturating_add(list.len() as u64);
            if listed > len {
                return format_error("the blocks of the file's list of data descriptors overlap");
            }
            let mut list = Record(&list);
            for _ in 0..count {
                let (tag, reference) = list.id()?;
                let (at, len) = (list.u32()?, list.u32()?);
                if tag <= NULL {
                    continue;
                }
                let special = tag & 0xc000 == 0x4000;
                let id = (if special { tag & 0x3fff } else { tag }, reference);
                // All ones: made, but never written.
                let written = at != u32::MAX && len != u32::MAX;
                let place = if written { Place { at, len, special } } else { Place { at: 0, len: 0, special: false } };
                if out.places.insert(id, place).is_none() {
                    out.order.push(id);
                }
                if id.0 == COMPRESSED && !special && written {
                    out.compressed.push((at, len));
                }
            }
            at = next;
        }
        // Mostly they are in order already.
        out.compressed.sort_by_key(|c| c.0);
        Ok(out)
    }

    /// How many compressed bytes start at a place, if any do.
    fn compressed_at(&self, at: u64) -> Option<u64> {
        let after = self.compressed.partition_point(|c| u64::from(c.0) <= at);
        let last = self.compressed.get(after.checked_sub(1)?)?;
        (u64::from(last.0) == at).then_some(last.1.into())
    }

    pub fn get(&self, id: Id) -> Option<Place> {
        self.places.get(&id).copied()
    }

    /// The reference numbers of the elements with a tag.
    pub fn of(&self, tag: u16) -> impl Iterator<Item = u16> + '_ {
        self.order.iter().filter(move |id| id.0 == tag).map(|id| id.1)
    }

    /// All of a small element, whatever way it is stored.
    pub fn bytes(&self, meta: &Meta<'_>, id: Id) -> Result<Vec<u8>> {
        let place = self.get(id).ok_or_else(|| Error::Format(format!("the file has no element {} {}", id.0, id.1)))?;
        if !place.special {
            return meta.bytes(place.at.into(), place.len.into());
        }
        self.load(meta, &self.resolve(meta, id)?.in_this_file()?)
    }

    /// All of a small body.
    fn load(&self, meta: &Meta<'_>, body: &Body) -> Result<Vec<u8>> {
        meta.charge(body.len())?;
        body.load(meta.src, body.len() as usize)
    }

    pub fn resolve(&self, meta: &Meta<'_>, id: Id) -> Result<Body> {
        self.resolve_in(meta, id, 0)
    }

    fn resolve_in(&self, meta: &Meta<'_>, id: Id, depth: u32) -> Result<Body> {
        let Some(place) = self.get(id).filter(|p| p.len > 0) else { return Ok(Body::Empty) };
        if !place.special {
            return Ok(Body::Plain(place.range()));
        }
        if depth > MAX_DEPTH {
            return format_error("an element is stored inside itself");
        }
        let bytes = meta.bytes(place.at.into(), place.len.into())?;
        let mut head = Record(&bytes);
        match head.u16()? {
            1 => self.linked(meta, &mut head),
            2 => {
                let len = u64::from(head.u32()?);
                let at = u64::from(head.u32()?);
                let size = head.u32()?;
                Ok(Body::External { name: text(head.take(size as usize)?), range: at..at.saturating_add(len) })
            }
            3 => {
                head.u16()?;
                let len = u64::from(head.u32()?);
                let reference = head.u16()?;
                let coder = coder(&mut head)?;
                let stored = self.resolve_in(meta, (COMPRESSED, reference), depth + 1)?;
                Ok(Body::Compressed { len, coder, stored: Box::new(stored) })
            }
            5 => Ok(Body::Chunked(Box::new(chunked(&mut head)?))),
            kind => Err(Error::Unsupported(format!("an element is stored in a way this reader doesn't know ({kind})"))),
        }
    }

    fn linked(&self, meta: &Meta<'_>, head: &mut Record<'_>) -> Result<Body> {
        let len = u64::from(head.u32()?);
        let step = u64::from(head.u32()?);
        head.u32()?;
        let mut table = head.u16()?;
        let mut blocks: Vec<(u64, Option<Range<u64>>)> = Vec::new();
        let (mut end, mut seen) = (0, HashSet::new());
        while end < len && table != 0 {
            if !seen.insert(table) {
                return format_error("the blocks of an element go in a circle");
            }
            let list = self.get((LINKED, table)).filter(|p| !p.special);
            let list = list.ok_or_else(|| Error::Format("the list of an element's blocks is missing".into()))?;
            let list = meta.bytes(list.at.into(), list.len.into())?;
            let mut list = Record(&list);
            table = list.u16()?;
            while end < len
                && let Ok(block) = list.u16()
            {
                let place = self.get((LINKED, block)).filter(|p| block != 0 && !p.special);
                // The first block is what was there before the element grew.
                let size = if blocks.is_empty() { place.map_or(step, |p| p.len.into()) } else { step };
                if size == 0 && !blocks.is_empty() {
                    return format_error("an element is stored in blocks of no bytes");
                }
                blocks.push((end, place.map(|p| p.range())));
                end = end.saturating_add(size);
            }
        }
        Ok(Body::Linked { len, blocks })
    }

    pub fn vdata(&self, meta: &Meta<'_>, reference: u16) -> Result<Vdata> {
        Vdata::parse(&self.bytes(meta, (VDATA, reference))?, reference)
    }

    /// Finds the records of tables of chunks.
    pub fn find_tables(&mut self, meta: &Meta<'_>, tables: impl Iterator<Item = Vdata>) -> Result<()> {
        for table in tables {
            // One that is damaged is an error for those who read its array.
            match self.resolve(meta, (VDATA_BYTES, table.reference)).and_then(Body::in_this_file) {
                Ok(body) => drop(self.tables.insert(table.reference, (table, body))),
                Err(error @ (Error::Other(_) | Error::Overrun(_))) => return Err(error),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// The bytes that say where the blocks of linked elements are, from their headers.
    pub fn lists(&self, meta: &Meta<'_>) -> Result<Vec<Range<u64>>> {
        let mut out = Vec::new();
        for place in self.order.iter().filter(|id| id.0 != CHUNK).filter_map(|id| self.get(*id)).filter(|p| p.special && p.len == 16) {
            let bytes = meta.bytes(place.at.into(), place.len.into())?;
            // Its kind, three numbers and the reference of the first list.
            if let &[0, 1, .., high, low] = bytes.get(..16).unwrap_or_default() {
                out.extend(self.get((LINKED, u16::from_be_bytes([high, low]))).map(|p| p.range()));
            }
        }
        Ok(out)
    }

    /// Where each chunk of an array is, by its place in the grid of chunks.
    pub fn chunk_table(&self, meta: &Meta<'_>, chunked: &Chunked) -> Result<std::sync::Arc<HashMap<Vec<u64>, Id>>> {
        if let Some(places) = chunked.places.get() {
            return Ok(std::sync::Arc::clone(places));
        }
        let known = self.tables.get(&chunked.table);
        let table = known.map_or_else(|| self.vdata(meta, chunked.table), |(table, _)| Ok(table.clone()))?;
        let rank = chunked.shape.len();
        let [origin, tag, reference] = table.fields.as_slice() else {
            return format_error("the table of an array's chunks isn't one");
        };
        if origin.size != 4 * rank || tag.size != 2 || reference.size != 2 {
            return format_error("the table of an array's chunks isn't one");
        }
        if table.count as usize > self.places.len() {
            return format_error("the table of an array's chunks has more of them than the file");
        }
        if let Some((_, body)) = known {
            let mut ranges = Vec::new();
            body.ranges(0..body.len(), &mut ranges);
            check_ends(meta.src, &ranges)?;
            meta.src.prepare(&ranges)?;
        }
        let bytes = known.map_or_else(|| self.bytes(meta, (VDATA_BYTES, chunked.table)), |(_, body)| self.load(meta, body))?;
        let mut out = HashMap::new();
        for n in 0..u64::from(table.count) {
            let part = |field: &Field| {
                let (start, step) = table.places(field);
                let at = start.saturating_add(step.saturating_mul(n)) as usize;
                let part = bytes.get(at..at.saturating_add(field.size));
                part.ok_or_else(|| Error::Format("the table of an array's chunks ends early".into()))
            };
            let place = part(origin)?.as_chunks().0.iter().map(|b| u32::from_be_bytes(*b).into()).collect();
            out.insert(place, (Record(part(tag)?).u16()?, Record(part(reference)?).u16()?));
        }
        Ok(std::sync::Arc::clone(chunked.places.get_or_init(|| std::sync::Arc::new(out))))
    }

    /// Asks for the headers of chunks that don't have their bytes right after them.
    pub fn prepare_headers(&self, src: &dyn Source, ids: impl Iterator<Item = Id>) -> Result<()> {
        let apart = ids.filter_map(|id| self.get(id)).filter(|p| p.special && self.compressed_at(p.range().end).is_none());
        let ranges: Vec<Range<u64>> = apart.map(|p| p.range()).collect();
        check_ends(src, &ranges)?;
        if ranges.is_empty() { Ok(()) } else { src.prepare(&ranges) }
    }

    /// The file's bytes that hold a chunk, with the header that says how it is compressed.
    pub fn chunk_ranges(&self, meta: &Meta<'_>, id: Id, ranges: &mut Vec<Range<u64>>) -> Result<()> {
        let Some(place) = self.get(id) else { return Ok(()) };
        add(ranges, place.range());
        if place.special {
            let end = place.range().end;
            match self.compressed_at(end) {
                // Reading follows the header itself, so a wrong guess here costs a request.
                Some(more) => add(ranges, end..end.saturating_add(more)),
                None => {
                    let body = self.resolve(meta, id)?.in_this_file()?;
                    body.ranges(0..body.len(), ranges);
                }
            }
        }
        Ok(())
    }
}

fn coder(head: &mut Record<'_>) -> Result<Coder> {
    // How numbers go to the coder: only one way is defined.
    let model = head.u16()?;
    if model != 0 {
        return Ok(Coder::Other(format!("the unknown model {model}")));
    }
    Ok(match head.u16()? {
        0 => Coder::None,
        1 => Coder::Rle,
        2 => {
            let number = head.u32()?;
            let (signed, ones) = (head.u16()? != 0, head.u16()? != 0);
            let (start, count) = (head.u32()?, head.u32()?);
            match Type::of(number) {
                Some(kind) => Coder::NBit(NBit { size: kind.size(), signed, ones, start, count }),
                None => Coder::Other(format!("n-bit, for the unknown type {number}")),
            }
        }
        3 => Coder::Huffman(head.u32()? as usize),
        4 => Coder::Deflate(head.u16()?.into()),
        5 => {
            head.u32()?;
            let (scanline, mask) = (head.u32()?, head.u32()?);
            Coder::Szip(Szip { mask, scanline, bits: head.u8()?, block: head.u8()? })
        }
        6 => Coder::Other("IMCOMP".into()),
        7 => Coder::Other("JPEG".into()),
        n => Coder::Other(format!("the unknown coder {n}")),
    })
}

/// An array stored in chunks of one shape.
#[derive(Debug, Clone)]
pub(super) struct Chunked {
    pub shape: Vec<u64>,
    /// The shape of a chunk.
    pub chunk: Vec<u64>,
    /// Bytes of one value.
    pub size: usize,
    /// The number of values in the array.
    count: u64,
    table: u16,
    /// The value that chunks nobody wrote hold.
    pub fill: Vec<u8>,
    pub coder: Option<Coder>,
    /// Where each chunk is, by its place in the grid of chunks, once a read has looked.
    places: std::sync::OnceLock<std::sync::Arc<HashMap<Vec<u64>, Id>>>,
}

fn chunked(head: &mut Record<'_>) -> Result<Chunked> {
    head.u32()?;
    head.u8()?;
    let flags = head.u32()?;
    let count = u64::from(head.u32()?);
    head.u32()?;
    let size = head.u32()? as usize;
    let table = head.id()?;
    head.id()?;
    let rank = head.u32()?;
    if rank == 0 || rank > 32 || !(1..=MAX_VALUE).contains(&size) || table.0 != VDATA {
        return format_error("an array's chunks are described wrongly");
    }
    let (mut shape, mut chunk) = (Vec::new(), Vec::new());
    for _ in 0..rank {
        head.u32()?;
        shape.push(u64::from(head.u32()?));
        chunk.push(u64::from(head.u32()?));
    }
    if chunk.contains(&0) {
        return format_error("an array has chunks with no values");
    }
    let fill = head.u32()?;
    let fill = head.take(fill as usize)?.to_vec();
    let coder = if flags & 0xff == 3 {
        head.u16()?;
        head.u32()?;
        Some(coder(head)?)
    } else {
        None
    };
    Ok(Chunked { shape, chunk, size, count, table: table.1, fill, coder, places: std::sync::OnceLock::new() })
}

/// How an element's bytes are stored.
#[derive(Debug, Clone)]
pub(super) enum Body {
    /// Nobody wrote it.
    Empty,
    Plain(Range<u64>),
    /// In blocks, each with the place in the element where it starts. Some may be missing.
    Linked {
        len: u64,
        blocks: Vec<(u64, Option<Range<u64>>)>,
    },
    /// In another file: the source that the values are read from is then that one.
    External {
        name: String,
        range: Range<u64>,
    },
    Compressed {
        len: u64,
        coder: Coder,
        stored: Box<Body>,
    },
    Chunked(Box<Chunked>),
}

impl Body {
    /// The other file that the bytes are in.
    pub fn file(&self) -> Option<&str> {
        match self {
            Self::External { name, .. } => Some(name),
            Self::Compressed { stored, .. } => stored.file(),
            _ => None,
        }
    }

    /// Refuses an element this reader can't read, so that a file is refused when it is opened.
    pub fn supported(&self) -> Result<()> {
        let coder = match self {
            Self::Compressed { coder, .. } => Some(coder),
            Self::Chunked(chunked) => chunked.coder.as_ref(),
            _ => None,
        };
        match (coder, self.file()) {
            (Some(Coder::Other(name)), _) => Err(Error::Unsupported(format!("values compressed with {name} can't be read"))),
            (_, Some(name)) => Err(Error::Unsupported(format!("its values are in another file, \"{name}\", which isn't read"))),
            _ => Ok(()),
        }
    }

    /// Refuses an element that is in another file where one can't be.
    pub fn in_this_file(self) -> Result<Self> {
        match self.file() {
            Some(name) => Err(Error::Unsupported(format!("a part of the file's own records is in another file, \"{name}\""))),
            None => Ok(self),
        }
    }

    pub fn len(&self) -> u64 {
        match self {
            Self::Empty => 0,
            Self::Plain(range) | Self::External { range, .. } => range.end - range.start,
            Self::Linked { len, .. } | Self::Compressed { len, .. } => *len,
            Self::Chunked(chunked) => chunked.count.saturating_mul(chunked.size as u64),
        }
    }

    /// The parts of the file that hold `part` of the element, each with its place in the element;
    /// none where a block is missing. For an element stored as it is.
    fn parts(&self, part: Range<u64>, mut each: impl FnMut(u64, u64, Option<u64>)) {
        match self {
            Self::Plain(range) | Self::External { range, .. } => {
                let end = part.end.min(range.end - range.start);
                if part.start < end {
                    each(part.start, end - part.start, Some(range.start + part.start));
                }
            }
            Self::Linked { len, blocks } => {
                let first = blocks.partition_point(|(at, _)| *at <= part.start).saturating_sub(1);
                for (n, (at, block)) in blocks.iter().enumerate().skip(first).take_while(|(_, (at, _))| *at < part.end) {
                    let from = part.start.max(*at);
                    let end = blocks.get(n + 1).map_or(*len, |(next, _)| *next).min(*len).min(part.end);
                    // A block can be shorter than the place it has.
                    let held = block.as_ref().map_or(end, |b| end.min(at.saturating_add(b.end - b.start))).max(from);
                    if from < held {
                        each(from, held - from, block.as_ref().map(|b| b.start + (from - at)));
                    }
                    if held < end {
                        each(held, end - held, None);
                    }
                }
            }
            _ => {}
        }
    }

    /// Adds the bytes of the file behind a part of the element: all of them for one that is
    /// compressed.
    pub fn ranges(&self, part: Range<u64>, out: &mut Vec<Range<u64>>) {
        match self {
            Self::Compressed { stored, .. } => stored.ranges(0..stored.len(), out),
            _ => self.parts(part, |_, len, at| {
                if let Some(at) = at {
                    add(out, at..at.saturating_add(len));
                }
            }),
        }
    }

    /// Fills `out` from byte `at` of an element that isn't compressed. Bytes past its end are left
    /// as they are, and missing blocks are zeros.
    pub fn read_into(&self, src: &dyn Source, at: u64, out: &mut [u8]) -> Result<()> {
        let mut result = Ok(());
        self.parts(at..at.saturating_add(out.len() as u64), |place, len, from| {
            let start = (place - at) as usize;
            if let (Ok(()), Some(out)) = (&result, out.get_mut(start..start + len as usize)) {
                match from {
                    Some(from) => result = src.read_into(from, out),
                    None => out.fill(0),
                }
            }
        });
        result
    }

    /// The first `len` bytes of an element.
    pub fn load(&self, src: &dyn Source, len: usize) -> Result<Vec<u8>> {
        // Checked before memory is asked for.
        self.check(src, len)?;
        let mut out = zeroed(len)?;
        self.load_into(src, &mut out)?;
        Ok(out)
    }

    /// Refuses more bytes than an element has, or can unpack to.
    fn check(&self, src: &dyn Source, len: usize) -> Result<()> {
        if len as u64 > self.len() {
            return format_error("an element is shorter than its values");
        }
        let mut ranges = Vec::new();
        self.ranges(0..len as u64, &mut ranges);
        check_ends(src, &ranges)?;
        if let Self::Compressed { coder: Coder::Deflate(_), stored, .. } = self {
            coders::check_ratio(usize::try_from(stored.len()).unwrap_or(usize::MAX), 1032, len)?;
        }
        Ok(())
    }

    /// Fills `out` with the first bytes of an element.
    pub fn load_into(&self, src: &dyn Source, out: &mut [u8]) -> Result<()> {
        self.check(src, out.len())?;
        let Self::Compressed { len: whole, coder, stored } = self else { return self.read_into(src, 0, out) };
        let len = out.len();
        let size = usize::try_from(stored.len()).unwrap_or(usize::MAX);
        let raw = match stored.as_ref() {
            // Without a copy where the file is in memory.
            Self::Plain(range) => src.read(range.start, size)?,
            stored => stored.load(src, size)?.into(),
        };
        let unpacked = match coder {
            Coder::None => match raw.get(..len) {
                Some(bytes) => {
                    out.copy_from_slice(bytes);
                    return Ok(());
                }
                None => return format_error("an element is shorter than its values"),
            },
            Coder::Deflate(_) => return inflate(&raw, out, len as u64 == *whole),
            Coder::Rle => coders::rle(&raw, len, 3, 1),
            Coder::RasterRle => coders::rle(&raw, len, 0, 0),
            Coder::NBit(coder) => coders::nbit(&raw, len, coder),
            Coder::Huffman(trees) => coders::huffman(&raw, len, *trees),
            Coder::Imcomp(width) => {
                let Some(group) = usize::try_from(*width).ok().and_then(|w| w.checked_mul(4)).filter(|&g| g > 0) else {
                    return format_error("an image's size isn't a multiple of its blocks'");
                };
                if !whole.is_multiple_of(group as u64) {
                    return format_error("an image's size isn't a multiple of its blocks'");
                }
                let decode_len = len.div_ceil(group).saturating_mul(group).min(usize::try_from(*whole).unwrap_or(usize::MAX));
                let mut unpacked = coders::imcomp(&raw, decode_len, *width)?;
                unpacked.truncate(len);
                Ok(unpacked)
            }
            Coder::Szip(coder) => coders::szip(&raw, len, *whole, coder),
            Coder::Other(name) => return Err(Error::Unsupported(format!("values compressed with {name} can't be read"))),
        }?;
        // Each of the coders gives exactly the bytes asked for.
        out.copy_from_slice(&unpacked);
        Ok(())
    }
}

/// Fills `out` with the first bytes of a zlib stream. When `full` is true (`out` covers the whole
/// element), requires the stream and its Adler-32 trailer to complete.
fn inflate(raw: &[u8], out: &mut [u8], full: bool) -> Result<()> {
    use crate::deflate_decompress::Error as E;
    let mut inflater = crate::deflate_decompress::Inflater::zlib();
    let map_err = |e| match e {
        E::Checksum => Error::Format("compressed data doesn't match its checksum".into()),
        _ => Error::Format("compressed data isn't a Deflate stream".into()),
    };
    let (consumed, written) = inflater.read(raw, out, 0).map_err(map_err)?;
    if written != out.len() {
        return format_error("compressed data ends early");
    }
    if full && !inflater.is_done() {
        if let Some(rest) = raw.get(consumed..) {
            let _ = inflater.read(rest, &mut [], 0).map_err(map_err)?;
        }
        if !inflater.is_done() {
            return format_error("compressed data ends early");
        }
    }
    Ok(())
}
