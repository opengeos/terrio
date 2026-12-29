//! Where a file's bytes come from: memory, a local file read by position, or a remote one read by
//! range. What the rest of the reader asks for in a moment is announced ([`Source::prepare`]), so
//! that a remote file gets it in few requests.

use std::borrow::Cow;
use std::ops::Range;

/// Why a part of a file cannot be read. The parts that only one dataset needs are left out with a
/// warning when the file is opened; the others are errors of the file.
#[derive(Debug)]
pub(super) enum Error {
    /// The file does not follow the HDF4 specification.
    Format(String),
    /// The file is sound, but this reader does not read it.
    Unsupported(String),
    /// More memory than there is, or than a sound file needs.
    TooLarge(String),
    /// Records that overlap, or names used so often, that together they are far larger than the
    /// file. The file is refused: leaving out only the part that went past the limit would hide
    /// what is wrong.
    Overrun(String),
    /// Bytes past the end of the file.
    Truncated { at: u64 },
    /// An error of the system or the server, or a read that was cancelled.
    Other(crate::Error),
}

pub(super) type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Format(m) | Self::Unsupported(m) | Self::TooLarge(m) | Self::Overrun(m) => f.write_str(m),
            Self::Truncated { at } => write!(f, "the file ends early (data at byte {at} is past its end)"),
            Self::Other(e) => e.fmt(f),
        }
    }
}

impl From<crate::Error> for Error {
    fn from(e: crate::Error) -> Self {
        Self::Other(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Other(e.into())
    }
}

impl Error {
    /// The error of the file `name`.
    pub fn of(self, name: &str) -> crate::Error {
        match self {
            Self::Other(e) => e,
            Self::Unsupported(m) => crate::Error::Unsupported(format!("{name}: {m}")),
            Self::TooLarge(m) | Self::Overrun(m) => crate::Error::ResourceLimit(format!("{name}: {m}")),
            e => crate::Error::InvalidData(format!("{name}: {e}")),
        }
    }
}

pub(super) fn format_error<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Format(message.into()))
}

/// `len` zeros, or an error when there is no memory for them.
pub(super) fn zeroed(len: usize) -> Result<Vec<u8>> {
    crate::dataset::fallible::filled(len, 0u8, "HDF4 data").map_err(|e| Error::TooLarge(e.to_string()))
}

/// A file's bytes.
pub(super) trait Source: Send + Sync {
    fn len(&self) -> u64;

    /// Exactly `len` bytes from `at`: [`Error::Truncated`] past the file's end.
    fn read(&self, at: u64, len: usize) -> Result<Cow<'_, [u8]>>;

    /// Fills `out` from byte `at` on, as [`Source::read`] does.
    fn read_into(&self, at: u64, out: &mut [u8]) -> Result<()>;

    /// Told before a step reads all of `ranges`, so that a remote file gets them together.
    fn prepare(&self, _ranges: &[Range<u64>]) -> Result<()> {
        Ok(())
    }

    /// Whether reads can take requests, so that it is worth finding out first what is needed.
    fn fetches(&self) -> bool {
        false
    }

    /// A file up to this long is asked for whole: that takes less time than finding its parts.
    fn small(&self) -> u64 {
        1 << 20
    }

    /// Whether these bytes are read without a request.
    fn holds(&self, _range: &Range<u64>) -> bool {
        true
    }
}

/// Refuses bytes past the file's end, before memory is asked for them.
pub(super) fn check_ends(src: &dyn Source, ranges: &[Range<u64>]) -> Result<()> {
    match ranges.iter().find(|range| range.end > src.len()) {
        Some(range) => Err(Error::Truncated { at: range.start }),
        None => Ok(()),
    }
}

impl Source for Vec<u8> {
    fn len(&self) -> u64 {
        Vec::len(self) as u64
    }

    fn read(&self, at: u64, len: usize) -> Result<Cow<'_, [u8]>> {
        let bytes = usize::try_from(at).ok().and_then(|start| self.get(start..start.checked_add(len)?));
        bytes.map(Cow::Borrowed).ok_or(Error::Truncated { at })
    }

    fn read_into(&self, at: u64, out: &mut [u8]) -> Result<()> {
        out.copy_from_slice(&self.read(at, out.len())?);
        Ok(())
    }
}

/// A local file, read by position from several threads at once.
#[cfg(any(unix, windows))]
pub(super) struct LocalFile {
    file: std::fs::File,
    len: u64,
    /// What a file that is a copy of another one is deleted with.
    _keep: Box<dyn Send + Sync>,
}

#[cfg(any(unix, windows))]
impl LocalFile {
    pub fn open(path: &std::path::Path, keep: Box<dyn Send + Sync>) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len, _keep: keep })
    }

    #[cfg(unix)]
    fn fill(&self, out: &mut [u8], at: u64) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.file, out, at)
    }

    #[cfg(windows)]
    fn fill(&self, mut out: &mut [u8], mut at: u64) -> std::io::Result<()> {
        while !out.is_empty() {
            let n = std::os::windows::fs::FileExt::seek_read(&self.file, out, at)?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            out = out.get_mut(n..).unwrap_or_default();
            at += n as u64;
        }
        Ok(())
    }
}

#[cfg(any(unix, windows))]
impl Source for LocalFile {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&self, at: u64, len: usize) -> Result<Cow<'_, [u8]>> {
        // Checked before the memory is asked for.
        if at.checked_add(len as u64).is_none_or(|end| end > self.len) {
            return Err(Error::Truncated { at });
        }
        let mut out = zeroed(len)?;
        self.read_into(at, &mut out)?;
        Ok(Cow::Owned(out))
    }

    fn read_into(&self, at: u64, out: &mut [u8]) -> Result<()> {
        self.fill(out, at).map_err(|e| if e.kind() == std::io::ErrorKind::UnexpectedEof { Error::Truncated { at } } else { e.into() })
    }
}

/// The blocks a remote file is read in, unless the options say otherwise. A file's directory is in
/// hundreds of small pieces spread over all of it: larger blocks fetch mostly what is between them.
#[cfg(remote)]
pub(super) const REMOTE_BLOCK: u64 = 4 << 10;

/// What is needed next is fetched in one request where no more than this is between two pieces: it
/// takes less time than another request.
#[cfg(remote)]
const REMOTE_GAP: u64 = 32 << 10;

/// A remote file, read by range through the block cache of remote files.
#[cfg(remote)]
pub(super) struct RemoteFile(pub crate::http::RangeReader);

#[cfg(remote)]
impl Source for RemoteFile {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn read(&self, at: u64, len: usize) -> Result<Cow<'_, [u8]>> {
        if at.checked_add(len as u64).is_none_or(|end| end > self.0.len()) {
            return Err(Error::Truncated { at });
        }
        let mut out = zeroed(len)?;
        self.read_into(at, &mut out)?;
        Ok(Cow::Owned(out))
    }

    fn read_into(&self, at: u64, out: &mut [u8]) -> Result<()> {
        use std::io::{Read, Seek};
        let mut reader = self.0.clone();
        reader.seek(std::io::SeekFrom::Start(at))?;
        reader.read_exact(out).map_err(|e| if e.kind() == std::io::ErrorKind::UnexpectedEof { Error::Truncated { at } } else { e.into() })
    }

    fn prepare(&self, ranges: &[Range<u64>]) -> Result<()> {
        self.0.check_consent()?;
        let mut ranges = ranges.to_vec();
        ranges.sort_unstable_by_key(|r| r.start);
        let mut joined: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for range in ranges.into_iter().filter(|r| r.start < r.end) {
            match joined.last_mut() {
                Some((start, len)) if range.start <= (*start + *len).saturating_add(REMOTE_GAP) => {
                    *len = (*len).max(range.end - *start);
                }
                _ => joined.push((range.start, range.end - range.start)),
            }
        }
        Ok(self.0.prefetch(&joined)?)
    }

    fn fetches(&self) -> bool {
        true
    }

    /// Finding the parts of a longer one took about as long, over 50 ms away: they are fetched in a
    /// hundred requests and more, a few at once.
    fn small(&self) -> u64 {
        8 << 20
    }

    fn holds(&self, range: &Range<u64>) -> bool {
        // Blocks are never this small, so none is skipped.
        const STEP: usize = 512;
        range.clone().step_by(STEP).chain(range.end.checked_sub(1)).all(|at| self.0.is_cached(at))
    }
}
