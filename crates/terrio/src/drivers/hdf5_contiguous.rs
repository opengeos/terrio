//! The pixels of a contiguous HDF5 dataset, read from a local file straight into the caller's
//! buffer.
//!
//! `hdf5-reader` reads such a dataset into a buffer of its own and copies it (twice for a window)
//! into the pixels. When the stored bytes already are the pixels, they are read here where they go,
//! large windows by several threads.

use crate::cancel::Cancellation;
use crate::{Error, Result, Window};
use hdf5_reader::Hdf5File;
use hdf5_reader::dataset::Dataset;
use hdf5_reader::io::Cursor;
use hdf5_reader::messages::HdfMessage;
use hdf5_reader::messages::layout::DataLayout;
use hdf5_reader::storage::{Storage, StorageBuffer};
use std::fs::File;
use std::sync::{Arc, Mutex};

/// A local file `hdf5-reader` reads, as its `FileStorage` does, whose handle the pixels are read
/// from too: a file is open once.
pub(super) struct SharedFile {
    file: Arc<File>,
    len: u64,
}

impl SharedFile {
    pub(super) fn new(file: Arc<File>) -> std::io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

impl Storage for SharedFile {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_range(&self, offset: u64, len: usize) -> hdf5_reader::error::Result<StorageBuffer> {
        let needed = len as u64;
        // Checked before anything is allocated.
        if offset.checked_add(needed).is_none_or(|end| end > self.len) {
            return Err(hdf5_reader::error::Error::UnexpectedEof { offset, needed, available: self.len.saturating_sub(offset) });
        }
        let mut buf = vec![0u8; len];
        read_exact_at(&self.file, &mut buf, offset)?;
        Ok(StorageBuffer::from_vec(buf))
    }
}

/// The stored values of a contiguous dataset in a local file.
pub(super) struct Contiguous {
    file: Arc<File>,
    /// Where the first value is, from the start of the file.
    offset: u64,
}

impl Contiguous {
    /// The stored values of `dataset`, of `len` bytes, in `f`, which was opened from `file`; `None`
    /// for a dataset of another layout, one without all of its values written, and one kept in
    /// external files.
    pub(super) fn new(f: &Hdf5File, dataset: &Dataset, len: usize, file: Arc<File>) -> Option<Self> {
        let header = f.get_or_parse_header(dataset.address()).ok()?;
        if header.messages.iter().any(|m| matches!(m, HdfMessage::ExternalFiles(_))) {
            return None;
        }
        let (address, size) = header.messages.iter().find_map(|m| match m {
            HdfMessage::DataLayout(l) => match l.layout {
                DataLayout::Contiguous { address, size } => Some((address, size)),
                _ => None,
            },
            _ => None,
        })?;
        let superblock = f.superblock();
        if size != len as u64 || Cursor::is_undefined_offset(address, superblock.offset_size) {
            return None;
        }
        // Addresses count from the superblock, which a user block precedes.
        let offset = superblock.base_address.checked_add(address)?;
        let end = offset.checked_add(size)?;
        (end <= file.metadata().ok()?.len()).then_some(Self { file, offset })
    }

    /// Reads a window of `bands` (numbered from 1) of bands of `cols` by `rows` values into `out`,
    /// band after band. `out` holds as many values as the window and the bands.
    pub(super) fn read<T: bytemuck::Pod + Send>(
        &self,
        (cols, rows): (usize, usize),
        w: Window,
        bands: &[usize],
        out: &mut [T],
        cancel: Option<&Cancellation>,
    ) -> Result<()> {
        /// The least a thread reads at a time, in bytes.
        const PART: usize = 1 << 20;
        let row_bytes = w.width * size_of::<T>();
        if row_bytes == 0 || out.is_empty() {
            return Ok(());
        }
        let failed: Mutex<Option<Error>> = Mutex::new(None);
        let part_rows = crate::par::chunk_len(w.height * bands.len(), PART.div_ceil(row_bytes));
        crate::par::chunks_mut_coarse(out, part_rows * w.width, |part, out| {
            let mut read = || -> Result<()> {
                if let Some(c) = cancel {
                    c.check()?;
                }
                let mut out: &mut [u8] = bytemuck::cast_slice_mut(&mut *out);
                let mut row = part * part_rows;
                while !out.is_empty() {
                    // The rows of one band that follow one another in the file are read together.
                    let (band, y) = (bands[row / w.height] - 1, row % w.height);
                    let run = if w.width == cols { (w.height - y).min(out.len() / row_bytes) } else { 1 };
                    let first = (band * rows + w.y + y) * cols + w.x;
                    let (head, rest) = std::mem::take(&mut out).split_at_mut(run * row_bytes);
                    read_exact_at(&self.file, head, self.offset + (first * size_of::<T>()) as u64)?;
                    (out, row) = (rest, row + run);
                }
                Ok(())
            };
            if let Err(e) = read() {
                failed.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
            }
        });
        failed.into_inner().unwrap_or_else(|e| e.into_inner()).map_or(Ok(()), Err)
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(file, buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => (buf, offset) = (&mut buf[n..], offset + n as u64),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
