//! The buffers of the tiles that a read has copied to its output, for the next ones it decodes.
//!
//! A read that keeps no tile, of a whole image, drops each once it is placed: its memory goes back to the
//! arena of the thread that allocated it, or to the system, and the next tile faults its pages in again.
//! [`SpareTiles`] hands the buffers on instead, a few at a time, until the read ends.
//!
//! They are not held from one file to the next: tiles that live on between those of other files split the
//! free memory of the allocator's arenas, which then grow. After 60 files of 4096 x 4096 Float32 read by
//! windows, that took 10 MB.

use std::mem::Discriminant;
use std::time::{Duration, Instant};
use tiff::decoder::DecodingResult;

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
    /// All of one kind.
    tiles: Vec<DecodingResult>,
}

impl SpareTiles {
    pub(crate) const fn new() -> Self {
        Self { tiles: Vec::new() }
    }

    /// A buffer for a tile of `kind`, with the samples of an earlier tile.
    pub(crate) fn take(&mut self, kind: Kind) -> Option<DecodingResult> {
        self.tiles.pop_if(|tile| Kind::of(tile) == Some(kind))
    }

    /// Takes a `tile` that a read has copied, for its next one, and gives back the buffers to drop, once the
    /// caller holds no lock: `tile` itself when `most` are held or it is of no kind that is, and those of
    /// another kind.
    pub(crate) fn reuse(&mut self, tile: DecodingResult, most: usize) -> Vec<DecodingResult> {
        let Some(kind) = Kind::of(&tile) else { return vec![tile] };
        let mut dropped = Vec::new();
        if self.tiles.first().is_some_and(|held| Kind::of(held) != Some(kind)) {
            dropped.append(&mut self.tiles);
        }
        if self.tiles.len() < most {
            self.tiles.push(tile);
        } else {
            dropped.push(tile);
        }
        dropped
    }

    /// Takes the buffers held.
    pub(crate) fn clear(&mut self) -> Vec<DecodingResult> {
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

    /// The tiles of a read go to its next ones of their kind, as many as asked for.
    #[test]
    fn handed_on_within_a_read() {
        let mut spares = SpareTiles::new();
        for (dropped, tile) in [0, 0, 1].into_iter().zip(tiles(3, SIZE)) {
            assert_eq!(spares.reuse(tile, 2).len(), dropped);
        }
        assert!(spares.take(kind(SIZE * 2)).is_none());
        assert!(matches!(spares.take(kind(SIZE)), Some(DecodingResult::U16(v)) if v.len() == SIZE));
        assert_eq!(spares.tiles.len(), 1);
        // One of another size takes their place, and a small one is not held.
        assert_eq!(spares.reuse(tiles(1, 2 * SIZE).remove(0), 2).len(), 1);
        assert_eq!(spares.reuse(tiles(1, 64).remove(0), 2).len(), 1);
        assert_eq!((spares.clear().len(), spares.tiles.len()), (1, 0));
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
