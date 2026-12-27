//! HDF4's own ways to compress an element: run lengths, skipping Huffman and n-bit.

use super::source::{Error, Result, format_error, zeroed};

/// How a compressed element's bytes were made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Coder {
    None,
    Rle,
    /// The run lengths of raster images from before the other coders.
    RasterRle,
    /// Each number keeps only some of its bits.
    NBit(NBit),
    /// Skipping Huffman, with as many trees as a number has bytes.
    Huffman(usize),
    Deflate(u32),
    Szip(Szip),
    /// Two colours for each block of 4 by 4 points, of an image as wide as this.
    Imcomp(u64),
    /// One this reader doesn't undo.
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NBit {
    /// Bytes of a number.
    pub size: usize,
    /// Whether the bits above repeat the highest one kept, or else are all as `ones` says.
    pub signed: bool,
    pub ones: bool,
    /// The highest bit kept, counted from the lowest, and how many there are.
    pub start: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Szip {
    pub mask: u32,
    pub scanline: u32,
    pub bits: u8,
    pub block: u8,
}

fn early<T>() -> Result<T> {
    format_error("compressed data ends early")
}

/// Refuses a length that `raw` bytes can't unpack to, before memory is asked for it.
pub(super) fn check_ratio(raw: usize, times: usize, len: usize) -> Result<()> {
    if raw.saturating_mul(times) < len {
        return format_error(format!("{raw} compressed bytes are too few for {len}"));
    }
    Ok(())
}

/// The first `len` of the `whole` bytes that szip packed. In front are a byte that is 1 for values
/// left as they are, and the length of the rest.
pub(super) fn szip(raw: &[u8], len: usize, whole: u64, coder: &Szip) -> Result<Vec<u8>> {
    /// The mask's bit for the layout read here, which only an early release left unset.
    const KNOWN_LAYOUT: u32 = 0x1_0000;
    let Some((&[plain, a, b, c, d], rest)) = raw.split_first_chunk() else { return early() };
    let Some(rest) = rest.get(..u32::from_be_bytes([a, b, c, d]) as usize) else { return early() };
    if plain != 0 {
        return rest.get(..len).map_or_else(early, |bytes| Ok(bytes.to_vec()));
    }
    if coder.mask & KNOWN_LAYOUT == 0 {
        return Err(Error::Unsupported("values that an early release of HDF4 compressed with szip can't be read".into()));
    }
    let limit = usize::try_from(whole).unwrap_or(usize::MAX);
    let client = [coder.mask & 0xff, coder.block.into(), coder.bits.into(), coder.scanline];
    // The smallest coded block is a few bits, but runs of zeros can be longer than the data.
    check_ratio(rest.len(), 1 << 16, limit)?;
    let mut out = super::szip::decode(&client, rest, limit)?;
    if out.len() < len {
        return early();
    }
    out.truncate(len);
    Ok(out)
}

/// An image from its blocks, in rows: a bit for each point that is set for the first of the two
/// colours after them.
pub(super) fn imcomp(raw: &[u8], len: usize, width: u64) -> Result<Vec<u8>> {
    check_ratio(raw.len(), 4, len)?;
    let width = usize::try_from(width).unwrap_or(usize::MAX);
    if width == 0 || !width.is_multiple_of(4) || !len.is_multiple_of(width.saturating_mul(4)) {
        return format_error("an image's size isn't a multiple of its blocks'");
    }
    let mut out = zeroed(len)?;
    let blocks = raw.as_chunks::<4>().0.chunks(width / 4);
    for (rows, blocks) in out.chunks_exact_mut(4 * width).zip(blocks) {
        for (y, row) in rows.chunks_exact_mut(width).enumerate() {
            for (points, &[high, low, first, second]) in row.as_chunks_mut::<4>().0.iter_mut().zip(blocks) {
                let bits = u16::from_be_bytes([high, low]) << (4 * y);
                for (x, point) in points.iter_mut().enumerate() {
                    *point = if bits << x & 0x8000 != 0 { first } else { second };
                }
            }
        }
    }
    Ok(out)
}

/// The first `len` bytes of a run-length stream. A first byte of 128 and up stands for that many
/// less 128, and `repeats` more, of the next one; a smaller one for that many bytes, and
/// `plain` more, as they are.
pub(super) fn rle(raw: &[u8], len: usize, repeats: usize, plain: usize) -> Result<Vec<u8>> {
    check_ratio(raw.len(), 65, len)?;
    let mut out = zeroed(len)?;
    let (mut from, mut at) = (0, 0);
    while at < len {
        let Some(&head) = raw.get(from) else { return early() };
        from += 1;
        let count = usize::from(head & 127) + if head > 127 { repeats } else { plain };
        let end = (at + count).min(len);
        let Some(to) = out.get_mut(at..end) else { return early() };
        if head > 127 {
            let Some(&value) = raw.get(from) else { return early() };
            to.fill(value);
            from += 1;
        } else {
            let Some(bytes) = raw.get(from..from + to.len()) else { return early() };
            to.copy_from_slice(bytes);
            from += count;
        }
        at = end;
    }
    Ok(out)
}

/// The first `len` bytes of numbers that kept only some bits.
pub(super) fn nbit(raw: &[u8], len: usize, coder: &NBit) -> Result<Vec<u8>> {
    let bits = coder.size as u32 * 8;
    if !(1..=8).contains(&coder.size) || coder.count == 0 || coder.start >= bits || coder.count > coder.start + 1 {
        return format_error("n-bit data keeps bits its numbers don't have");
    }
    check_ratio(raw.len(), bits as usize, len)?;
    let mut out = zeroed(len)?;
    let low = coder.start + 1 - coder.count;
    let kept = u64::MAX >> (64 - coder.count);
    let above = u64::MAX.checked_shl(coder.start + 1).unwrap_or(0);
    let below = (1_u64 << low) - 1;
    let (mut held, mut have, mut from) = (0_u128, 0_u32, raw.iter());
    for to in out.chunks_mut(coder.size) {
        while have < coder.count {
            let Some(&byte) = from.next() else { return early() };
            held = held << 8 | u128::from(byte);
            have += 8;
        }
        have -= coder.count;
        let value = (held >> have) as u64 & kept;
        let high = if coder.signed { value >> (coder.count - 1) == 1 } else { coder.ones };
        let whole = value << low | if high { above } else { 0 } | if coder.ones { below } else { 0 };
        for (to, from) in to.iter_mut().zip(whole.to_be_bytes().into_iter().skip(8 - coder.size)) {
            *to = from;
        }
    }
    Ok(out)
}

/// Where the leaves of a [`Splay`] tree start: one for each byte.
const LEAVES: usize = 256;

/// A tree of prefix codes that moves the bytes it meets toward the root, from D. W. Jones,
/// "Application of splay trees to data compression", Communications of the ACM 31(8), 1988.
struct Splay {
    left: [u16; 2 * LEAVES],
    right: [u16; 2 * LEAVES],
    up: [u16; 2 * LEAVES],
}

impl Splay {
    /// The tree HDF4 starts with: node 0 is the root, with itself and a balanced tree from node 1
    /// below it, so that every byte's first code is a 1 and then its bits.
    fn new() -> Self {
        let mut tree = Self { left: [0; 2 * LEAVES], right: [0; 2 * LEAVES], up: [0; 2 * LEAVES] };
        for (n, up) in tree.up.iter_mut().enumerate() {
            *up = n as u16 / 2;
        }
        for (n, (left, right)) in tree.left.iter_mut().zip(&mut tree.right).enumerate().take(LEAVES) {
            (*left, *right) = (2 * n as u16, 2 * n as u16 + 1);
        }
        tree
    }

    /// Follows bits from the root to a leaf, then halves the length of the way there.
    fn next(&mut self, mut bit: impl FnMut() -> Option<bool>) -> Option<u8> {
        let mut at = 0_u16;
        while usize::from(at) < LEAVES {
            let side = if bit()? { &self.right } else { &self.left };
            at = *side.get(usize::from(at))?;
        }
        let byte = usize::from(at) - LEAVES;
        while at != 0 {
            let parent = *self.up.get(usize::from(at))?;
            if parent == 0 {
                break;
            }
            // Changes places with the parent's sibling.
            let above = *self.up.get(usize::from(parent))?;
            let (left, right) = (self.left.get_mut(usize::from(above))?, self.right.get_mut(usize::from(above))?);
            let other = std::mem::replace(if *left == parent { right } else { left }, at);
            let (left, right) = (self.left.get_mut(usize::from(parent))?, self.right.get_mut(usize::from(parent))?);
            *(if *left == at { left } else { right }) = other;
            *self.up.get_mut(usize::from(at))? = above;
            *self.up.get_mut(usize::from(other))? = parent;
            at = above;
        }
        u8::try_from(byte).ok()
    }
}

/// The first `len` bytes of a skipping Huffman stream: byte n uses tree n modulo `trees`.
pub(super) fn huffman(raw: &[u8], len: usize, trees: usize) -> Result<Vec<u8>> {
    if !(1..=64).contains(&trees) {
        return format_error(format!("skipping Huffman data with {trees} trees"));
    }
    check_ratio(raw.len(), 8, len)?;
    let mut out = zeroed(len)?;
    let mut trees: Vec<Splay> = (0..trees).map(|_| Splay::new()).collect();
    let mut bits = raw.iter().flat_map(|&byte| (0..8).rev().map(move |n| byte >> n & 1 == 1));
    for row in out.chunks_mut(trees.len()) {
        for (to, tree) in row.iter_mut().zip(&mut trees) {
            let Some(byte) = tree.next(|| bits.next()) else { return early() };
            *to = byte;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_of_two_colours() {
        // As HDF4 4.2.16 stores the first of an image's blocks, twice.
        let raw = [0x13, 0xdf, 0, 1, 0x13, 0xdf, 0, 1];
        let rows = [[1, 1, 1, 0], [1, 1, 0, 0], [0, 0, 1, 0], [0, 0, 0, 0]];
        assert_eq!(imcomp(&raw, 32, 8).unwrap(), rows.map(|r| [r, r]).as_flattened().as_flattened());
        assert_eq!(imcomp(&raw, 32, 4).unwrap(), [rows, rows].as_flattened().as_flattened());
        assert!(imcomp(&raw, 32, 5).is_err() && imcomp(&raw, 48, 4).is_err() && imcomp(&raw, 32, 0).is_err());
    }

    #[test]
    fn szip_that_is_cut_short_or_of_an_early_release() {
        let coder = Szip { mask: 0x1_0020, scanline: 8, bits: 8, block: 8 };
        assert_eq!(szip(&[1, 0, 0, 0, 3, 7, 8, 9], 3, 3, &coder).unwrap(), [7, 8, 9]);
        assert!(matches!(szip(&[1, 0, 0, 0, 4, 7, 8, 9], 3, 3, &coder), Err(Error::Format(_))));
        assert!(matches!(szip(&[1, 0, 0], 3, 3, &coder), Err(Error::Format(_))));
        let early = Szip { mask: 0x20, ..coder };
        assert!(matches!(szip(&[0, 0, 0, 0, 1, 0], 3, 3, &early), Err(Error::Unsupported(_))));
    }
}
