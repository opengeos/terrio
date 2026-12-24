//! The buffers of the decoded tiles of a file just closed, for the next one of the same kind.
//!
//! Closing a file drops its tiles from the block cache. The allocator gives their memory back to the
//! system, and the tiles of a file opened right after fault each page in again: a fifth to a
//! quarter of the time of reading 4096 x 4096 Float32 or JPEG files window by window, one after
//! another. A program that does so gets the buffers back: [`SpareTiles`] holds them between two files, for
//! [`KEEP`] at most, less a few, and only once a file closed was followed within that time by one that decodes tiles of
//! the same type and size. Together with the chunks in the block cache, they take no more than it may
//! hold. Not beside the tiles of another open file: programs that read several at once would hold more.
//!
//! A read that keeps no tile, of a whole image, hands the tiles it has copied to its next ones the same way
//! ([`SpareTiles::reuse`]), a few at a time, and drops them at its end.

use std::mem::Discriminant;
use std::time::{Duration, Instant};
use tiff::decoder::DecodingResult;

/// How long the buffers are held after one was last released or used: longer than closing a file and
/// opening the next takes.
pub(crate) const KEEP: Duration = Duration::from_millis(50);

/// The smallest tiles held: the allocator keeps smaller ones to itself more often than not, and
/// they are many.
const MIN_BYTES: usize = 128 << 10;

/// What makes a buffer fit a tile: its samples' type and its size in bytes.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Kind(Discriminant<DecodingResult>, usize);

impl Kind {
    /// The kind of `tile`, `None` for one that is not held.
    pub(crate) fn of(tile: &DecodingResult) -> Option<Self> {
        // The bytes allocated: a buffer longer than its samples fits no tile.
        let mut bytes = crate::block_cache::samples_bytes(tile);
        if bytes != tile_len(tile) {
            bytes = 0;
        }
        Self::new(tile, bytes)
    }

    /// The kind of tiles of `bytes` bytes of the samples of `like`.
    pub(crate) fn new(like: &DecodingResult, bytes: usize) -> Option<Self> {
        (bytes >= MIN_BYTES).then(|| Self(std::mem::discriminant(like), bytes))
    }
}

/// The bytes of a tile's samples.
fn tile_len(tile: &DecodingResult) -> usize {
    use DecodingResult as R;
    match tile {
        R::U8(v) => size_of_val(&v[..]),
        R::I8(v) => size_of_val(&v[..]),
        R::U16(v) => size_of_val(&v[..]),
        R::I16(v) => size_of_val(&v[..]),
        R::F16(v) => size_of_val(&v[..]),
        R::U32(v) => size_of_val(&v[..]),
        R::I32(v) => size_of_val(&v[..]),
        R::F32(v) => size_of_val(&v[..]),
        R::U64(v) => size_of_val(&v[..]),
        R::I64(v) => size_of_val(&v[..]),
        R::F64(v) => size_of_val(&v[..]),
    }
}

/// See the [module](self).
pub(crate) struct SpareTiles {
    tiles: Vec<DecodingResult>,
    /// The kind of the tiles released last, and when one was last released or handed out.
    last: Option<(Kind, Instant)>,
    /// Whether tiles of that kind were asked for in the [`KEEP`] after they were released.
    followed: bool,
    /// Whether they are the tiles of a read that goes on.
    reused: bool,
}

impl SpareTiles {
    pub(crate) const fn new() -> Self {
        Self { tiles: Vec::new(), last: None, followed: false, reused: false }
    }

    /// When the buffers held are to be dropped.
    pub(crate) fn until(&self) -> Option<Instant> {
        self.last.filter(|_| !self.tiles.is_empty()).map(|(_, at)| at + KEEP)
    }

    /// A buffer for a tile of `kind`, with the samples of an earlier tile. The buffers to drop, when
    /// they are of another kind or were held for long enough, are put in `dropped`, for the caller to
    /// drop once it holds no lock. So are `less` of them at a file's first tile, among them those that make
    /// room for the buffers its decoder allocates itself, when the tile is `copied` to the one handed out.
    pub(crate) fn take(
        &mut self,
        kind: Kind,
        less: usize,
        copied: bool,
        now: Instant,
        dropped: &mut Vec<DecodingResult>,
    ) -> Option<DecodingResult> {
        if copied && self.reused {
            // Its decoder gets the memory of the tile dropped before, without a copy.
            return None;
        }
        match self.last {
            Some((last, at)) if last == kind => {
                if now > at + KEEP {
                    // A tile in the middle of a read, or the first of one long after.
                    dropped.append(&mut self.tiles);
                    return None;
                }
                if !std::mem::replace(&mut self.followed, true) {
                    dropped.extend(self.tiles.drain(..less.min(self.tiles.len())));
                }
                let tile = self.tiles.pop();
                if tile.is_some() {
                    self.last = Some((kind, now));
                }
                tile
            }
            _ => {
                dropped.append(&mut self.tiles);
                None
            }
        }
    }

    /// Takes the `tiles` of a file that is closed, those of the kind of the largest, up to `room` bytes, when
    /// the last file closed was followed by one of that kind, less the number that `hold` gives, if any. The
    /// others are left in `tiles`, with those held until now.
    pub(crate) fn release(&mut self, tiles: &mut Vec<DecodingResult>, room: u64, hold: Option<usize>, now: Instant) {
        let mut held = std::mem::take(&mut self.tiles);
        let Some(kind) = tiles.iter().filter_map(Kind::of).max_by_key(|kind| kind.1) else {
            tiles.append(&mut held);
            return;
        };
        if let Some(less) = hold
            && self.followed
            && self.last.is_some_and(|(last, _)| last == kind)
        {
            let there = tiles.iter().filter(|t| Kind::of(t) == Some(kind)).count();
            let most = usize::try_from(room / kind.1 as u64).unwrap_or(usize::MAX).min(there.saturating_sub(less));
            self.tiles = tiles.extract_if(.., |t| Kind::of(t) == Some(kind)).take(most).collect();
        }
        tiles.append(&mut held);
        self.last = Some((kind, now));
        self.followed = false;
        self.reused = false;
    }

    /// Takes a `tile` that a read has copied, for its next one, and gives back the buffers to drop: `tile`
    /// itself when `most` are held or it is of no kind that is.
    pub(crate) fn reuse(&mut self, tile: DecodingResult, most: usize, now: Instant) -> Vec<DecodingResult> {
        let Some(kind) = Kind::of(&tile) else { return vec![tile] };
        let mut dropped = Vec::new();
        if self.last.is_none_or(|(last, _)| last != kind) {
            dropped.append(&mut self.tiles);
        }
        self.last = Some((kind, now));
        self.reused = true;
        if self.tiles.len() < most {
            self.tiles.push(tile);
        } else {
            dropped.push(tile);
        }
        dropped
    }

    /// Takes the buffers held, whatever their age.
    pub(crate) fn clear(&mut self) -> Vec<DecodingResult> {
        self.reused = false;
        std::mem::take(&mut self.tiles)
    }
}

/// When memory was last given back, and how long that took.
#[cfg(not(target_family = "wasm"))]
static GIVEN_BACK: std::sync::Mutex<Option<(Instant, Duration)>> = std::sync::Mutex::new(None);

/// Whether to give memory back now: not soon after a time that took long, as it does in a program whose
/// heaps hold many free blocks, so that it takes no more than a twentieth of its time.
#[cfg(not(target_family = "wasm"))]
fn is_due(last: Option<(Instant, Duration)>, now: Instant) -> bool {
    last.is_none_or(|(at, took)| took < Duration::from_millis(5) || now.saturating_duration_since(at) > took * 20)
}

/// Gives the memory of dropped tiles back to the system: each thread's arena keeps that of the tiles it
/// allocated, where other threads' tiles do not go.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn give_back_freed_memory() {
    let start = Instant::now();
    // Another thread does.
    let Ok(mut last) = GIVEN_BACK.try_lock() else { return };
    if is_due(*last, start) {
        crate::ops::zonal::release_freed_memory();
        let end = Instant::now();
        *last = Some((end, end - start));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiles(n: usize, samples: usize) -> Vec<DecodingResult> {
        (0..n).map(|_| DecodingResult::U16(vec![7; samples])).collect()
    }

    fn kind(samples: usize) -> Kind {
        Kind::of(&DecodingResult::U16(vec![0; samples])).unwrap()
    }

    const SIZE: usize = 1 << 17;
    const ROOM: u64 = 64 << 20;

    /// Buffers are held once a file closed was followed at once by one of the same kind.
    #[test]
    fn held_only_between_files_of_a_kind_read_one_after_another() {
        let (mut spares, now, mut dropped) = (SpareTiles::new(), Instant::now(), Vec::new());
        // The first file closed: nothing says that another follows.
        let mut first = tiles(3, SIZE);
        spares.release(&mut first, ROOM, Some(0), now);
        assert_eq!((first.len(), spares.until()), (3, None));
        assert!(spares.take(kind(SIZE), 0, false, now, &mut dropped).is_none());
        // One did: the tiles of the next are held, and handed out.
        let mut second = tiles(3, SIZE);
        spares.release(&mut second, ROOM, Some(0), now);
        assert_eq!((second.len(), spares.until()), (0, Some(now + KEEP)));
        assert!(matches!(spares.take(kind(SIZE), 0, false, now, &mut dropped), Some(DecodingResult::U16(v)) if v.len() == SIZE));
        // From the last one used on: reading a file takes longer.
        let later = now + KEEP * 3 / 4;
        assert!(spares.take(kind(SIZE), 0, false, later, &mut dropped).is_some());
        assert_eq!(spares.until(), Some(later + KEEP));
        // A tile of another size, or of another type, drops them.
        assert!(spares.take(kind(SIZE * 2), 0, false, now, &mut dropped).is_none());
        assert_eq!((dropped.len(), spares.until()), (1, None));
        // The last file closed was followed; one that is not ends it.
        spares.release(&mut tiles(3, SIZE), ROOM, Some(0), now);
        assert!(spares.until().is_some());
        let mut last = tiles(2, SIZE);
        spares.release(&mut last, ROOM, Some(0), now);
        assert_eq!((last.len(), spares.until()), (5, None));
    }

    /// The first tile of a file whose decoder allocates its own has some dropped.
    #[test]
    fn fewer_held_for_tiles_that_are_copied() {
        let (now, mut dropped) = (Instant::now(), Vec::new());
        let mut spares = SpareTiles { tiles: tiles(5, SIZE), last: Some((kind(SIZE), now)), followed: false, reused: false };
        assert!(spares.take(kind(SIZE), 2, true, now, &mut dropped).is_some());
        assert!(spares.take(kind(SIZE), 2, true, now, &mut dropped).is_some());
        assert_eq!((dropped.len(), spares.tiles.len()), (2, 1));
    }

    /// The tiles of a read go to its next ones.
    #[test]
    fn reused_within_a_read() {
        let (now, mut dropped) = (Instant::now(), Vec::new());
        // As many as asked for, and none to copy to.
        let mut spares = SpareTiles::new();
        for (dropped, tile) in [0, 0, 1].into_iter().zip(tiles(3, SIZE)) {
            assert_eq!(spares.reuse(tile, 2, now).len(), dropped);
        }
        assert!(spares.take(kind(SIZE), 1, true, now, &mut dropped).is_none());
        assert!(spares.take(kind(SIZE), 0, false, now, &mut dropped).is_some());
        assert_eq!((dropped.len(), spares.tiles.len()), (0, 1));
        // One of another size takes their place, and a small one is not held.
        assert_eq!(spares.reuse(tiles(1, 2 * SIZE).remove(0), 2, now).len(), 1);
        assert_eq!(spares.reuse(tiles(1, 64).remove(0), 2, now).len(), 1);
        assert_eq!(spares.clear().len(), 1);
    }

    /// No longer than [`KEEP`], within the room there is, and not without a thread to drop them.
    #[test]
    fn held_within_bounds() {
        let (now, late) = (Instant::now(), Instant::now() + KEEP * 2);
        let followed = |last: Instant| SpareTiles { tiles: Vec::new(), last: Some((kind(SIZE), last)), followed: true, reused: false };
        let mut dropped = Vec::new();
        let mut spares = followed(now);
        spares.release(&mut tiles(3, SIZE), ROOM, Some(0), now);
        assert!(spares.take(kind(SIZE), 0, false, late, &mut dropped).is_none());
        assert_eq!((dropped.len(), spares.followed), (3, false));
        for (room, hold, left) in [(5 * SIZE as u64, true, 1), (0, true, 3), (ROOM, false, 3)] {
            let (mut spares, mut closed) = (followed(now), tiles(3, SIZE));
            spares.release(&mut closed, room, hold.then_some(0), now);
            assert_eq!((closed.len(), spares.tiles.len()), (left, 3 - left));
        }
        // Small tiles are not held.
        assert!(Kind::of(&DecodingResult::U8(vec![0; MIN_BYTES - 1])).is_none());
    }

    #[test]
    fn some_left_out_of_those_held() {
        let now = Instant::now();
        for (less, held) in [(0, 3), (2, 1), (3, 0), (9, 0)] {
            let mut spares = SpareTiles { tiles: Vec::new(), last: Some((kind(SIZE), now)), followed: true, reused: false };
            let mut closed = tiles(3, SIZE);
            spares.release(&mut closed, ROOM, Some(less), now);
            assert_eq!((spares.tiles.len(), closed.len()), (held, 3 - held));
        }
    }

    #[test]
    fn memory_is_given_back_a_twentieth_of_the_time_at_most() {
        let (now, ms) = (Instant::now(), Duration::from_millis);
        assert!(is_due(None, now));
        assert!(is_due(Some((now, ms(1))), now + ms(1)));
        assert!(!is_due(Some((now, ms(10))), now + ms(150)));
        assert!(is_due(Some((now, ms(10))), now + ms(201)));
    }
}
