//! Reading a window of an array of numbers, however its element is stored, into pixels laid out as
//! the caller wants them. The chunks it covers are decoded in parallel, each into the pixels
//! themselves where they are next to each other there.

use std::ops::Range;
use std::sync::Mutex;

use super::element::{Body, Chunked, Directory, Id, Meta};
use super::source::{Error, Result, Source, check_ends, format_error};
use crate::block_cache;
use crate::cancel::Cancellation;
use crate::raster::RasterData;
use tiff::decoder::DecodingResult;

/// The most chunk grid positions one read may span, written or not. An HDF4 file holds at most
/// 65,535 written chunks and each spanned position takes roughly 100 bytes to track, so this
/// bounds allocation at the cost of rejecting sparse windows over more than 1,048,576 positions.
pub(super) const MAX_CHUNKS: usize = 1 << 20;
/// The most bytes of per-axis chunk-part lists one read may allocate.
const MAX_PART_LIST_BYTES: usize = 64 << 20;
/// About the bytes read at a time of values that aren't in chunks.
const PIECE: usize = 1 << 20;

/// A number as pixels hold it.
pub(super) trait Number: bytemuck::Pod + Send + Sync {
    /// This number, read as one of the file's byte order.
    fn in_order(self, big: bool) -> Self;
    fn pixels(values: Vec<Self>) -> RasterData;
    fn keep(values: Vec<Self>) -> DecodingResult;
    fn kept(values: &DecodingResult) -> Option<&[Self]>;
}

macro_rules! number {
    ($($t:ty, $v:ident, $x:ident => $swap:expr;)*) => {$(
        impl Number for $t {
            #[inline(always)]
            fn in_order(self, big: bool) -> Self {
                let $x = self;
                if big == cfg!(target_endian = "big") { self } else { $swap }
            }
            fn pixels(values: Vec<Self>) -> RasterData {
                RasterData::$v(values)
            }
            fn keep(values: Vec<Self>) -> DecodingResult {
                DecodingResult::$v(values)
            }
            fn kept(values: &DecodingResult) -> Option<&[Self]> {
                if let DecodingResult::$v(values) = values { Some(values) } else { None }
            }
        }
    )*};
}

number! {
    u8, U8, x => x;
    i8, I8, x => x;
    u16, U16, x => x.swap_bytes();
    i16, I16, x => x.swap_bytes();
    u32, U32, x => x.swap_bytes();
    i32, I32, x => x.swap_bytes();
    u64, U64, x => x.swap_bytes();
    i64, I64, x => x.swap_bytes();
    f32, F32, x => f32::from_bits(x.to_bits().swap_bytes());
    f64, F64, x => f64::from_bits(x.to_bits().swap_bytes());
}

/// An array of numbers in an element, in the order of its dimensions: the last one varies fastest.
#[derive(Debug, Clone)]
pub(super) struct Array {
    pub body: Body,
    /// The colours of an image in chunks are its last dimension, which the chunks themselves don't
    /// have: a value there is all colours of a point.
    pub shape: Vec<usize>,
    /// Bytes of one value, and whether they are big-endian.
    pub size: usize,
    pub big: bool,
    /// The bytes of the values nobody wrote: one, or as many as the last dimension has.
    pub fill: Vec<u8>,
    /// The width and height of an image in chunks that isn't square. HDF4 counts its points along
    /// the rows, and then takes that count apart as if the image were as many rows high as it is
    /// wide. `shape` has the image's own size.
    pub turned: bool,
    /// Whether its first dimension can grow: it then has as many records as the longest dataset with
    /// that dimension, and those past its own end hold the fill value.
    pub grows: bool,
}

/// The values wanted: along each dimension the first one and how many, and how far apart
/// neighbours are in the output. Every value of the output is one of them.
pub(super) struct Wanted<'a> {
    pub start: &'a [usize],
    pub count: &'a [usize],
    pub to: &'a [usize],
}

/// Where decoded chunks are kept for later reads: a handle of the block cache, and the array's
/// number there.
#[derive(Clone, Copy)]
pub(super) struct Cache {
    pub handle: u64,
    pub array: usize,
}

/// The values wanted from one chunk, along one dimension.
#[derive(Debug, Clone, Copy)]
struct Part {
    /// The chunk's place in the grid.
    chunk: usize,
    /// The first value's place in the output and in the chunk.
    to: usize,
    from: usize,
    count: usize,
}

/// Values between neighbours along each dimension of an array stored in order.
pub(super) fn strides(shape: &[usize]) -> Vec<usize> {
    let mut stride = 1_usize;
    let mut out: Vec<usize> = shape
        .iter()
        .rev()
        .map(|&n| {
            let here = stride;
            stride = stride.saturating_mul(n);
            here
        })
        .collect();
    out.reverse();
    out
}

fn product(counts: impl Iterator<Item = usize>) -> usize {
    counts.fold(1, usize::saturating_mul)
}

/// Copies a box of values between two arrays, `counts` along each dimension.
struct Copy<'a> {
    counts: &'a [usize],
    from: &'a [usize],
    to: &'a [usize],
    big: bool,
}

impl Copy<'_> {
    fn run<T: Number>(&self, from: &[T], from_at: usize, to: &mut [T], to_at: usize) {
        self.dimension(0, from, from_at, to, to_at);
    }

    fn dimension<T: Number>(&self, d: usize, from: &[T], from_at: usize, to: &mut [T], to_at: usize) {
        let (Some(&count), Some(&step), Some(&to_step)) = (self.counts.get(d), self.from.get(d), self.to.get(d)) else { return };
        if d + 1 < self.counts.len() {
            for n in 0..count {
                self.dimension(d + 1, from, from_at + n * step, to, to_at + n * to_step);
            }
            return;
        }
        let (from, to) = (from.get(from_at..).unwrap_or_default(), to.get_mut(to_at..).unwrap_or_default());
        if step == 1 && to_step == 1 {
            for (to, from) in to.iter_mut().zip(from).take(count) {
                *to = from.in_order(self.big);
            }
        } else {
            for (to, from) in to.iter_mut().step_by(to_step.max(1)).zip(from.iter().step_by(step.max(1))).take(count) {
                *to = from.in_order(self.big);
            }
        }
    }
}

fn swap<T: Number>(values: &mut [T], big: bool) {
    if size_of::<T>() > 1 && big != cfg!(target_endian = "big") {
        values.iter_mut().for_each(|v| *v = v.in_order(big));
    }
}

fn buffer<T: Number>(len: usize) -> Result<Vec<T>> {
    crate::dataset::fallible::filled(len, T::zeroed(), "HDF4 data").map_err(|e| Error::TooLarge(e.to_string()))
}

/// How an array's values are divided: the chunks of the file, or pieces of what is stored in one.
struct Grid<'a> {
    chunk: Vec<usize>,
    /// Values between neighbours in a chunk.
    inner: Vec<usize>,
    chunked: Option<&'a Chunked>,
}

/// One chunk of a read.
struct Piece {
    parts: Vec<Part>,
    /// The chunk's element; none for a piece of an array that isn't in chunks, or nobody wrote.
    id: Option<Id>,
}

impl Array {
    fn grid(&self) -> Result<Grid<'_>> {
        let chunked = match &self.body {
            Body::Chunked(chunked) => Some(chunked.as_ref()),
            _ => None,
        };
        let chunk = match (chunked, &self.body) {
            (Some(chunked), _) => {
                let mut chunk: Vec<usize> = chunked.chunk.iter().map(|&n| usize::try_from(n).unwrap_or(usize::MAX)).collect();
                let mut size = self.size;
                if let Some(&cell) = self.shape.get(chunk.len()) {
                    chunk.push(cell);
                    size = size.saturating_mul(cell);
                }
                if chunked.size != size || chunk.len() != self.shape.len() {
                    return format_error("an array's chunks don't fit its values");
                }
                chunk
            }
            // It unpacks from the front.
            (None, Body::Compressed { .. }) => self.shape.clone(),
            _ => {
                let mut chunk = self.shape.clone();
                for d in 0..chunk.len() {
                    let len = product(chunk.iter().copied());
                    let most = PIECE / self.size;
                    if len > most
                        && let Some(n) = chunk.get_mut(d)
                    {
                        *n = (most / (len / (*n).max(1)).max(1)).max(1);
                    }
                }
                chunk
            }
        };
        let len = product(chunk.iter().copied());
        if len.checked_mul(self.size).is_none_or(|n| isize::try_from(n).is_err()) {
            return Err(Error::TooLarge(format!("a chunk of an array has {len} values")));
        }
        Ok(Grid { inner: strides(&chunk), chunk, chunked })
    }

    /// The size `(rows, columns)` or more of the chunks along each dimension, for reads to be aligned
    /// to.
    pub fn chunks(&self) -> Option<Vec<usize>> {
        if self.turned {
            return None;
        }
        self.grid().ok().map(|g| g.chunk.iter().zip(&self.shape).map(|(&c, &n)| c.min(n)).collect())
    }

    /// Decoded byte size of one cached block when this array uses the block cache (chunked or
    /// compressed), or `None` for directly addressed uncompressed arrays.
    pub fn cached_block_bytes(&self) -> Option<usize> {
        if !matches!(self.body, Body::Chunked(_) | Body::Compressed { .. }) {
            return None;
        }
        let grid = self.grid().ok()?;
        product(grid.chunk.iter().copied()).checked_mul(self.size)
    }

    /// The value nobody wrote, in places from `first` on.
    fn filled<T: Number>(&self, first: usize, values: &mut [T]) {
        let each = size_of::<T>();
        if self.fill.is_empty() || self.fill.iter().all(|&b| b == 0) {
            values.fill(T::zeroed());
            return;
        }
        let fill: Vec<T> = self.fill.chunks_exact(each).map(|b| bytemuck::pod_read_unaligned(b)).collect();
        for (value, fill) in values.iter_mut().zip(fill.iter().cycle().skip(first % fill.len().max(1))) {
            *value = *fill;
        }
    }

    /// The values wanted, as pixels of type `T`, which is the array's own.
    pub fn read<T: Number>(
        &self,
        directory: &Directory,
        src: &dyn Source,
        wanted: &Wanted<'_>,
        cache: Option<Cache>,
        cancel: Option<&Cancellation>,
    ) -> Result<Vec<T>> {
        let inside =
            wanted.start.iter().zip(wanted.count).zip(&self.shape).all(|((s, c), n)| s.checked_add(*c).is_some_and(|end| end <= *n));
        let rank = self.shape.len();
        if size_of::<T>() != self.size || [wanted.start.len(), wanted.count.len(), wanted.to.len()] != [rank; 3] || !inside {
            return Err(Error::Other(crate::Error::InvalidArgument("the window is outside of the dataset".into())));
        }
        self.body.supported()?;
        // Places in the array are counted in bytes.
        if product(self.shape.iter().copied().chain([self.size])) > isize::MAX as usize {
            return Err(Error::TooLarge("the dataset has more values than can be counted".into()));
        }
        let total = crate::dataset::fallible::len(wanted.count, "HDF4 data").map_err(|e| Error::TooLarge(e.to_string()))?;
        if total == 0 {
            return Ok(Vec::new());
        }
        if self.turned {
            return self.read_turned(directory, src, wanted, total, cache, cancel);
        }
        let grid = self.grid()?;
        let mut total_chunks = 1_usize;
        let mut total_parts = 0_usize;
        let mut axis_counts = Vec::with_capacity(wanted.start.len());
        for ((&start, &count), &chunk) in wanted.start.iter().zip(wanted.count).zip(&grid.chunk) {
            if chunk == 0 {
                return format_error("an array has zero-sized chunks");
            }
            let chunks = (start + count - 1) / chunk - start / chunk + 1;
            total_chunks = total_chunks.saturating_mul(chunks);
            total_parts = total_parts.saturating_add(chunks);
            if total_chunks > MAX_CHUNKS || total_parts.saturating_mul(size_of::<Part>()) > MAX_PART_LIST_BYTES {
                return Err(Error::TooLarge("the window covers too many chunks: read a smaller part".into()));
            }
            axis_counts.push(chunks);
        }
        let mut parts: Vec<Vec<Part>> = Vec::with_capacity(axis_counts.len());
        for (((&start, &count), &chunk), axis_len) in wanted.start.iter().zip(wanted.count).zip(&grid.chunk).zip(axis_counts) {
            let mut list = Vec::new();
            crate::dataset::fallible::reserve(&mut list, axis_len, "HDF4 chunk parts").map_err(|e| Error::TooLarge(e.to_string()))?;
            let mut to = 0;
            while to < count {
                let from = (start + to) % chunk;
                let n = (chunk - from).min(count - to);
                list.push(Part { chunk: (start + to) / chunk, to, from, count: n });
                to += n;
            }
            parts.push(list);
        }
        // The output is cut along the dimension that varies slowest there, where chunks meet.
        let outer = (0..rank).filter(|&d| wanted.count.get(d).is_some_and(|&n| n > 1)).max_by_key(|&d| wanted.to.get(d)).unwrap_or(0);
        let mut slabs = self.pieces(directory, src, &grid, &parts, outer)?;
        if src.fetches() {
            let mut ranges = Vec::new();
            let ids = || slabs.iter().flatten().filter_map(|p| p.id);
            directory.prepare_headers(src, ids())?;
            ids().try_for_each(|id| directory.chunk_ranges(&Meta::exact(src), id, &mut ranges))?;
            if grid.chunked.is_none() {
                for piece in slabs.iter().flatten() {
                    let (at, len) = self.extent(&grid, piece);
                    self.body.ranges(at..at.saturating_add(len as u64), &mut ranges);
                }
            }
            check_ends(src, &ranges)?;
            src.prepare(&ranges)?;
        }
        let mut out = buffer::<T>(total)?;
        let step = wanted.to.get(outer).copied().unwrap_or(1);
        let mut rest = out.as_mut_slice();
        let mut work = Vec::new();
        for (pieces, part) in slabs.drain(..).zip(parts.get(outer).into_iter().flatten()) {
            let len = if slab_is_all(rank, &parts, outer) { rest.len() } else { part.count.saturating_mul(step).min(rest.len()) };
            let (slab, more) = std::mem::take(&mut rest).split_at_mut(len);
            rest = more;
            work.push((slab, pieces));
        }
        let failed: Mutex<Option<(usize, Error)>> = Mutex::new(None);
        let fail = |n: usize, error: Error| {
            let mut failed = failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // The same error however the work was spread.
            if failed.as_ref().is_none_or(|(m, _)| n < *m) {
                *failed = Some((n, error));
            }
        };
        crate::par::for_each_owned_coarse(work, |n, (slab, pieces)| {
            let read = Read { array: self, directory, src, grid: &grid, to: wanted.to, outer, cache, cancel };
            if let Err(error) = read.slab(slab, &pieces) {
                fail(n, error);
            }
        });
        match failed.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
            Some((_, error)) => Err(error),
            None => Ok(out),
        }
    }

    /// The chunks a window covers, for each part of the dimension `outer`.
    fn pieces(
        &self,
        directory: &Directory,
        src: &dyn Source,
        grid: &Grid<'_>,
        parts: &[Vec<Part>],
        outer: usize,
    ) -> Result<Vec<Vec<Piece>>> {
        let table = grid.chunked.map(|c| directory.chunk_table(&Meta::exact(src), c)).transpose()?;
        let axes = grid.chunked.map_or(0, |c| c.chunk.len());
        let mut out = Vec::new();
        for n in 0..parts.get(outer).map_or(0, Vec::len) {
            let mut slab = Vec::new();
            let mut place = vec![0_usize; parts.len()];
            if let Some(p) = place.get_mut(outer) {
                *p = n;
            }
            loop {
                let list: Vec<Part> = parts.iter().zip(&place).filter_map(|(list, &n)| list.get(n).copied()).collect();
                let id = table.as_ref().and_then(|t| t.get(&list.iter().take(axes).map(|p| p.chunk as u64).collect::<Vec<u64>>()));
                let id = id.copied().filter(|&id| directory.get(id).is_some_and(|p| !p.range().is_empty()));
                slab.push(Piece { parts: list, id });
                let mut moved = false;
                for (_, (n, list)) in place.iter_mut().zip(parts).enumerate().rev().filter(|(d, _)| *d != outer) {
                    *n += 1;
                    if *n < list.len() {
                        moved = true;
                        break;
                    }
                    *n = 0;
                }
                if !moved {
                    break;
                }
            }
            out.push(slab);
        }
        Ok(out)
    }

    /// The bytes of the element that a piece of values not in chunks needs.
    fn extent(&self, grid: &Grid<'_>, piece: &Piece) -> (u64, usize) {
        let all = strides(&self.shape);
        let at = |place: fn(&Part) -> usize| -> usize {
            piece
                .parts
                .iter()
                .zip(&all)
                .zip(&grid.chunk)
                .fold(0, |at, ((p, s), c)| at.saturating_add(p.chunk.saturating_mul(*c).saturating_add(place(p)).saturating_mul(*s)))
        };
        let (first, last) = (at(|p| p.from), at(|p| p.from + p.count - 1));
        ((first as u64).saturating_mul(self.size as u64), (last - first + 1).saturating_mul(self.size))
    }

    /// An image whose points are in chunks of an array as many rows high as the image is wide: a few
    /// whole rows of one are, as a count of points, a few whole rows of the other.
    fn read_turned<T: Number>(
        &self,
        directory: &Directory,
        src: &dyn Source,
        wanted: &Wanted<'_>,
        total: usize,
        cache: Option<Cache>,
        cancel: Option<&Cancellation>,
    ) -> Result<Vec<T>> {
        let (&[height, width, ref colours @ ..], &[row, column, ..], &[rows, columns, ..]) =
            (self.shape.as_slice(), wanted.start, wanted.count)
        else {
            return format_error("an image has no rows and columns");
        };
        let first = (row * width + column) / height;
        let last = ((row + rows - 1) * width + column + columns - 1) / height;
        let shape: Vec<usize> = [width, height].iter().chain(colours).copied().collect();
        let count: Vec<usize> = [last - first + 1, height].iter().chain(colours).copied().collect();
        let start: Vec<usize> = std::iter::once(first).chain(std::iter::repeat_n(0, 1 + colours.len())).collect();
        let array = Array { shape, turned: false, ..self.clone() };
        let points = array.read::<T>(directory, src, &Wanted { start: &start, count: &count, to: &strides(&count) }, cache, cancel)?;
        let mut out = buffer::<T>(total)?;
        let from = strides(&self.shape);
        let point = product(colours.iter().copied());
        let at = (row * width + column - first * height) * point + wanted.start.get(2).copied().unwrap_or(0);
        // The values are in this machine's order already.
        let big = cfg!(target_endian = "big");
        Copy { counts: wanted.count, from: &from, to: wanted.to, big }.run(&points, at, &mut out, 0);
        Ok(out)
    }
}

/// Whether the one part of `outer` is the whole output: it may hold a single value of that dimension.
fn slab_is_all(rank: usize, parts: &[Vec<Part>], outer: usize) -> bool {
    rank > 0 && parts.get(outer).is_some_and(|p| p.len() == 1)
}

/// A read in progress.
struct Read<'a> {
    array: &'a Array,
    directory: &'a Directory,
    src: &'a dyn Source,
    grid: &'a Grid<'a>,
    to: &'a [usize],
    outer: usize,
    cache: Option<Cache>,
    cancel: Option<&'a Cancellation>,
}

/// Decoded values of a chunk, the first of them at a place in it, and whether they are still in the
/// file's byte order.
struct Decoded<T> {
    values: Held<T>,
    first: usize,
    raw: bool,
}

enum Held<T> {
    Own(Vec<T>),
    Kept(std::sync::Arc<block_cache::CachedChunk>),
}

impl<T: Number> Held<T> {
    fn get(&self) -> &[T] {
        match self {
            Self::Own(values) => values,
            Self::Kept(chunk) => T::kept(&chunk.samples).unwrap_or_default(),
        }
    }
}

impl Read<'_> {
    /// Fills a part of the output that whole chunks fill along the dimension `outer`.
    fn slab<T: Number>(&self, out: &mut [T], pieces: &[Piece]) -> Result<()> {
        if let [piece] = pieces {
            return self.single(out, piece);
        }
        // More chunks than threads would keep in memory are decoded some at a time.
        let at_once = (4 * crate::par::threads()).max(16);
        for pieces in pieces.chunks(at_once) {
            let decoded = crate::par::map_range_coarse(pieces.len(), |n| pieces.get(n).map(|piece| self.decode::<T>(piece)));
            for (piece, decoded) in pieces.iter().zip(decoded.into_iter().flatten()) {
                self.place(out, piece, &decoded?);
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        Ok(self.cancel.map_or(Ok(()), Cancellation::check)?)
    }

    /// Fills a part of the output from one chunk: without a copy when its values are in order there.
    fn single<T: Number>(&self, out: &mut [T], piece: &Piece) -> Result<()> {
        let mut next = 1;
        let mut in_order = true;
        for ((part, inner), to) in piece.parts.iter().zip(&self.grid.inner).zip(self.to).rev() {
            in_order &= part.count == 1 || (*inner == next && *to == next);
            next *= part.count;
        }
        if !in_order
            || next != out.len()
            || self.kept::<T>(piece).is_some()
            || (self.first(piece) > 0 && self.packed())
            || self.is_part(piece)
        {
            let decoded = self.decode(piece)?;
            self.place(out, piece, &decoded);
            return Ok(());
        }
        self.check()?;
        if self.load(piece, out)? {
            swap(out, self.array.big);
        }
        Ok(())
    }

    /// Whether the values have to be unpacked from the first one on.
    fn packed(&self) -> bool {
        self.grid.chunked.is_some() || matches!(self.array.body, Body::Compressed { .. })
    }

    /// Whether a compressed chunk has more rows than are wanted, so that keeping it can save a later
    /// read from unpacking it again.
    fn is_part(&self, piece: &Piece) -> bool {
        self.cache.is_some()
            && self.packed()
            && piece.parts.iter().zip(&self.grid.chunk).zip(&self.array.shape).any(|((p, &c), &n)| {
                let end = c.min(n - p.chunk * c);
                p.from > 0 || p.from + p.count < end
            })
    }

    /// The place in its chunk of the first value wanted, and the one after the last.
    fn first(&self, piece: &Piece) -> usize {
        piece.parts.iter().zip(&self.grid.inner).map(|(p, s)| p.from * s).sum()
    }

    fn end(&self, piece: &Piece) -> usize {
        1 + piece.parts.iter().zip(&self.grid.inner).map(|(p, s)| (p.from + p.count - 1) * s).sum::<usize>()
    }

    /// Fills `out` with the values of a chunk from its first one on, or for a piece of values that
    /// aren't packed from the first one wanted, and says if they are in the file's byte order.
    fn load<T: Number>(&self, piece: &Piece, out: &mut [T]) -> Result<bool> {
        let array = self.array;
        let bytes: &mut [u8] = bytemuck::cast_slice_mut(out);
        match (&array.body, piece.id) {
            (Body::Chunked(_), Some(id)) => {
                self.directory.resolve(&Meta::exact(self.src), id)?.in_this_file()?.load_into(self.src, bytes)?;
            }
            (Body::Chunked(_), _) => array.filled(0, out),
            (body @ Body::Compressed { .. }, _) => body.load_into(self.src, bytes)?,
            (body, _) => {
                let (at, len) = array.extent(self.grid, piece);
                debug_assert_eq!(len, bytes.len());
                // Past the end of an element that nobody wrote, or that can still grow, there is only the
                // fill value. Any other that ends early is damaged.
                if at.saturating_add(len as u64) > body.len() {
                    if !array.grows && !matches!(body, Body::Empty) {
                        return format_error("an element is shorter than its values");
                    }
                    array.filled(usize::try_from(at).unwrap_or_default() / array.size.max(1), out);
                }
                let bytes: &mut [u8] = bytemuck::cast_slice_mut(out);
                let mut ranges: Vec<Range<u64>> = Vec::new();
                body.ranges(at..at.saturating_add(len as u64), &mut ranges);
                check_ends(self.src, &ranges)?;
                body.read_into(self.src, at, bytes)?;
            }
        }
        Ok(true)
    }

    /// The chunk's place in the cache.
    fn key(&self, piece: &Piece) -> Option<(Cache, u32)> {
        let cache = self.cache.filter(|_| self.packed())?;
        let mut n = 0_usize;
        for ((part, chunk), len) in piece.parts.iter().zip(&self.grid.chunk).zip(&self.array.shape) {
            n = n.checked_mul(len.div_ceil(*chunk))?.checked_add(part.chunk)?;
        }
        Some((cache, u32::try_from(n).ok()?))
    }

    /// The chunk's values in the cache, if they are all that is wanted.
    fn kept<T: Number>(&self, piece: &Piece) -> Option<Held<T>> {
        let (cache, chunk) = self.key(piece)?;
        let kept = block_cache::get(cache.handle, cache.array, chunk)?;
        (T::kept(&kept.samples)?.len() >= self.end(piece)).then_some(Held::Kept(kept))
    }

    fn decode<T: Number>(&self, piece: &Piece) -> Result<Decoded<T>> {
        self.check()?;
        if let Some(values) = self.kept(piece) {
            return Ok(Decoded { values, first: 0, raw: false });
        }
        let whole = product(self.grid.chunk.iter().copied());
        let key = self.key(piece).filter(|_| self.is_part(piece));
        let (first, len) = if self.packed() {
            // Up to the last value wanted; all of them when a later read turns out to need more.
            let again = key.is_some_and(|(cache, chunk)| block_cache::contains(cache.handle, cache.array, chunk));
            (0, if again { whole } else { self.end(piece) })
        } else {
            (self.first(piece), self.end(piece) - self.first(piece))
        };
        let mut values = buffer::<T>(len)?;
        self.load(piece, &mut values)?;
        if let Some((cache, chunk)) = key {
            swap(&mut values, self.array.big);
            // The buffer goes to the cache, and comes back from it unless there is no room.
            let samples = T::keep(values);
            let kept = block_cache::insert_kept(cache.handle, cache.array, chunk, samples, (len, 1));
            return Ok(Decoded { values: Held::Kept(kept), first, raw: false });
        }
        Ok(Decoded { values: Held::Own(values), first, raw: true })
    }

    /// Copies the values wanted from a chunk to their places.
    fn place<T: Number>(&self, out: &mut [T], piece: &Piece, decoded: &Decoded<T>) {
        let counts: Vec<usize> = piece.parts.iter().map(|p| p.count).collect();
        let to = piece.parts.iter().zip(self.to).enumerate();
        let to = to.map(|(d, (p, s))| if d == self.outer { 0 } else { p.to * s }).sum();
        let big = if decoded.raw { self.array.big } else { cfg!(target_endian = "big") };
        let copy = Copy { counts: &counts, from: &self.grid.inner, to: self.to, big };
        copy.run(decoded.values.get(), self.first(piece) - decoded.first, out, to);
    }
}
