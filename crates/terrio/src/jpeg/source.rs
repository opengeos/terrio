//! The bytes a lazy decoder reads: a file bound at open time, shared bytes or a slice, and a
//! buffered marker scanner over them.

use super::*;

/// Backing store for a lazy JPEG reader: an open file cursor bound at open time or shared
/// in-memory bytes.
#[derive(Clone)]
pub(crate) enum JpegSource {
    File(crate::geotiff::FileCursor),
    Bytes(Arc<Vec<u8>>),
}

impl JpegSource {
    pub(super) fn open(&self) -> Result<SourceHandle<'static>> {
        match self {
            Self::File(cursor) => Ok(SourceHandle::File(cursor.clone())),
            Self::Bytes(b) => Ok(SourceHandle::Bytes(Arc::clone(b))),
        }
    }
}

pub(super) enum SourceHandle<'a> {
    File(crate::geotiff::FileCursor),
    Bytes(Arc<Vec<u8>>),
    Slice(&'a [u8]),
}

pub(super) fn read_slice_at(b: &[u8], offset: u64, dst: &mut [u8]) -> usize {
    let start = (offset as usize).min(b.len());
    let avail = b.len() - start;
    let n = dst.len().min(avail);
    dst[..n].copy_from_slice(&b[start..start + n]);
    n
}

/// Reads from `reader` into `dst` until `dst` is full or EOF is reached, retrying `Interrupted`.
pub(super) fn read_all_or_eof(reader: &mut impl Read, dst: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < dst.len() {
        match reader.read(&mut dst[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

impl SourceHandle<'_> {
    pub(super) fn read_at(&mut self, offset: u64, dst: &mut [u8]) -> Result<usize> {
        match self {
            Self::File(cursor) => {
                cursor.seek(SeekFrom::Start(offset))?;
                Ok(read_all_or_eof(cursor, dst)?)
            }
            Self::Bytes(b) => Ok(read_slice_at(b, offset, dst)),
            Self::Slice(b) => Ok(read_slice_at(b, offset, dst)),
        }
    }
}

/// Buffered forward byte scanner over a [`SourceHandle`] for parsing markers and indexing scans.
pub(super) struct MarkerScanner<'a, 's> {
    pub(super) handle: &'a mut SourceHandle<'s>,
    pub(super) file_pos: u64,
    pub(super) buf: Vec<u8>,
    pub(super) pos: usize,
    pub(super) len: usize,
}

impl<'a, 's> MarkerScanner<'a, 's> {
    pub(super) fn new(handle: &'a mut SourceHandle<'s>, start_offset: u64, cap: usize) -> Self {
        Self { handle, file_pos: start_offset, buf: vec![0u8; cap], pos: 0, len: 0 }
    }

    pub(super) fn offset(&self) -> u64 {
        self.file_pos - (self.len - self.pos) as u64
    }

    pub(super) fn refill(&mut self) -> Result<bool> {
        let n = self.handle.read_at(self.file_pos, &mut self.buf)?;
        self.file_pos += n as u64;
        self.pos = 0;
        self.len = n;
        Ok(n > 0)
    }

    pub(super) fn next_byte(&mut self) -> Result<Option<u8>> {
        if self.pos >= self.len && !self.refill()? {
            return Ok(None);
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(Some(b))
    }

    pub(super) fn read_exact_vec(&mut self, count: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(count.min(65536));
        let mut rem = count;
        while rem > 0 {
            if self.pos >= self.len && !self.refill()? {
                return Err("truncated JPEG segment".into());
            }
            let take = rem.min(self.len - self.pos);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            rem -= take;
        }
        Ok(out)
    }

    pub(super) fn skip_bytes(&mut self, mut count: u64) -> Result<()> {
        let avail = (self.len - self.pos) as u64;
        if count <= avail {
            self.pos += count as usize;
            return Ok(());
        }
        count -= avail;
        self.pos = self.len;
        self.file_pos = self.file_pos.checked_add(count).ok_or("JPEG offset overflow")?;
        Ok(())
    }

    /// Reads the next JPEG marker byte (after one or more `0xFF` bytes), or `None` at EOF.
    pub(super) fn next_marker(&mut self) -> Result<Option<u8>> {
        loop {
            let Some(b) = self.next_byte()? else { return Ok(None) };
            if b == 0xff {
                loop {
                    let Some(m) = self.next_byte()? else { return Ok(None) };
                    if m != 0xff {
                        return Ok(Some(m));
                    }
                }
            }
        }
    }

    /// Skips an entropy-coded scan body until a non-stuffed, non-restart marker is reached,
    /// returning that marker byte (or `None` at EOF).
    pub(super) fn skip_entropy_to_marker(&mut self) -> Result<Option<u8>> {
        loop {
            if self.pos >= self.len && !self.refill()? {
                return Ok(None);
            }
            if let Some(rel) = self.buf[self.pos..self.len].iter().position(|&b| b == 0xff) {
                self.pos += rel + 1;
                let m = loop {
                    let Some(next) = self.next_byte()? else { return Ok(None) };
                    if next != 0xff {
                        break next;
                    }
                };
                match m {
                    0x00 | 0x01 | 0xd0..=0xd7 => continue,
                    _ => return Ok(Some(m)),
                }
            } else {
                self.pos = self.len;
            }
        }
    }
}
