// Written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/gtiff/
// No code is translated from these sources.

//! GDAL's internal TIFF masks: 1-bit transparency mask images (`NewSubfileType` 4,
//! `PhotometricInterpretation` 4) holding a per-dataset validity mask, for the full-resolution
//! image and, with `NewSubfileType` 5, for overviews. The tiff crate does not decode them; terrio
//! reads their chunks itself.

use crate::{Error, Result, block_cache};
use std::io::{Read, Seek, SeekFrom};
use tiff::decoder::DecodingResult;

/// A mask image of a TIFF file. Not `Clone`: reads borrow it rather than copy its chunk tables.
#[derive(Debug)]
pub(crate) struct MaskImage {
    pub width: usize,
    pub height: usize,
    /// Whether the mask is of an overview (`NewSubfileType` 5).
    pub overview: bool,
    tiled: bool,
    /// The tile size, or the width and rows per strip.
    block: (usize, usize),
    compression: u16,
    /// Whether bits fill bytes from the least significant one (`FillOrder` 2).
    lsb_first: bool,
    offsets: Vec<u64>,
    counts: Vec<u64>,
    /// This image's packed mask chunks have a separate identity from the pixel data.
    cache_handle: u64,
}

impl Drop for MaskImage {
    fn drop(&mut self) {
        block_cache::remove_handle(self.cache_handle);
    }
}

/// The integer values of the tags of one IFD, and the offset of the next.
type Ifd = (Vec<(u16, Vec<u64>)>, u64);

fn read_ifd<R: Read + Seek>(f: &mut R, offset: u64, big: bool, le: bool) -> std::io::Result<Option<Ifd>> {
    let u16_at = |b: &[u8]| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) };
    let u32_at = |b: &[u8]| {
        let a = [b[0], b[1], b[2], b[3]];
        if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
    };
    let u64_at = |b: &[u8]| {
        let a: [u8; 8] = b[..8].try_into().unwrap_or_default();
        if le { u64::from_le_bytes(a) } else { u64::from_be_bytes(a) }
    };
    f.seek(SeekFrom::Start(offset))?;
    let count = if big {
        let mut b = [0u8; 8];
        f.read_exact(&mut b)?;
        u64_at(&b)
    } else {
        let mut b = [0u8; 2];
        f.read_exact(&mut b)?;
        u16_at(&b) as u64
    };
    let entry_len = if big { 20 } else { 12 };
    let kept = count.min(4096) as usize;
    let mut entries = vec![0u8; kept * entry_len];
    f.read_exact(&mut entries)?;
    // Decode a bounded prefix, but the chain pointer follows the entire IFD table.
    let remaining = (count - kept as u64)
        .checked_mul(entry_len as u64)
        .and_then(|bytes| i64::try_from(bytes).ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "TIFF IFD table is too large"))?;
    if remaining != 0 {
        f.seek(SeekFrom::Current(remaining))?;
    }
    let mut next = [0u8; 8];
    let next = if big {
        f.read_exact(&mut next)?;
        u64_at(&next)
    } else {
        f.read_exact(&mut next[..4])?;
        u32_at(&next) as u64
    };
    let mut tags = Vec::new();
    for e in entries.chunks(entry_len) {
        let tag = u16_at(&e[0..2]);
        if !matches!(tag, 254 | 256 | 257 | 258 | 259 | 262 | 266 | 273 | 277 | 278 | 279 | 322 | 323 | 324 | 325) {
            continue;
        }
        let typ = u16_at(&e[2..4]);
        let size = match typ {
            3 => 2,
            4 => 4,
            16 => 8,
            _ => continue,
        };
        let (n, inline, inline_len) = if big { (u64_at(&e[4..12]), &e[12..20], 8) } else { (u32_at(&e[4..8]) as u64, &e[8..12], 4) };
        let len = usize::try_from(n)
            .ok()
            .and_then(|n| n.checked_mul(size))
            .filter(|len| *len <= 1 << 28)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "TIFF tag length is too large"))?;
        let data = if len <= inline_len {
            inline[..len].to_vec()
        } else {
            let off = if big { u64_at(inline) } else { u32_at(inline) as u64 };
            let pos = f.stream_position()?;
            f.seek(SeekFrom::Start(off))?;
            let mut d = vec![0u8; len];
            f.read_exact(&mut d)?;
            f.seek(SeekFrom::Start(pos))?;
            d
        };
        let values = data
            .chunks(size)
            .map(|c| match size {
                2 => u16_at(c) as u64,
                4 => u32_at(c) as u64,
                _ => u64_at(c),
            })
            .collect();
        tags.push((tag, values));
    }
    Ok(Some((tags, next)))
}

/// The mask images of a TIFF stream, in file order. Rewinds nothing: the caller seeks as needed.
pub(crate) fn find_masks<R: Read + Seek>(f: &mut R) -> Result<Vec<MaskImage>> {
    let mut out = Vec::new();
    let mut h = [0u8; 16];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut h[..8])?;
    let le = &h[..2] == b"II";
    let version = if le { u16::from_le_bytes([h[2], h[3]]) } else { u16::from_be_bytes([h[2], h[3]]) };
    let big = version == 43;
    let first = if big {
        f.read_exact(&mut h[8..16])?;
        let a: [u8; 8] = h[8..16].try_into().unwrap_or_default();
        if le { u64::from_le_bytes(a) } else { u64::from_be_bytes(a) }
    } else {
        let a = [h[4], h[5], h[6], h[7]];
        (if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }) as u64
    };
    let mut seen = Vec::new();
    let mut offset = first;
    while offset != 0 && seen.len() < 1024 && !seen.contains(&offset) {
        seen.push(offset);
        let Some((tags, next)) = read_ifd(f, offset, big, le)? else { break };
        offset = next;
        let get = |t: u16| tags.iter().find(|(k, _)| *k == t).map(|(_, v)| v.as_slice());
        let first = |t: u16| get(t).and_then(|v| v.first().copied());
        let subfile = first(254).unwrap_or(0);
        if subfile & 4 == 0 || first(262) != Some(4) || first(258).unwrap_or(1) != 1 || first(277).unwrap_or(1) != 1 {
            continue;
        }
        let (Some(width), Some(height)) = (first(256), first(257)) else { continue };
        let (width, height) = (width as usize, height as usize);
        let tiled = get(324).is_some();
        let block = if tiled {
            (first(322).unwrap_or(0) as usize, first(323).unwrap_or(0) as usize)
        } else {
            (width, (first(278).unwrap_or(height as u64) as usize).clamp(1, height.max(1)))
        };
        let (offsets, counts) = if tiled { (get(324), get(325)) } else { (get(273), get(279)) };
        let (Some(offsets), Some(counts)) = (offsets, counts) else { continue };
        if block.0 == 0 || block.1 == 0 {
            continue;
        }
        out.push(MaskImage {
            width,
            height,
            overview: subfile & 1 == 1,
            tiled,
            block,
            compression: first(259).unwrap_or(1) as u16,
            lsb_first: first(266) == Some(2),
            offsets: offsets.to_vec(),
            counts: counts.to_vec(),
            cache_handle: block_cache::new_handle(),
        });
    }
    Ok(out)
}

impl MaskImage {
    /// The number of chunks a window `(x, y, width, height)` of this mask image reads.
    pub(crate) fn chunk_count(&self, (x, y, w, h): (usize, usize, usize, usize)) -> usize {
        let (bw, bh) = self.block;
        let rows = (y + h).div_ceil(bh) - y / bh;
        let cols = (x + w).div_ceil(bw) - x / bw;
        if self.tiled { rows.saturating_mul(cols) } else { rows }
    }

    /// The byte ranges `(offset, length)` of the uncached chunks of a window
    /// `(x, y, width, height)`, for a caller that fetches them ahead of the read.
    pub(crate) fn chunk_ranges(&self, (x, y, w, h): (usize, usize, usize, usize)) -> Vec<(u64, u64)> {
        let (bw, bh) = self.block;
        let across = self.width.div_ceil(bw);
        let mut out = Vec::new();
        for by in y / bh..(y + h).div_ceil(bh) {
            for bx in x / bw..(x + w).div_ceil(bw) {
                let idx = if self.tiled { by.saturating_mul(across).saturating_add(bx) } else { by };
                let (Some(&offset), Some(&count)) = (self.offsets.get(idx), self.counts.get(idx)) else { continue };
                if count > 0 && !block_cache::contains(self.cache_handle, 0, idx as u32) {
                    out.push((offset, count));
                }
            }
        }
        out
    }
}

/// Decompresses a chunk into at most `size` bytes, the chunk's decoded size: a stream that would
/// expand further is cut there, however far it would go.
fn decompress(raw: Vec<u8>, compression: u16, size: usize) -> Result<Vec<u8>> {
    Ok(match compression {
        1 => raw,
        5 => {
            let mut out = crate::dataset::fallible::filled_now(size, 0u8, "a TIFF mask chunk")?;
            let mut dec = weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
            let (mut consumed, mut written) = (0, 0);
            while written < size {
                let r = dec.decode_bytes(&raw[consumed..], &mut out[written..]);
                consumed += r.consumed_in;
                written += r.consumed_out;
                match r.status.map_err(|e| Error::InvalidData(format!("mask LZW: {e}")))? {
                    weezl::LzwStatus::Done => break,
                    weezl::LzwStatus::NoProgress if r.consumed_in == 0 && r.consumed_out == 0 => break,
                    _ => {}
                }
            }
            out.truncate(written);
            out
        }
        8 | 32946 => {
            let mut out = Vec::new();
            flate2::read::ZlibDecoder::new(&raw[..]).take(size as u64).read_to_end(&mut out)?;
            out
        }
        32773 => {
            let mut out = Vec::new();
            let mut i = 0;
            while i < raw.len() && out.len() < size {
                let n = raw[i] as i8;
                i += 1;
                if n >= 0 {
                    let end = (i + n as usize + 1).min(raw.len());
                    out.extend_from_slice(&raw[i..end]);
                    i = end;
                } else if n != -128 && i < raw.len() {
                    out.extend(std::iter::repeat_n(raw[i], (1 - n as i32) as usize));
                    i += 1;
                }
            }
            out.truncate(size);
            out
        }
        c => return Err(Error::Unsupported(format!("TIFF masks compressed with method {c} are not supported"))),
    })
}

/// Each packed byte expands to eight GDAL mask values in TIFF FillOrder.
const fn expanded_bytes(lsb_first: bool) -> [[u8; 8]; 256] {
    let mut table = [[0; 8]; 256];
    let mut byte = 0;
    while byte < table.len() {
        let mut pixel = 0;
        while pixel < 8 {
            let bit = if lsb_first { pixel } else { 7 - pixel };
            table[byte][pixel] = if byte & (1 << bit) == 0 { 0 } else { 255 };
            pixel += 1;
        }
        byte += 1;
    }
    table
}

static MSB_FIRST: [[u8; 8]; 256] = expanded_bytes(false);
static LSB_FIRST: [[u8; 8]; 256] = expanded_bytes(true);

/// Unpacks a segment of a packed row, leaving any missing pixels at zero.
fn unpack_row(bits: &[u8], start: usize, mut dst: &mut [u8], table: &[[u8; 8]; 256]) {
    let mut bytes = bits.get(start / 8..).unwrap_or_default().iter();
    let first_bit = start % 8;
    if first_bit != 0 {
        let Some(&byte) = bytes.next() else { return };
        let n = dst.len().min(8 - first_bit);
        let (head, rest) = dst.split_at_mut(n);
        head.copy_from_slice(&table[byte as usize][first_bit..first_bit + n]);
        dst = rest;
    }
    let (groups, tail) = dst.as_chunks_mut::<8>();
    for (group, &byte) in groups.iter_mut().zip(&mut bytes) {
        *group = table[byte as usize];
    }
    if let Some(&byte) = bytes.next() {
        tail.copy_from_slice(&table[byte as usize][..tail.len()]);
    }
}

/// Reads a window `(x, y, width, height)` of a mask image: 255 for valid pixels, 0 for invalid
/// ones, row by row. A chunk decoding to more than `limit` bytes
/// ([`crate::TiffReadLimits::chunk_bytes`]) is refused before it is read; a chunk's stored bytes
/// are read as the file holds them, never allocated from the byte count the header declares.
pub(crate) fn read_mask<R: Read + Seek>(f: &mut R, m: &MaskImage, window: (usize, usize, usize, usize), limit: usize) -> Result<Vec<u8>> {
    let (x, y, w, h) = window;
    let (bw, bh) = m.block;
    let across = m.width.div_ceil(bw);
    let row_bytes = bw.div_ceil(8);
    let size = crate::dataset::fallible::len(&[row_bytes, bh], "a TIFF mask chunk")?;
    if size > limit {
        return Err(Error::DecodedLimitExceeded { resource: crate::cog::TIFF_CHUNK_RESOURCE, limit });
    }
    let what = "the mask";
    let mut out = crate::dataset::fallible::filled(crate::dataset::fallible::len(&[w, h], what)?, 0u8, what)?;
    let caching = block_cache::max_bytes() != 0;
    // Whole multi-chunk reads can reuse a warm cache. Only window and single-chunk reads fill it.
    // Keep the decompressed chunk packed to limit cache cost and expand only the window's pixels.
    let keep = caching && !(window == (0, 0, m.width, m.height) && m.chunk_count(window) > 1);
    let table = if m.lsb_first { &LSB_FIRST } else { &MSB_FIRST };
    for by in y / bh..(y + h).div_ceil(bh) {
        for bx in x / bw..(x + w).div_ceil(bw) {
            let idx = if m.tiled { by.saturating_mul(across).saturating_add(bx) } else { by };
            let (Some(&off), Some(&count)) = (m.offsets.get(idx), m.counts.get(idx)) else { continue };
            if count == 0 {
                continue;
            }
            let (x0, y0) = (bx * bw, by * bh);
            let left = x0.max(x);
            let right = x0.saturating_add(bw).min(x + w).min(m.width);
            let mut place = |bits: &[u8]| {
                for r in y0.max(y)..y0.saturating_add(bh).min(y + h).min(m.height) {
                    let line = (r - y0) * row_bytes;
                    let row = bits.get(line..).unwrap_or_default();
                    let to = (r - y) * w + (left - x);
                    unpack_row(row, left - x0, &mut out[to..to + (right - left)], table);
                }
            };
            // The chunk tables are capped at 256 MiB per tag, so a valid index fits in u32.
            if caching
                && let Some(chunk) = block_cache::get(m.cache_handle, 0, idx as u32)
                && let DecodingResult::U8(bits) = &chunk.samples
            {
                place(bits);
                continue;
            }
            f.seek(SeekFrom::Start(off))?;
            // The buffer grows as bytes arrive: a corrupt byte count allocates no more than the
            // file holds, and a chunk the file does not hold whole is an error, as before.
            let mut raw = Vec::new();
            (&mut *f).take(count).read_to_end(&mut raw)?;
            if (raw.len() as u64) < count {
                return Err(Error::InvalidData(format!("TIFF mask chunk {idx}: {} bytes, {count} expected", raw.len())));
            }
            let bits = decompress(raw, m.compression, size)?;
            place(&bits);
            if keep {
                block_cache::insert(m.cache_handle, 0, idx as u32, DecodingResult::U8(bits), (bw, bh));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Missing mask metadata and failed reads are distinct: an unreadable table cannot
    /// turn the mask into an all-valid band (GDAL 3.13.3 reference behavior).
    #[test]
    fn mask_discovery_propagates_table_read_errors() {
        let tags = [(254u16, 4u32), (256, 16), (257, 32), (258, 1), (262, 4), (273, 122), (277, 1), (278, 16), (279, 130)];
        let mut bytes = b"II\x2a\0\x08\0\0\0".to_vec();
        bytes.extend_from_slice(&(tags.len() as u16).to_le_bytes());
        for (tag, value) in tags {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&4u16.to_le_bytes());
            bytes.extend_from_slice(&(if matches!(tag, 273 | 279) { 2u32 } else { 1 }).to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(bytes.len(), 122);
        for value in [138u32, 170, 32, 32] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.resize(202, 255);
        struct Reader {
            bytes: std::io::Cursor<Vec<u8>>,
            fail_at: Option<u64>,
        }
        impl Read for Reader {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                if self.fail_at == Some(self.bytes.position()) {
                    return Err(std::io::Error::other("mask table unavailable"));
                }
                self.bytes.read(output)
            }
        }
        impl Seek for Reader {
            fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
                self.bytes.seek(position)
            }
        }
        let mut reader = Reader { bytes: std::io::Cursor::new(bytes), fail_at: Some(122) };
        let error = find_masks(&mut reader).unwrap_err();
        assert!(error.to_string().contains("mask table unavailable"), "{error}");
        reader.fail_at = None;
        let masks = find_masks(&mut reader).unwrap();
        assert_eq!(masks.len(), 1);
        assert_eq!(masks[0].offsets, [138, 170]);
    }

    /// A dangling IFD chain is malformed input, not evidence that no dataset mask exists.
    #[test]
    fn mask_discovery_rejects_dangling_ifd_chain() {
        let mut bytes = b"II\x2a\0\x08\0\0\0".to_vec();
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&1000u32.to_le_bytes());
        let error = find_masks(&mut std::io::Cursor::new(bytes)).unwrap_err();
        assert!(matches!(error, Error::Io(ref e) if e.kind() == std::io::ErrorKind::UnexpectedEof), "{error}");
    }

    /// A valid large IFD keeps its actual chain pointer after the bounded decoded prefix.
    #[test]
    fn mask_discovery_skips_unparsed_ifd_entries() {
        let _serial = block_cache::tests::cache_test_guard(64 << 20);
        let count = 5009usize;
        let mask_ifd = 8 + 2 + 12 * count + 4;
        let pixels = mask_ifd + 2 + 12 * 9 + 4;
        let mut tags = vec![(256u16, 1u32), (257, 1), (258, 8), (259, 1), (262, 1), (273, pixels as u32), (277, 1), (278, 1), (279, 1)];
        tags.extend((50000..55000).map(|tag| (tag, 0)));
        let mut bytes = b"II\x2a\0\x08\0\0\0".to_vec();
        let mut ifd = |tags: &[(u16, u32)], next: u32| {
            bytes.extend_from_slice(&(tags.len() as u16).to_le_bytes());
            for (tag, value) in tags {
                bytes.extend_from_slice(&tag.to_le_bytes());
                bytes.extend_from_slice(&4u16.to_le_bytes());
                bytes.extend_from_slice(&1u32.to_le_bytes());
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(&next.to_le_bytes());
        };
        ifd(&tags, mask_ifd as u32);
        ifd(&[(254, 4), (256, 1), (257, 1), (258, 1), (262, 4), (273, pixels as u32 + 1), (277, 1), (278, 1), (279, 1)], 0);
        bytes.extend_from_slice(&[99, 128]);
        let mut decoder = tiff::decoder::Decoder::new(std::io::Cursor::new(bytes.clone())).unwrap();
        assert!(matches!(decoder.read_image().unwrap(), tiff::decoder::DecodingResult::U8(values) if values == [99]));
        let masks = find_masks(&mut std::io::Cursor::new(bytes.clone())).unwrap();
        assert_eq!(masks.len(), 1);
        assert_eq!(masks[0].offsets, [pixels as u64 + 1]);
        let mut raster = crate::LazyRaster::from_tiff_bytes(bytes).unwrap().unwrap();
        assert!(raster.has_mask());
        assert_eq!(raster.read_mask(crate::Window::new(0, 0, 1, 1), None).unwrap(), Some(vec![255]));
    }

    /// Unrepresentable and oversized tag lengths cannot silently hide later mask directories.
    #[test]
    fn mask_discovery_rejects_oversized_tag_lengths() {
        for count in [u64::MAX, (1 << 28) + 1] {
            let mut bytes = b"II\x2b\0\x08\0\0\0".to_vec();
            bytes.extend_from_slice(&16u64.to_le_bytes());
            bytes.extend_from_slice(&1u64.to_le_bytes());
            bytes.extend_from_slice(&324u16.to_le_bytes());
            bytes.extend_from_slice(&16u16.to_le_bytes());
            bytes.extend_from_slice(&count.to_le_bytes());
            bytes.extend_from_slice(&0u64.to_le_bytes());
            bytes.extend_from_slice(&0u64.to_le_bytes());
            let error = find_masks(&mut std::io::Cursor::new(bytes)).unwrap_err();
            assert!(matches!(error, Error::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidData), "{error}");
        }
    }

    fn mask(block: (usize, usize), compression: u16, count: u64) -> MaskImage {
        let (width, height) = block;
        MaskImage {
            width,
            height,
            overview: false,
            tiled: true,
            block,
            compression,
            lsb_first: false,
            offsets: vec![0],
            counts: vec![count],
            cache_handle: block_cache::new_handle(),
        }
    }

    /// Distinct chunks and mask images never share values, and dropping one mask purges its chunks.
    #[test]
    fn mask_windows_keep_only_their_own_decoded_chunks() {
        let _serial = block_cache::tests::cache_test_guard(64 << 20);
        let mut mask_image = mask((16, 16), 1, 32);
        mask_image.width = 32;
        mask_image.offsets.push(32);
        mask_image.counts.push(32);
        let other_image = mask((16, 16), 1, 32);
        let handle = mask_image.cache_handle;
        let window = (5, 7, 8, 2);
        let want = [255, 0, 0, 255, 0, 0, 0, 255].repeat(2);
        let mut stored = std::io::Cursor::new([0x8c; 32]);
        let mut unavailable = std::io::Cursor::new([]);
        assert_eq!(mask_image.chunk_ranges(window), [(0, 32)]);
        assert!(matches!(read_mask(&mut unavailable, &mask_image, window, 32), Err(Error::InvalidData(_))));
        assert_eq!(mask_image.chunk_ranges(window), [(0, 32)]);
        assert_eq!(read_mask(&mut stored, &mask_image, window, 32).unwrap(), want);
        assert_eq!(read_mask(&mut unavailable, &mask_image, window, 32).unwrap(), want);
        assert!(mask_image.chunk_ranges(window).is_empty());
        assert_eq!(mask_image.chunk_ranges((16, 7, 8, 2)), [(32, 32)]);
        assert!(matches!(read_mask(&mut unavailable, &mask_image, window, 31), Err(Error::DecodedLimitExceeded { limit: 31, .. })));
        assert_eq!(read_mask(&mut std::io::Cursor::new([0; 32]), &other_image, window, 32).unwrap(), [0; 16]);
        assert!(block_cache::contains(handle, 0, 0));
        drop(mask_image);
        assert!(!block_cache::contains(handle, 0, 0));
        assert!(block_cache::contains(other_image.cache_handle, 0, 0));
    }

    /// Cache-disabled and over-budget reads still succeed, and new chunks evict the oldest ones.
    #[test]
    fn mask_cache_limits_and_eviction() {
        let _serial = block_cache::tests::cache_test_guard(0);
        let mut m = mask((16, 16), 1, 32);
        m.width = 32;
        m.offsets.push(32);
        m.counts.push(32);
        let left = (3, 2, 2, 2);
        let right = (19, 2, 2, 2);
        let mut stored = std::io::Cursor::new([0xff; 64]);
        let mut unavailable = std::io::Cursor::new([]);
        for max in [0, 32] {
            block_cache::set_max_bytes(max);
            assert_eq!(read_mask(&mut stored, &m, left, 32).unwrap(), [255; 4]);
            assert!(read_mask(&mut unavailable, &m, left, 32).is_err());
        }
        // 32 packed data bytes and the cache entry fit once. Two chunks would need 192 bytes.
        block_cache::set_max_bytes(128);
        assert_eq!(read_mask(&mut stored, &m, left, 32).unwrap(), [255; 4]);
        assert_eq!(read_mask(&mut unavailable, &m, left, 32).unwrap(), [255; 4]);
        assert_eq!(read_mask(&mut stored, &m, right, 32).unwrap(), [255; 4]);
        assert!(read_mask(&mut unavailable, &m, left, 32).is_err());
        assert_eq!(read_mask(&mut unavailable, &m, right, 32).unwrap(), [255; 4]);
        block_cache::set_max_bytes(0);
        assert!(read_mask(&mut unavailable, &m, right, 32).is_err());
    }

    #[test]
    fn whole_mask_reads_reuse_but_do_not_retain_chunks() {
        let _serial = block_cache::tests::cache_test_guard(64 << 20);
        let mut m = mask((16, 16), 1, 32);
        // Partial right and bottom tiles, with different values in every column of tiles.
        m.width = 17;
        m.height = 17;
        m.offsets = vec![0, 32, 64, 96];
        m.counts = vec![32; 4];
        let mut bytes = [0_u8; 128];
        bytes[32..64].fill(0xff);
        bytes[64..96].fill(0xff);
        let mut stored = std::io::Cursor::new(bytes);
        let full = (0, 0, 17, 17);
        let mut want = [0; 17 * 17];
        for r in 0..16 {
            want[r * 17 + 16] = 255;
        }
        want[16 * 17..17 * 17 - 1].fill(255);
        assert_eq!(read_mask(&mut stored, &m, full, 32).unwrap(), want);
        assert_eq!(m.chunk_ranges(full), [(0, 32), (32, 32), (64, 32), (96, 32)]);
        let edge = (15, 15, 2, 2);
        assert_eq!(read_mask(&mut stored, &m, edge, 32).unwrap(), [0, 255, 255, 0]);
        assert!(m.chunk_ranges(full).is_empty());
        assert_eq!(read_mask(&mut std::io::Cursor::new([]), &m, full, 32).unwrap(), want);
    }

    /// Short decoded rows retain invalid pixels beyond the available bytes, for either FillOrder.
    #[test]
    fn unaligned_mask_windows_cross_partial_strips_in_both_bit_orders() {
        let _serial = block_cache::tests::cache_test_guard(64 << 20);
        for lsb_first in [false, true] {
            let mut m = mask((13, 2), 1, 4);
            m.height = 3;
            m.tiled = false;
            m.offsets.push(4);
            m.counts.push(1); // Last strip has one row with only its first byte stored.
            m.lsb_first = lsb_first;
            let bytes = [0xb6_u8, 0x5f, 0x49, 0xa7, 0xcc].map(|b| if lsb_first { b.reverse_bits() } else { b });
            let expected = [
                1, 0, 1, 1, 0, 0, 1, 0, 1, 1, // First row.
                0, 1, 0, 0, 1, 1, 0, 1, 0, 0, // Second row.
                0, 1, 1, 0, 0, 0, 0, 0, 0, 0, // Short row.
            ]
            .map(|bit| bit * 255);
            let window = (3, 0, 10, 3);
            assert_eq!(read_mask(&mut std::io::Cursor::new(bytes), &m, window, 4).unwrap(), expected);
            assert_eq!(read_mask(&mut std::io::Cursor::new([]), &m, window, 4).unwrap(), expected);
        }
    }

    /// Mask chunks decompress no further than their decoded size, however far their streams
    /// would expand: 64 MiB of set bits in Deflate, LZW and PackBits for a chunk of 8 bytes.
    #[test]
    fn mask_chunks_inflate_no_further_than_the_chunk() {
        let _serial = block_cache::tests::cache_test_guard(64 << 20);
        use std::io::Write;
        let bits = vec![0xFF_u8; 64 << 20];
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&bits).unwrap();
        let deflate = z.finish().unwrap();
        let lzw = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).encode(&bits).unwrap();
        // PackBits: 0xFF repeated 128 times per two bytes.
        let packbits = [0x81_u8, 0xFF].repeat(bits.len() / 128);
        for (compression, stream) in [(8, &deflate), (5, &lzw), (32773, &packbits)] {
            assert_eq!(decompress(stream.clone(), compression, 8).unwrap(), vec![0xFF; 8], "compression {compression}");
        }
        let mut f = std::io::Cursor::new(deflate.clone());
        assert_eq!(read_mask(&mut f, &mask((8, 8), 8, deflate.len() as u64), (0, 0, 8, 8), 1 << 20).unwrap(), vec![255; 64]);
    }

    /// A chunk's byte count is read as far as the file goes, never allocated as declared (2^50
    /// bytes, which no allocator holds); a chunk decoding to more than the limit is refused.
    #[test]
    fn mask_chunks_are_bounded_by_the_file_and_the_limit() {
        let _serial = block_cache::tests::cache_test_guard(64 << 20);
        let mut f = std::io::Cursor::new(vec![0xFF_u8; 64]);
        let e = read_mask(&mut f, &mask((8, 8), 1, 1 << 50), (0, 0, 8, 8), 1 << 20).unwrap_err();
        assert!(e.to_string().contains("64 bytes"), "{e}");
        // 2^20 x 2^20 bits (128 GiB) under a limit of 1 MiB.
        let e = read_mask(&mut f, &mask((1 << 20, 1 << 20), 1, 8), (0, 0, 1, 1), 1 << 20).unwrap_err();
        assert!(matches!(e, Error::DecodedLimitExceeded { limit, .. } if limit == 1 << 20), "{e}");
    }
}
