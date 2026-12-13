// Written to match the behavior of:
//   GDAL v3.12.2:
//     frmts/grib/gribdataset.cpp
//     frmts/grib/degrib/degrib/inventory.cpp
// No code is translated from these sources.

//! Remote GRIB files read by range, so that reading a band costs its message rather than the
//! file: at open, the header of each message (the first octets of each of its sections and its
//! definitions, [`super::read_head`]) is read to find the next message and to describe its bands;
//! a band's message is fetched whole when the band is read. The bodies of bitmap and data sections
//! are not needed to describe a band, so they are skipped: a GRIB1 message's header costs two small
//! requests (the sections before the bitmap, then the data section's first octets) rather than a
//! block holding the bitmap, and each field of a GRIB2 message of several fields after the first a
//! request of its sections rather than the data of the field before it. A GRIB1 message whose
//! nodata depends on its data (degrib's `resetPrim`) is read whole at open, and dropped once its
//! nodata is worked out: a read of its band fetches it again. The open dataset keeps of each
//! message the bytes read in a row from its start, which a read of its bands does not fetch again.
//! Bytes received: the headers, those messages, and the messages of the bands read. The open
//! readers of a file share the bands they decode in the block cache, as those of a local file do
//! ([`crate::block_cache`]): a band that one of them fetched and decoded is not fetched again by
//! another while the cache holds it. Only readers that saw the same version of the file share
//! them: the file's validator (its `ETag`, else its `Last-Modified` date) as the open saw it is
//! part of their key, and each request of a band checks it (sent in `If-Range` when it is a strong
//! `ETag`, else compared with the response's): a band read after the file changed on its server
//! fails rather than mix versions. A server that ignores ranges is read only if the file came
//! whole with the first request (a small file): the rest of the reads are then served from it.

use super::{Band, Head, Source, Store, be, grib1, header_with, normalize_units, read_head, try_vec};
use crate::http::{ByteRange, HttpOptions, ObjectFetcher, RangeReader, Remote};
use crate::{Error, Result};
use std::io::{Read, Seek, SeekFrom};

/// The first block, read when the file is opened.
pub(crate) const BLOCK: usize = 16 * 1024;

/// The bytes first requested for the header of each message after the first: the previous
/// message's header (most files repeat their headers), at least this many.
const HEAD_MIN: usize = 512;

/// The requests of a remote GRIB file (or `/vsisubfile/` byte range): by range, or from the
/// reader that opened it when the server ignored the range (it then holds the whole slice).
struct Fetch {
    remote: Remote,
    base_offset: u64,
    subfile_len: usize,
    fetcher: std::sync::Arc<ObjectFetcher>,
    reader: std::sync::Mutex<RangeReader>,
}

impl Fetch {
    /// `n` bytes at `at` (relative to `base_offset`).
    fn get(&self, at: usize, n: usize) -> Result<Vec<u8>> {
        if at.checked_add(n).is_none_or(|end| end > self.subfile_len) {
            return Err(Error::InvalidData(format!("bytes {at}+{n}: past end of GRIB file ({} bytes)", self.subfile_len)));
        }
        let abs = self.base_offset.checked_add(at as u64).ok_or_else(|| Error::InvalidData("GRIB byte offset overflows u64".into()))?;
        match get(&self.fetcher, &self.remote, abs, n) {
            Ok(data) => Ok(data),
            // Not read from the open's reader either: the file is another version than its bytes.
            Err(e) if self.fetcher.changed() => Err(e),
            Err(e) => {
                // A server that ignores ranges: the reader has the file whole from its first
                // request (it refuses a larger one), so this reads from memory.
                let mut reader = self.reader.lock().map_err(|_| e)?;
                let mut out = try_vec(n)?;
                out.resize(n, 0);
                reader.seek(SeekFrom::Start(at as u64))?;
                reader.read_exact(&mut out)?;
                // Bytes the reader fetched after the file changed would join two versions.
                if reader.changed() {
                    return Err(self.fetcher.record_change(&self.remote, &reader.url(), &reader.changed_urls()));
                }
                Ok(out)
            }
        }
    }
}

/// A message of a remote GRIB file: its offset and length, and the bytes from its start that the
/// open read in a row, which a read of its bands does not fetch again.
struct Message {
    start: usize,
    len: usize,
    prefix: Vec<u8>,
}

/// The messages of a remote GRIB file.
pub(crate) struct Messages {
    fetch: Fetch,
    file_len: usize,
    messages: Vec<Message>,
    /// Each band: its message, its index among the message's bands, the points of its grid (0
    /// when the grid cannot be read), and whether its values are expected to be Float32
    /// ([`super::Band::float32`]).
    bands: Vec<(usize, usize, usize, bool)>,
}

impl Messages {
    pub(crate) fn file_len(&self) -> usize {
        self.file_len
    }

    /// The message of band `i` (from 0) and the band's index in it.
    pub(crate) fn band(&self, i: usize) -> Option<(usize, usize)> {
        self.bands.get(i).map(|&(m, k, _, _)| (m, k))
    }

    /// Whether the reader may share its bands with the other readers of the file (see
    /// [`RangeReader::may_share`]): not once a response it fetched, at open or since, came from
    /// another origin than the file's, or a request carried other credentials, headers or TLS
    /// settings than the reader's open ([`ObjectFetcher::fetched_as_expected`]).
    pub(crate) fn may_share(&self) -> bool {
        self.fetch.fetcher.fetched_as_expected() && self.fetch.reader.lock().unwrap_or_else(std::sync::PoisonError::into_inner).may_share()
    }

    /// The consent check a read of the file's cached bytes runs ([`RangeReader::check_consent`]),
    /// then [`Messages::may_share`]: for a read of bands other readers of the file decoded.
    pub(crate) fn check_sharing(&self) -> Result<bool> {
        self.fetch.reader.lock().unwrap_or_else(std::sync::PoisonError::into_inner).check_consent()?;
        Ok(self.may_share())
    }

    /// The points of the grid of band `i` (from 0): 0 when it cannot be read.
    pub(crate) fn points(&self, i: usize) -> Option<usize> {
        self.bands.get(i).map(|&(_, _, points, _)| points)
    }

    /// Whether the values of band `i` (from 0) are expected to be Float32.
    pub(crate) fn float32(&self, i: usize) -> bool {
        self.bands.get(i).is_some_and(|&(_, _, _, float32)| float32)
    }

    /// Message `m`, whole: the start read at open, and the rest.
    pub(crate) fn fetch(&self, m: usize) -> Result<Vec<u8>> {
        let h = &self.messages[m];
        let mut out = try_vec(h.len)?;
        out.extend_from_slice(&h.prefix[..h.prefix.len().min(h.len)]);
        if out.len() < h.len {
            out.extend_from_slice(&self.fetch.get(h.start + out.len(), h.len - out.len())?);
        }
        Ok(out)
    }
}

/// `n` bytes at `at`.
fn get(fetcher: &ObjectFetcher, remote: &Remote, at: u64, n: usize) -> Result<Vec<u8>> {
    let data = fetcher.get(remote, ByteRange::At(at, n as u64))?.ok_or_else(|| Error::Http(format!("bytes {at}+{n}: the file is gone")))?;
    if data.len() != n {
        return Err(Error::Http(format!("bytes {at}+{n}: {} bytes received", data.len())));
    }
    Ok(data)
}

/// Opens a remote GRIB file to be read band by band. An open that finds the file changed on its
/// server while it reads the headers ([`crate::http::file_changed`]: the process-wide cache held
/// the first bytes of an older version, or the file was replaced during the open) is made again
/// once, from the new version.
pub(crate) fn open(remote: &Remote) -> Result<crate::LazyRaster> {
    open_subfile(remote, 0, None)
}

/// Opens a `/vsisubfile/` byte range of a remote GRIB file to be read band by band, never
/// requesting bytes outside `[offset, offset + length)`.
pub(crate) fn open_subfile(remote: &Remote, offset: u64, length: Option<u64>) -> Result<crate::LazyRaster> {
    let fetcher = std::sync::Arc::new(ObjectFetcher::new());
    match open_once(remote, offset, length, fetcher.clone()) {
        Err(_) if fetcher.changed() => open_once(remote, offset, length, std::sync::Arc::new(ObjectFetcher::new())),
        opened => opened,
    }
}

/// [`open_subfile`], once, its requests after the first block sent by `fetcher`, which tells
/// whether the open failed for a change of the file ([`ObjectFetcher::changed`]).
fn open_once(remote: &Remote, offset: u64, length: Option<u64>, fetcher: std::sync::Arc<ObjectFetcher>) -> Result<crate::LazyRaster> {
    let normalize = normalize_units();
    let options = HttpOptions { block_size: BLOCK as u64, ..HttpOptions::from_env() };
    let single = length.filter(|&len| len > 0 && len <= crate::http::SUBFILE_SINGLE_READ);
    let mut reader =
        RangeReader::open_subfile_with_first_read(remote, offset, length, options, crate::http::Redirects::for_reads(), None, single)?;
    // Register keys immediately so `record_change` evicts the exact slice cache entry too.
    if let Some(key) = reader.cache_key() {
        fetcher.expect_key(key);
    }
    if let Some(key) = reader.slice_cache_key() {
        fetcher.expect_evict_key(key);
    }
    // First bytes of two versions (cached blocks of the older one, then fetched blocks of the
    // newer): the open is made again, from the newer version.
    if reader.changed() {
        return Err(fetcher.record_change(remote, &reader.url(), &reader.changed_urls()));
    }
    let file_len = usize::try_from(reader.len()).map_err(|_| Error::ResourceLimit("remote GRIB file exceeds addressable size".into()))?;
    // The first block (or the whole bounded subfile when it fits in one request), which opening
    // the reader fetched.
    let first_len = if single.is_some() && file_len <= crate::http::SUBFILE_SINGLE_READ as usize { file_len } else { BLOCK.min(file_len) };
    let mut first = vec![0u8; first_len];
    reader.read_exact(&mut first)?;
    // Reading it may have fetched blocks the cache did not hold, of a newer version.
    if reader.changed() {
        return Err(fetcher.record_change(remote, &reader.url(), &reader.changed_urls()));
    }
    // Band requests go through the fetcher, which reads path-specific options anew for each: a
    // band fetched with other settings than the reader's is not shared. They carry the file's
    // validator as the open saw it, and fail when the file changed since: a band of another
    // version is neither read under this header nor shared.
    if let Some(validator) = reader.validator() {
        fetcher.expect_validator(validator);
    }
    let fetch =
        Fetch { remote: remote.clone(), base_offset: offset, subfile_len: file_len, fetcher, reader: std::sync::Mutex::new(reader) };
    let find = |b: &[u8]| b.windows(8).position(|w| &w[..4] == b"GRIB" && (w[7] == 1 || w[7] == 2));
    // Each message's offset, length and header, held until the dataset's header is built.
    let mut heads: Vec<(usize, usize, Head)> = Vec::new();
    let mut pos = 0;
    // Bytes read past the previous message: the start of the next.
    let mut carry: Vec<u8> = first;
    let mut guess = HEAD_MIN;
    while pos + 16 <= file_len {
        let mut head = if !carry.is_empty() { std::mem::take(&mut carry) } else { fetch.get(pos, guess.min(file_len - pos))? };
        // A message starts with "GRIB" and its edition, as GDAL's inventory finds them; looked
        // for in a block when the bytes at hand are fewer.
        let mut at = find(&head);
        if at.is_none() && head.len() < BLOCK.min(file_len - pos) {
            head = fetch.get(pos, BLOCK.min(file_len - pos))?;
            at = find(&head);
        }
        let Some(off) = at else {
            if heads.is_empty() {
                return Err(Error::InvalidData("no GRIB message in the first block".into()));
            }
            break;
        };
        let start = pos + off;
        head.drain(..off);
        if head.len() < 16 && start + 16 <= file_len {
            head.extend_from_slice(&fetch.get(start + head.len(), 16 - head.len())?);
        }
        let len = match head.get(7) {
            Some(2) if head.len() >= 16 => usize::try_from(be(&head[8..16]))
                .map_err(|_| Error::InvalidData(format!("GRIB message at offset {start} exceeds addressable size")))?,
            Some(1) => grib1::message_len(&head)?,
            _ => break,
        };
        if len < 16 || start.checked_add(len).is_none_or(|end| end > file_len) {
            return Err(Error::InvalidData(format!("GRIB message at offset {start} is truncated")));
        }
        if head.len() > len {
            carry = head.split_off(len);
        }
        // The rest of the header, each part of a GRIB2 one fetched with a few hundred bytes more,
        // so that a field's definitions come in one request.
        let head = read_head(head, len, HEAD_MIN, |at, n| fetch.get(start + at, n))?;
        // The next message's header is likely the size of this one's (GRIB2), or short (GRIB1,
        // whose bitmap is skipped).
        guess = if let Head::Grib2(_, needed) = &head { (*needed).clamp(HEAD_MIN, BLOCK) } else { HEAD_MIN };
        heads.push((start, len, head));
        pos = start + len;
    }
    // A GRIB1 message's nodata may depend on its data's maximum: then it is read whole to work it
    // out, and dropped. One such message is held at a time.
    let mut whole_nodata = Vec::with_capacity(heads.len());
    for (start, len, head) in &heads {
        let found = match head {
            Head::Grib1(bytes, prefix) if *prefix < *len => {
                let mut m = grib1::Message::parse(bytes, file_len)?;
                m.normalize = normalize;
                if m.nodata_needs_data()? {
                    let rest = fetch.get(start + prefix, len - prefix)?;
                    let mut message = try_vec(*len)?;
                    message.extend_from_slice(&bytes[..*prefix]);
                    message.extend_from_slice(&rest);
                    drop(rest);
                    let mut m = grib1::Message::parse(&message, file_len)?;
                    m.normalize = normalize;
                    Some(m.nodata())
                } else {
                    None
                }
            }
            _ => None,
        };
        whole_nodata.push(found);
    }
    // What the dataset's header needs of each band, as the whole messages give it.
    let (mut first_grid, mut band_nodata, mut band_metadata, mut bands) = (None, Vec::new(), Vec::new(), Vec::new());
    for (m, ((_, len, head), mut whole)) in heads.iter().zip(whole_nodata).enumerate() {
        let (found, _) = head.bands(*len, file_len, normalize)?;
        if first_grid.is_none() {
            first_grid = found.first().map(Band::grid);
        }
        for (k, band) in found.iter().enumerate() {
            bands.push((m, k, band.points(), band.float32()));
            band_nodata.push(whole.take().unwrap_or_else(|| band.nodata()));
            band_metadata.push(band.metadata());
        }
    }
    let (ds, split) = header_with(first_grid, bands.len(), band_nodata.into_iter(), band_metadata.into_iter(), file_len)?;
    // Of each header, the bytes read in a row from the message's start.
    let messages = heads.into_iter().map(|(start, len, head)| Message { start, len, prefix: head.into_first() }).collect();
    let messages = Messages { fetch, file_len, messages, bands };
    // The open readers of the file share the bands they decode, as those of a local file do,
    // unless the headers just read came from another origin or with other settings.
    // The reader's lock is let go before `may_share` takes it again.
    let key = messages.fetch.reader.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sharing_key();
    let key = key.filter(|_| messages.may_share());
    let handle = crate::block_cache::Handle::of_remote(key, file_len as u64, normalize as u64);
    Ok(Source::lazy(Source::new(ds, split, normalize, Store::Remote(Box::new(messages)), handle)))
}

#[cfg(test)]
mod tests {
    use crate::{Window, WindowOptions};
    use std::sync::atomic::Ordering;

    /// A GRIB2 file of three 1024 x 300 bands, the window of band 2 the tests read, and its values
    /// as the file read whole gives them.
    fn file_and_window() -> (Vec<u8>, Window, Vec<f64>) {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (1024, 300);
        let (_, bytes) = super::super::local::tests::grib_file(dir.path(), cols, rows, 3);
        let whole = super::super::read_bytes(&bytes).unwrap();
        let w = Window::new(7, 100, 1000, 180);
        let at = |r: usize, c: usize| whole.raster.data.get_f64((rows + r) * cols + c);
        let expected: Vec<f64> = (w.y..w.y + w.height).flat_map(|r| (w.x..w.x + w.width).map(move |c| at(r, c))).collect();
        (bytes, w, expected)
    }

    fn band_2(r: &mut crate::LazyRaster, w: Window) -> crate::Result<Vec<f64>> {
        Ok(r.read_window(w, &WindowOptions { bands: vec![2], overview: None })?.raster.data.to_f64_vec())
    }

    /// Catches the error of a remote GRIB file that cannot be read repeating its URL with the
    /// query, where a signed URL carries its credentials: the file, cut short, is named without it.
    #[test]
    fn the_error_of_a_remote_file_names_it_without_its_query() {
        let _http = crate::http::cache_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let (_, bytes) = super::super::local::tests::grib_file(dir.path(), 8, 8, 1);
        let (url, _) = crate::http::tests::serve(bytes[..bytes.len() / 2].to_vec(), crate::http::tests::Mode::Ranges);
        let url = url.replace("/data", "/f.grib2?sig=FAKE-SIGNATURE");
        let e = crate::LazyRaster::open(&url).expect_err("a cut GRIB file is refused").to_string();
        assert!(e.contains("/f.grib2?<redacted>: ") && !e.contains("sig=") && !e.contains("FAKE-SIGNATURE"), "{e}");
    }

    /// Catches the open readers of a remote file each fetching and decoding a band another of them
    /// decoded: of two readers open at once, the second reads band 2 from the block cache as the
    /// first decoded it, without a request, while a reader opened after the process-wide cache of
    /// remote files was cleared fetches it again. The values are those of the file read whole.
    #[test]
    fn the_open_readers_of_a_remote_file_share_its_bands() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let (url, requests) = crate::http::tests::serve(bytes, crate::http::tests::Mode::Ranges);
        let url = url.replace("/data", "/f.grib2");
        let read = |r: &mut crate::LazyRaster| {
            let before = requests.load(Ordering::SeqCst);
            assert_eq!(band_2(r, w).unwrap(), expected);
            requests.load(Ordering::SeqCst) - before
        };
        let (mut first, mut second) = (crate::LazyRaster::open(&url).unwrap(), crate::LazyRaster::open(&url).unwrap());
        assert_eq!(read(&mut first), 1, "band 2's message");
        assert_eq!(read(&mut second), 0, "band 2 from the block cache");
        crate::http::clear_cache();
        let mut third = crate::LazyRaster::open(&url).unwrap();
        assert_eq!(read(&mut third), 1, "a reader opened after the cache was cleared fetches band 2 again");
    }

    /// Catches a reader opened after its file was replaced on its server by one of the same length
    /// given the bands that readers of the original decoded: the first reader reads band 2 of the
    /// file as `ETag` "1" gives it; the file then has `ETag` "2", and the process-wide cache drops
    /// the original's bytes as its eviction would (not as `clear_cache` does). A reader opened then
    /// fetches band 2 itself.
    #[test]
    fn a_reader_of_another_version_of_a_remote_file_shares_none_of_its_bands() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let (base, served) = crate::http::tests::serve_versioned(bytes.clone(), "\"1\"");
        let url = format!("{base}/f.grib2");
        let read = |r: &mut crate::LazyRaster| {
            let before = served.requests.load(Ordering::SeqCst);
            assert_eq!(band_2(r, w).unwrap(), expected);
            served.requests.load(Ordering::SeqCst) - before
        };
        let mut first = crate::LazyRaster::open(&url).unwrap();
        assert_eq!(read(&mut first), 1, "band 2's message");
        served.replace(bytes, "\"2\"");
        crate::http::tests::evict_cached_files();
        let mut second = crate::LazyRaster::open(&url).unwrap();
        assert_eq!(read(&mut second), 1, "band 2 of the new version, fetched rather than shared");
        let mut third = crate::LazyRaster::open(&url).unwrap();
        assert_eq!(read(&mut third), 0, "shared with the reader of the same version");
    }

    /// Catches a band of a remote file read after the file changed on its server decoded under
    /// the header of the version the reader opened: whether the open saw a strong `ETag` (sent in
    /// `If-Range`), a weak one or a `Last-Modified` date (compared with the response's), or the
    /// server answers `If-Range` with a whole file that has no validator, the read fails, and a
    /// reader opened afterwards reads the new version.
    #[test]
    fn a_band_read_after_its_remote_file_changed_fails() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let cases = [
            ("\"1\"", "\"2\"", true),
            ("W/\"1\"", "W/\"2\"", false),
            ("Sat, 05 Dec 2026 00:00:00 GMT", "Sat, 05 Dec 2026 00:00:01 GMT", false),
            // A whole file in answer to `If-Range` without a validator is a change too.
            ("\"1\"", "", true),
        ];
        for (old, new, if_range) in cases {
            crate::http::clear_cache();
            let (base, served) = crate::http::tests::serve_versioned(bytes.clone(), old);
            let url = format!("{base}/f.grib2");
            let mut first = crate::LazyRaster::open(&url).unwrap();
            assert_eq!(served.if_range.load(Ordering::SeqCst) > 0, if_range, "{old}: If-Range sent at open");
            served.replace(bytes.clone(), new);
            let error = band_2(&mut first, w).unwrap_err();
            assert!(error.to_string().contains("the file changed on its server"), "{old}: {error}");
            let mut second = crate::LazyRaster::open(&url).unwrap();
            assert_eq!(band_2(&mut second, w).unwrap(), expected, "{old}: a reader opened after the change");
        }
    }

    /// Catches an open of a remote file failing, or mixing versions, when the process-wide cache
    /// holds the first bytes of a version its server no longer has: the open finds the change
    /// while it reads the headers past the first block, and reads the new version.
    #[test]
    fn an_open_over_cached_bytes_of_an_older_version_reads_the_new_one() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let (base, served) = crate::http::tests::serve_versioned(bytes.clone(), "\"1\"");
        let url = format!("{base}/f.grib2");
        let mut first = crate::LazyRaster::open(&url).unwrap();
        assert_eq!(band_2(&mut first, w).unwrap(), expected);
        served.replace(bytes, "\"2\"");
        let mut second = crate::LazyRaster::open(&url).unwrap();
        let before = served.requests.load(Ordering::SeqCst);
        assert_eq!(band_2(&mut second, w).unwrap(), expected);
        assert_eq!(served.requests.load(Ordering::SeqCst) - before, 1, "band 2 of the new version, not shared with the first reader");
    }

    /// Catches a validator of another origin taken for a change of the file: the first block comes
    /// from the file's origin with `ETag` "a", and every later request is redirected to another
    /// origin whose responses carry `ETag` "b". The band is read.
    #[test]
    fn a_redirect_to_an_origin_with_its_own_etag_is_not_a_change() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let (other, _) = crate::http::tests::serve_versioned(bytes.clone(), "\"b\"");
        let origin = crate::http::tests::serve_first_block_with_etag_then_redirect(bytes, other, Some("\"a\""));
        let mut r = crate::LazyRaster::open(&format!("{origin}/f.grib2")).unwrap();
        assert_eq!(band_2(&mut r, w).unwrap(), expected);
    }

    /// Catches bands that came from another origin than the file's shared with the other readers
    /// of its URL: the file's first block comes from its own origin, and every later request is
    /// redirected to another one, so each of two readers fetches band 2 there itself.
    #[test]
    fn readers_whose_requests_cross_origins_keep_their_bands() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let (other, requests) = crate::http::tests::serve(bytes.clone(), crate::http::tests::Mode::Ranges);
        let origin = crate::http::tests::serve_first_block_then_redirect(bytes, other.trim_end_matches("/data").to_string());
        let url = format!("{origin}/f.grib2");
        let (mut first, mut second) = (crate::LazyRaster::open(&url).unwrap(), crate::LazyRaster::open(&url).unwrap());
        for r in [&mut first, &mut second] {
            let before = requests.load(Ordering::SeqCst);
            assert_eq!(band_2(r, w).unwrap(), expected);
            assert_eq!(requests.load(Ordering::SeqCst) - before, 1, "band 2's message, from the other origin");
        }
    }

    /// Catches a band in the block cache read without the consent a read of the file's cached
    /// bytes needs: of two readers open at once without a STAC asset read policy, the second reads
    /// band 2, which the first decoded, under a policy of a credentialed asset whose reads are not
    /// allowed (`TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS` unset), and is refused.
    #[test]
    fn a_shared_band_is_refused_without_the_consent_of_the_asset_policy_read_under() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let (url, _) = crate::http::tests::serve(bytes, crate::http::tests::Mode::Ranges);
        let item = url.replace("/data", "/item.json");
        let url = url.replace("/data", "/f.grib2");
        let (mut first, mut second) = (crate::LazyRaster::open(&url).unwrap(), crate::LazyRaster::open(&url).unwrap());
        assert_eq!(band_2(&mut first, w).unwrap(), expected);
        let policy = crate::stac::AssetReadPolicy::for_tests(&item, true);
        let _scope = crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || policy.enter()).unwrap();
        let refused = crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || band_2(&mut second, w));
        assert!(refused.is_err(), "a read of {:?} values", refused.map(|v| v.len()));
    }

    /// Catches a reader whose consent check passes under a STAC asset read policy (so that it leaves
    /// the shared bands for a handle of its own) failing to read, or disturbing the reader it
    /// shared with: it reads the band's values under the policy, twice, and the other reader reads
    /// them as before.
    #[test]
    fn a_reader_that_consents_under_an_asset_policy_reads_the_band_and_leaves_the_others_as_they_were() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let (url, _) = crate::http::tests::serve(bytes, crate::http::tests::Mode::Ranges);
        let item = url.replace("/data", "/item.json");
        let url = url.replace("/data", "/f.grib2");
        let (mut first, mut second) = (crate::LazyRaster::open(&url).unwrap(), crate::LazyRaster::open(&url).unwrap());
        assert_eq!(band_2(&mut first, w).unwrap(), expected);
        {
            let policy = crate::stac::AssetReadPolicy::for_tests(&item, true);
            let _scope = crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || policy.enter()).unwrap();
            let read = crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || band_2(&mut second, w));
            assert_eq!(read.unwrap(), expected, "read under the policy it consented to");
            let again = crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || band_2(&mut second, w));
            assert_eq!(again.unwrap(), expected, "read again from its own handle");
        }
        assert_eq!(band_2(&mut first, w).unwrap(), expected, "the sharing reader reads as before");
    }

    /// Catches a band fetched with other request headers than those the shared bands are keyed by
    /// given to the readers keyed by them: two readers open with the path-specific header
    /// `Authorization: A`; the first reads band 2 once the header is `B`, and the second, the
    /// header `A` again, fetches band 2 itself rather than read the band fetched with `B`.
    #[test]
    fn a_band_fetched_with_other_request_headers_is_not_shared() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let (bytes, w, expected) = file_and_window();
        let (url, requests) = crate::http::tests::serve(bytes, crate::http::tests::Mode::Ranges);
        let url = url.replace("/data", "/f.grib2");
        struct Unset(String);
        impl Drop for Unset {
            fn drop(&mut self) {
                crate::http::clear_path_specific_options(Some(&self.0));
            }
        }
        let _unset = Unset(url.clone());
        let header = |value: &str| crate::http::set_path_specific_option(&url, "GDAL_HTTP_HEADERS", Some(value));
        header("Authorization: A");
        let (mut first, mut second) = (crate::LazyRaster::open(&url).unwrap(), crate::LazyRaster::open(&url).unwrap());
        header("Authorization: B");
        assert_eq!(band_2(&mut first, w).unwrap(), expected);
        header("Authorization: A");
        let before = requests.load(Ordering::SeqCst);
        assert_eq!(band_2(&mut second, w).unwrap(), expected);
        assert_eq!(requests.load(Ordering::SeqCst) - before, 1, "band 2 fetched with the reader's own header");
    }

    /// `/vsisubfile/OFFSET_LENGTH,/vsicurl/URL` fetches only the selected GRIB message in a single
    /// bounded range request, and two subfiles of the same length at different offsets do not
    /// collide in the band block cache.
    #[test]
    fn subfile_reads_only_one_message_and_isolates_cache_between_subfiles() {
        let _http = crate::http::cache_test_guard();
        let _serial = crate::block_cache::tests::cache_test_guard(64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (128, 64);
        let (_, bytes) = super::super::local::tests::grib_file(dir.path(), cols, rows, 3);
        let spans = super::super::message_spans(&bytes).unwrap();
        assert_eq!(spans.len(), 3);
        let whole = super::super::read_bytes(&bytes).unwrap();
        let w = Window::new(3, 5, 16, 12);
        let data = &whole.raster.data;
        let expected_band = |b0: usize| -> Vec<f64> {
            (w.y..w.y + w.height).flat_map(|r| (w.x..w.x + w.width).map(move |c| data.get_f64(b0 * cols * rows + r * cols + c))).collect()
        };
        let (url, requests) = crate::http::tests::serve(bytes, crate::http::tests::Mode::Ranges);
        let url = url.replace("/data", "/forecast.grib2");
        let (off1, len1) = spans[0];
        let (off2, len2) = spans[1];
        let before = requests.load(Ordering::SeqCst);
        let mut r2 = crate::LazyRaster::open(&format!("/vsisubfile/{off2}_{len2},/vsicurl/{url}")).unwrap();
        assert_eq!(r2.band_count(), 1);
        let vals2 = r2.read_window(w, &WindowOptions { bands: vec![1], overview: None }).unwrap().raster.data.to_f64_vec();
        assert_eq!(requests.load(Ordering::SeqCst) - before, 1, "bounded subfile opens and reads band 1 in 1 request");
        assert_eq!(vals2, expected_band(1));
        // Opening message 1 (same length, different offset) must not return message 2's cached band.
        let mut r1 = crate::LazyRaster::open(&format!("/vsisubfile/{off1}_{len1},/vsicurl/{url}")).unwrap();
        assert_eq!(r1.band_count(), 1);
        let vals1 = r1.read_window(w, &WindowOptions { bands: vec![1], overview: None }).unwrap().raster.data.to_f64_vec();
        assert_eq!(vals1, expected_band(0));
        // Omitting `_LENGTH` reads from `off2` to EOF (messages 2 and 3).
        let mut tail = crate::LazyRaster::open(&format!("/vsisubfile/{off2},/vsicurl/{url}")).unwrap();
        assert_eq!(tail.band_count(), 2);
        let tail_b2 = tail.read_window(w, &WindowOptions { bands: vec![2], overview: None }).unwrap().raster.data.to_f64_vec();
        assert_eq!(tail_b2, expected_band(2));
    }
}
