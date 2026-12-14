// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

// Written to match the behavior of GDAL v3.13.3's ESRI Shapefile driver reading through
// /vsicurl/, as the performance matrix measures it. None of its source files was consulted or
// translated.

//! A shapefile at a URL or in S3, read by range requests.
//!
//! GDAL reads one through `/vsicurl/`: the `.shx` gives the offset of each record, the `.qix`
//! quadtree the records in a box, and only those records and their `.dbf` rows are requested.
//! The `.prj` and `.cpg` are small and fetched whole. A shapefile without a usable `.shx` or
//! `.qix`, and a box whose records and rows cost as much as half of the files to fetch, are not
//! read so: [`read_filtered`] returns `None`, and the caller reads the `.shp` and `.dbf` from
//! their start as they arrive ([`streamed`]), as GDAL reads them without a `.qix`.

use super::shapefile::{self, ShapefileOptions, Sidecar};
use crate::formats::VectorDriver;
use crate::http::{HttpOptions, RangeReader, Remote};
use crate::vector::{Feature, Layer};
use crate::vfs::Location;
use crate::{Error, Result};
use std::io::Read;

/// The bytes a streamed file hands from its transfer to its reader at a time, and how many of
/// them wait at most: the most a stream holds is their product.
const QUEUE_PIECE_BYTES: usize = 256 << 10;
const QUEUE_PIECES: usize = 8;

/// The most bytes of a `.prj` or `.cpg` fetched: a larger one is not read.
const SIDECAR_CAP: u64 = 16 << 20;

/// The block size of the readers unless a size is set (GDAL's `/vsicurl/` reads 16 KiB). The
/// records a box finds, their `.shx` entries and `.dbf` rows lie apart in files of many megabytes
/// when the shapes are not in spatial order, and each fetches the block around it.
const BLOCK_BYTES: u64 = 8 << 10;

/// What a request is taken to cost, in bytes transferred, when a bbox read decides between the
/// ranges of its records and the download of the files (GDAL's `/vsicurl/` reads 16 KiB).
const REQUEST_BYTES: u64 = 16 << 10;

/// The most candidate records, and the most bytes of them, a chunk of a bbox read fetches and
/// decodes at a time.
const CHUNK: usize = 1 << 16;
const CHUNK_BYTES: u64 = 8 << 20;

/// The files of a shapefile at a URL, opened.
pub(crate) struct Files {
    name: String,
    shp: RangeReader,
    shx: RangeReader,
    dbf: RangeReader,
    /// `None` when the files are opened for their headers alone.
    qix: Option<RangeReader>,
    prj: Option<Vec<u8>>,
    cpg: Option<String>,
    head: [u8; 100],
    block: u64,
}

fn http_options() -> HttpOptions {
    let mut http = HttpOptions::from_env();
    if crate::config::get_any(&["TERRIO_HTTP_BLOCK_SIZE", "CPL_VSIL_CURL_CHUNK_SIZE"])
        .and_then(|v| v.trim().parse::<u64>().ok())
        .is_none_or(|b| b < 1024)
    {
        http.block_size = BLOCK_BYTES;
    }
    http
}

/// Whether the error of a request for a `.prj` or `.cpg` says the file is not there: a 404, or the
/// 403 S3 answers for a key that does not exist (over `https://` as well). A shapefile without
/// them is read as the download reads it, without; any other failure is the download's to decide.
fn is_missing(error: &Error) -> bool {
    matches!(crate::http::error_status(error), Some(404 | 403))
}

/// `ext`, a shapefile sidecar's extension, in the case of the extension of the `.shp` named
/// `shp_name`: upper case after `.SHP`. A sidecar that a server holds in another case is not
/// found, and the files are downloaded as they are for any shapefile without a `.qix`.
fn sidecar_extension(shp_name: &str, ext: &str) -> String {
    let upper =
        std::path::Path::new(shp_name).extension().and_then(|e| e.to_str()).is_some_and(|e| e.bytes().all(|b| b.is_ascii_uppercase()));
    if upper { ext.to_ascii_uppercase() } else { ext.to_string() }
}

/// A small file fetched whole; an error when it is more than [`SIDECAR_CAP`] long, so that the
/// files are downloaded and the download reads it.
fn fetch_whole(remote: &Remote, http: &HttpOptions) -> Result<Vec<u8>> {
    let mut reader = RangeReader::open_with(remote, http.clone())?;
    if reader.len() > SIDECAR_CAP {
        return Err(Error::InvalidData(format!("a sidecar of more than {SIDECAR_CAP} bytes is not read by range")));
    }
    let mut bytes = Vec::with_capacity(reader.len() as usize);
    reader.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// What fetching `ranges` of a file `len` long costs, in bytes, in blocks of `block` bytes: those
/// of the blocks they touch (blocks at most two apart are fetched together, with those between)
/// and [`REQUEST_BYTES`] for each request. The ranges are costed in file order, whatever order
/// they come in (a `.shx` need not list the records by offset).
fn cost(block: u64, ranges: impl Iterator<Item = (u64, u64)>, len: u64) -> u64 {
    let block = block.max(1);
    let mut ranges: Vec<(u64, u64)> = ranges.filter(|&(_, length)| length > 0).collect();
    ranges.sort_unstable();
    let (mut blocks, mut requests, mut end) = (0u64, 0u64, None::<u64>);
    for (offset, length) in ranges {
        let first = offset / block;
        let last = offset.saturating_add(length - 1) / block;
        let next = last.saturating_add(1);
        match end {
            Some(held) if first <= held.saturating_add(2) => {
                blocks = blocks.saturating_add(next.saturating_sub(held));
                end = Some(held.max(next));
            }
            _ => {
                requests = requests.saturating_add(1);
                blocks = blocks.saturating_add(next.saturating_sub(first));
                end = Some(next);
            }
        }
    }
    blocks.saturating_mul(block).min(len).saturating_add(requests.saturating_mul(REQUEST_BYTES))
}

/// A shapefile's location, when `path` is a URL (or S3 object) whose file name is a `.shp` and
/// the allowed drivers let it be read: the location, the remote file, its name as a download
/// would give it, and its layer's name.
fn target(path: &str) -> Result<Option<(Location, Remote, String, String)>> {
    let location = Location::parse(path);
    let Some(remote) = location.remote() else { return Ok(None) };
    let file_name = crate::vfs::download_file_name(&location.file_name());
    if VectorDriver::for_extension(&file_name) != Some(VectorDriver::Shapefile) {
        return Ok(None);
    }
    crate::formats::check_driver_allowed(VectorDriver::Shapefile.name(), path, crate::formats::Kind::Vector)?;
    let name = std::path::Path::new(&file_name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer").to_string();
    Ok(Some((location, remote, file_name, name)))
}

/// Whether `path` is the URL (or S3 object) of a shapefile, as [`read_filtered`] reads one.
pub(crate) fn is_remote_shapefile(path: &str) -> bool {
    let location = Location::parse(path);
    location.remote().is_some()
        && VectorDriver::for_extension(&crate::vfs::download_file_name(&location.file_name())) == Some(VectorDriver::Shapefile)
}

/// The first 100 bytes of an opened `.shp`, which a download of the file would have checked: by
/// its name and by its content.
fn head_of(location: &Location, file_name: &str, shp: &RangeReader) -> Result<[u8; 100]> {
    let not_a_shapefile = || Error::InvalidData(format!("'{}' is not a shapefile", location.shown()));
    let mut head = [0u8; 100];
    shp.clone().read_exact(&mut head).map_err(|_| not_a_shapefile())?;
    crate::formats::check_remote_head(file_name, &location.shown(), &head, shp.len())?;
    shapefile::header_layer(&head, "").map_err(|_| not_a_shapefile())?;
    Ok(head)
}

/// The name of the layer of the shapefile at `path`, when it is a URL of one: its first bytes
/// are requested, not its files. `None` for another path.
pub(crate) fn layer_name(path: &str) -> Result<Option<String>> {
    let Some((location, remote, file_name, name)) = target(path)? else { return Ok(None) };
    // Anything unexpected is the download's to report, as for any other read of the shapefile.
    let named = RangeReader::open_with(&remote, http_options()).and_then(|shp| head_of(&location, &file_name, &shp));
    Ok(named.ok().map(|_| name))
}

impl Files {
    /// Opens the shapefile at `location` when it has an `.shx` and `.dbf` as well, and a `.qix`
    /// when `with_qix`: the `.qix` first, then the `.shp`, `.shx` and `.dbf` and the whole `.prj`
    /// and `.cpg` that exist, in one round of requests.
    fn open_files(location: &Location, remote: &Remote, file_name: &str, name: String, with_qix: bool) -> Result<Self> {
        let http = http_options();
        // In the case of the `.shp`'s extension, as a server that tells cases apart has them.
        let sidecar = |ext: &str| {
            let located = location.with_extension(&sidecar_extension(file_name, ext)).and_then(|l| l.remote());
            located.ok_or_else(|| Error::InvalidArgument("no sidecar name".into()))
        };
        // The `.qix` first, for a bbox read: without one the files are downloaded, and no other
        // file is opened for it (a request, where the download's own read of the `.shp` starts).
        let qix = if with_qix { Some(RangeReader::open_with(&sidecar("qix")?, http.clone())?) } else { None };
        let text = |ext: &str| match fetch_whole(&sidecar(ext)?, &http) {
            Err(error) if is_missing(&error) => Ok(None),
            found => found.map(Some),
        };
        let mut pieces = crate::par::map_waiting(5, 5, |i| -> Result<(Option<RangeReader>, Option<Vec<u8>>)> {
            let reader = |remote: Remote| RangeReader::open_with(&remote, http.clone()).map(|r| (Some(r), None));
            match i {
                0 => reader(remote.clone()),
                1 => reader(sidecar("shx")?),
                2 => reader(sidecar("dbf")?),
                3 => text("prj").map(|bytes| (None, bytes)),
                _ => text("cpg").map(|bytes| (None, bytes)),
            }
        })?
        .into_iter();
        let mut next = || pieces.next().ok_or_else(|| Error::InvalidData("a shapefile's files were not opened".into()));
        let (Some(shp), Some(shx), Some(dbf)) = (next()?.0, next()?.0, next()?.0) else {
            return Err(Error::InvalidData("a shapefile's files were not opened".into()));
        };
        let (prj, cpg) = (next()?.1, next()?.1);
        let head = head_of(location, file_name, &shp)?;
        let cpg = cpg.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        Ok(Self { name, shp, shx, dbf, qix, prj, cpg, head, block: http.block_size })
    }

    /// The record numbers, offsets in `.shp`, and content lengths (16-bit words) of the records
    /// `.qix` gives for `rect`, as [`shapefile::open_qix_candidates`] gives them for a local
    /// shapefile; `None` when the `.shx` or `.qix` is absent, malformed or stale, or `proceed`,
    /// given the record numbers the `.qix` finds, says no. The `.shx` entries are fetched together.
    fn candidates(&self, rect: (f64, f64, f64, f64), proceed: &dyn Fn(&[usize]) -> bool) -> Result<Option<Vec<(usize, u64, u32)>>> {
        let Some(qix) = &self.qix else { return Ok(None) };
        let (qix_file, shx_file) = (qix.clone(), self.shx.clone());
        let (fetch_qix, fetch_shx) = (
            |ranges: &[(u64, u64)]| qix_file.prefetch(ranges).map_err(Error::from),
            |ranges: &[(u64, u64)]| shx_file.prefetch(ranges).map_err(Error::from),
        );
        shapefile::qix_candidates_of(
            Sidecar { reader: &mut self.shx.clone(), len: self.shx.len(), fetch: Some(&fetch_shx) },
            Sidecar { reader: &mut qix.clone(), len: qix.len(), fetch: Some(&fetch_qix) },
            rect,
            self.shp.len(),
            proceed,
        )
    }

    /// Whether fetching the records and rows costs as much as half of the `.shp` and `.dbf`, which
    /// their download fetches in fewer requests. `shp` and `dbf` are the ranges to fetch.
    fn too_costly(&self, shp: impl Iterator<Item = (u64, u64)>, dbf: impl Iterator<Item = (u64, u64)>) -> bool {
        let (shp_len, dbf_len) = (self.shp.len(), self.dbf.len());
        let total = cost(self.block, shp, shp_len).saturating_add(cost(self.block, dbf, dbf_len));
        let half = (shp_len / 2).saturating_add(dbf_len / 2).saturating_add((shp_len & 1) & (dbf_len & 1));
        total >= half
    }
}

/// Reads the live features of the shapefile at `path` whose bounding box intersects `bbox`, as
/// [`shapefile::read_filtered`] reads them from a file, honoring `skip` and `max`: the `.qix`
/// finds the records, whose `.shx` entries, `.shp` records and `.dbf` rows are fetched in as few
/// requests as the file's layout allows. `None` for a path that is not a URL of a shapefile, and
/// for one without a usable `.shx` and `.qix`, which the caller reads as it reads other remote
/// files.
pub(crate) fn read_filtered(
    path: &str,
    bbox: (f64, f64, f64, f64),
    skip: usize,
    max: Option<usize>,
    options: &ShapefileOptions,
) -> Result<Option<Layer>> {
    let Some((location, remote, file_name, name)) = target(path)? else { return Ok(None) };
    options.encoding()?;
    let Ok(files) = Files::open_files(&location, &remote, &file_name, name, true) else { return Ok(None) };
    // Nothing is returned before the read is done: whatever goes wrong on the way (a request that
    // fails, a file that is not what it should be) is left to the download of the files, which
    // reads or reports as it does for any shapefile.
    Ok(read_with(&files, bbox, skip, max, options).ok().flatten())
}

/// What `info` reports of the shapefile at `path`, when it is a URL of one, read from the headers
/// of its files by range ([`shapefile::summarize`]) rather than from the files downloaded. `None`
/// for another path, and for a shapefile without an `.shx` and `.dbf` or one that
/// [`shapefile::summarize`] reads whole: the caller downloads the files, as before, after the
/// requests for their headers.
pub(crate) fn summary(path: &str) -> Result<Option<shapefile::Summary>> {
    let Some((location, remote, file_name, name)) = target(path)? else { return Ok(None) };
    let Ok(files) = Files::open_files(&location, &remote, &file_name, name, false) else { return Ok(None) };
    let summarized = shapefile::dbf_random(files.dbf.clone(), files.dbf.len(), files.cpg.as_deref(), None).and_then(|dbf| {
        let prj = || files.prj.clone().and_then(|bytes| shapefile::decode_prj(bytes, &format!("{}.prj", files.name)));
        shapefile::summarize(
            &files.head,
            &files.name,
            files.shp.clone(),
            files.shp.len(),
            files.shx.clone(),
            files.shx.len(),
            Some(dbf),
            prj,
        )
    });
    // Whatever goes wrong is the download's to report, as for any other read of the shapefile.
    Ok(summarized.ok().flatten())
}

/// A file at a URL read from a byte (its first, unless [`Streamed::lazy`] says another) as it
/// arrives: the first bytes its reader holds from its open, then the rest in one request, as GDAL
/// 3.13.3's `/vsicurl/` reads a file front to back. A thread copies the response
/// into a queue of [`QUEUE_PIECES`] pieces of [`QUEUE_PIECE_BYTES`] bytes (2.5 MiB with the one it fills and the one being read);
/// a read that reaches the end reports the transfer's error, if it failed, rather than the end of
/// the file, and the read fails (the files are not downloaded then). Dropped, it stops the transfer
/// at the transfer's next piece. Seeks go forward only, past bytes read and dropped: a seek back
/// fails.
pub(crate) struct Streamed {
    pieces: std::sync::mpsc::Receiver<Vec<u8>>,
    piece: Vec<u8>,
    at: usize,
    pos: u64,
    transfer: Option<std::thread::JoinHandle<Result<()>>>,
    /// Why the transfer failed, given again to every read after it: the error's variant and its
    /// message, so that an HTTP or TLS error stays one (a caller tells it apart from a read that
    /// may be tried another way).
    failed: Option<(ErrorVariant, String)>,
    /// The transfer of a stream opened by [`Streamed::lazy`], until its first read starts it.
    pending: Option<Pending>,
}

/// What a transfer needs to start: the file and where to start, the queue's sending end, and the
/// context (options and STAC asset read policy) of the caller that opened the stream.
struct Pending {
    file: RangeReader,
    from: u64,
    sender: std::sync::mpsc::SyncSender<Vec<u8>>,
    context: crate::stac::AssetReadContext,
}

/// A constructor of an [`Error`] from its message.
type ErrorVariant = fn(String) -> Error;

/// The transfer's end of a [`Streamed`] file.
struct Queue {
    pieces: std::sync::mpsc::SyncSender<Vec<u8>>,
    piece: Vec<u8>,
}

impl std::io::Write for Queue {
    /// Takes what fits in the piece being filled: a file held whole, written at once, is queued a
    /// piece at a time.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = bytes.len().min(QUEUE_PIECE_BYTES - self.piece.len());
        self.piece.extend_from_slice(&bytes[..n]);
        if self.piece.len() >= QUEUE_PIECE_BYTES {
            self.flush()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.piece.is_empty() {
            let piece = std::mem::replace(&mut self.piece, Vec::with_capacity(QUEUE_PIECE_BYTES));
            // The reader is gone: the transfer stops.
            self.pieces.send(piece).map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the read stopped"))?;
        }
        Ok(())
    }
}

impl Streamed {
    fn open(file: RangeReader) -> Result<Self> {
        let mut stream = Self::lazy(file, 0);
        stream.start()?;
        Ok(stream)
    }

    /// A stream of `file` from byte `from`, whose transfer starts with its first read (or
    /// never: no request is made for a stream dropped unread). The transfer runs with the scoped
    /// options and STAC asset read policy in force here, and stops with the cancellation of the
    /// read that starts it.
    pub(crate) fn lazy(file: RangeReader, from: u64) -> Self {
        let (sender, pieces) = std::sync::mpsc::sync_channel(QUEUE_PIECES);
        let context = crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current());
        let pending = Some(Pending { file, from, sender, context });
        Self { pieces, piece: Vec::new(), at: 0, pos: from, transfer: None, failed: None, pending }
    }

    fn start(&mut self) -> Result<()> {
        let Some(Pending { file, from, sender, context }) = self.pending.take() else { return Ok(()) };
        let cancellation = crate::http::ReadCancellation::current();
        self.transfer = Some(std::thread::Builder::new().name("terrio-remote-stream".into()).spawn(move || {
            let _cancellation = cancellation.as_ref().map(crate::http::ReadCancellation::enter);
            let _context = context.enter()?;
            let mut queue = Queue { pieces: sender, piece: Vec::with_capacity(QUEUE_PIECE_BYTES) };
            file.copy_from(from, &mut queue)?;
            std::io::Write::flush(&mut queue).map_err(Error::from)
        })?);
        Ok(())
    }
}

impl Read for Streamed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.start().map_err(std::io::Error::other)?;
        while self.at == self.piece.len() && !buf.is_empty() {
            match self.pieces.recv() {
                Ok(piece) => (self.piece, self.at) = (piece, 0),
                // The transfer ended: the end of the file, unless it failed (a response cut short
                // fails it too).
                Err(_) => {
                    if let Some(transfer) = self.transfer.take()
                        && let Err(error) = transfer.join().unwrap_or_else(|_| Err(Error::Http("a file's transfer stopped".into())))
                    {
                        self.failed = Some(match &error {
                            Error::Http(m) => (Error::Http as ErrorVariant, m.clone()),
                            Error::Tls(m) => (Error::Tls, m.clone()),
                            other => (|m| Error::Io(std::io::Error::other(m)), other.to_string()),
                        });
                        return Err(std::io::Error::other(error));
                    }
                    return match &self.failed {
                        Some((variant, message)) => Err(std::io::Error::other(variant(message.clone()))),
                        None => Ok(0),
                    };
                }
            }
        }
        let n = buf.len().min(self.piece.len() - self.at);
        buf[..n].copy_from_slice(&self.piece[self.at..self.at + n]);
        self.at += n;
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for Streamed {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        let target = match to {
            std::io::SeekFrom::Start(at) => Some(at),
            std::io::SeekFrom::Current(by) => self.pos.checked_add_signed(by),
            std::io::SeekFrom::End(_) => None,
        };
        let Some(target) = target.filter(|&t| t >= self.pos) else {
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "a streamed file is read forward only"));
        };
        let skip = target - self.pos;
        std::io::copy(&mut self.by_ref().take(skip), &mut std::io::sink())?;
        if self.pos < target {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "a seek past the end of a streamed file"));
        }
        Ok(target)
    }
}

/// The `.shp` and `.dbf` of a shapefile at a URL, read from their start as they arrive, and what
/// is known of it before: see [`streamed`].
pub(crate) struct StreamedFiles {
    pub(crate) name: String,
    /// The `.shp`'s first 100 bytes, which [`Self::shp`] is past.
    pub(crate) head: [u8; 100],
    pub(crate) shp: Streamed,
    pub(crate) shp_len: u64,
    pub(crate) dbf: Streamed,
    pub(crate) dbf_len: u64,
    pub(crate) prj: Option<Vec<u8>>,
    pub(crate) cpg: Option<String>,
}

/// The `.shp` and `.dbf` of the shapefile at `path`, when it is a URL of one, each read from its
/// start in one request as the reader takes its bytes, the two at once: as GDAL 3.13.3 reads them through
/// `/vsicurl/` when no `.qix` finds the records, and as a local shapefile is read, without a copy
/// of the files on disk. `None` for another path, and for a shapefile without an `.shx` and
/// `.dbf`, which the caller downloads, as before.
pub(crate) fn streamed(path: &str) -> Result<Option<StreamedFiles>> {
    let Some((location, remote, file_name, name)) = target(path)? else { return Ok(None) };
    let Ok(files) = Files::open_files(&location, &remote, &file_name, name, false) else { return Ok(None) };
    let Files { name, shp, dbf, prj, cpg, head, .. } = files;
    let (shp_len, dbf_len) = (shp.len(), dbf.len());
    let (mut shp, dbf) = (Streamed::open(shp)?, Streamed::open(dbf)?);
    // Past the header, which `head` holds.
    std::io::Seek::seek(&mut shp, std::io::SeekFrom::Start(100))?;
    Ok(Some(StreamedFiles { name, head, shp, shp_len, dbf, dbf_len, prj, cpg }))
}

fn read_with(
    files: &Files,
    bbox: (f64, f64, f64, f64),
    skip: usize,
    max: Option<usize>,
    options: &ShapefileOptions,
) -> Result<Option<Layer>> {
    let rect = super::corners_extent(bbox);
    let method = options.method();
    let shp_len = files.shp.len();
    let mut layer = shapefile::header_layer(&files.head, &files.name)?;
    let mut dbf = Some(shapefile::dbf_random(files.dbf.clone(), files.dbf.len(), files.cpg.as_deref(), options.encoding.as_deref())?);
    if let Some((_, l, _)) = &dbf {
        for f in &l.fields {
            layer.add_field(f.clone());
        }
    }
    // Decoded (its warning given) once the read is going ahead, not when the files are
    // downloaded instead, which gives it again.
    let decode_prj = || files.prj.clone().and_then(|bytes| shapefile::decode_prj(bytes, &format!("{}.prj", files.name)));
    let fields = layer.schema.len();
    let prj: Option<String>;
    if max != Some(0) && rect.0 <= rect.2 && rect.1 <= rect.3 {
        let layout = dbf.as_ref().map(|(_, l, total)| (l.header_len, l.record_len, *total));
        let rows = |fid: usize| {
            let (header, record, total) = layout?;
            (fid < total).then(|| ((header as u64).saturating_add((fid as u64).saturating_mul(record as u64)), record as u64))
        };
        // Before the `.shx` entries are fetched (the whole `.shx`, when the records are spread
        // out): the records taken to be as long and as far apart as the file's average.
        let shapes = (files.shx.len().saturating_sub(100) / 8).max(1);
        let average = (shp_len.saturating_sub(100) / shapes).max(8);
        let estimate = |ids: &[usize]| {
            max.is_some()
                || !files.too_costly(
                    ids.iter().map(|&fid| (100u64.saturating_add((fid as u64).saturating_mul(average)), average)),
                    ids.iter().filter_map(|&fid| rows(fid)),
                )
        };
        let Some(candidates) = files.candidates(rect, &estimate)? else { return Ok(None) };
        let mut shp = files.shp.clone();
        // Each record's bytes: its 8-byte header and the content length its `.shx` entry gave.
        let ranges: Vec<(u64, u64)> =
            candidates.iter().map(|&(_, offset, words)| (offset, (8 + 2 * u64::from(words)).min(shp_len - offset))).collect();
        // The same, with the records' own offsets and lengths.
        if max.is_none() && files.too_costly(ranges.iter().copied(), candidates.iter().filter_map(|&(fid, _, _)| rows(fid))) {
            return Ok(None);
        }
        prj = decode_prj();
        if prj.is_some() {
            crate::crs::prefetch();
        }
        let (mut content, mut record, mut skipped) = (Vec::new(), Vec::new(), 0usize);
        // Few features wanted: few candidates fetched at a time.
        let limit = max.map_or(CHUNK, |m| skip.saturating_add(m).clamp(256, CHUNK));
        let mut start = 0;
        while start < candidates.len() && max.is_none_or(|m| layer.features.len() < m) {
            let (mut end, mut bytes) = (start, 0u64);
            while end < candidates.len() && end - start < limit && bytes < CHUNK_BYTES {
                bytes = bytes.saturating_add(ranges[end].1);
                end += 1;
            }
            // The records and the rows of the same candidates, fetched at once: nearly every
            // candidate is in the box, and the two files' requests wait for each other otherwise.
            let wanted: Vec<(u64, u64)> = candidates[start..end].iter().filter_map(|&(fid, _, _)| rows(fid)).collect();
            crate::par::map_waiting(2, 2, |i| {
                match i {
                    0 => files.shp.prefetch(&ranges[start..end]),
                    _ => files.dbf.prefetch(&wanted),
                }
                .map_err(Error::from)
            })?;
            let mut found = Vec::new();
            for &(fid, offset, _) in &candidates[start..end] {
                if let Some(geometry) = shapefile::read_indexed_shape_if_intersects(&mut shp, shp_len, offset, rect, method, &mut content)?
                {
                    found.push((fid, geometry));
                }
            }
            for (fid, geometry) in found {
                if max.is_some_and(|m| layer.features.len() >= m) {
                    break;
                }
                let Some(attributes) = shapefile::read_dbf_slot(dbf.as_mut(), fid, fields, &mut record)? else { continue };
                if skipped < skip {
                    skipped += 1;
                    continue;
                }
                layer.push(Feature { fid: fid as u64, geometry: Some(geometry), attributes });
            }
            start = end;
        }
    } else {
        prj = decode_prj();
    }
    if let Some((_, l, _)) = &dbf {
        shapefile::declare_encoding(&files.name, l.encoding);
    }
    shapefile::apply_prj(&mut layer, prj.as_deref());
    Ok(Some(layer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cost_of_ranges_does_not_depend_on_their_order() {
        let ranges = [(0u64, 100u64), (50_000, 300), (50_400, 300), (200_000, 100), (8_192, 10)];
        let in_order = cost(8192, ranges.iter().copied(), 1 << 20);
        let mut shuffled = ranges;
        shuffled.reverse();
        assert_eq!(cost(8192, shuffled.iter().copied(), 1 << 20), in_order);
        shuffled.swap(0, 2);
        assert_eq!(cost(8192, shuffled.iter().copied(), 1 << 20), in_order);
        // Three requests (the first two blocks together, the two ranges of block 6, block 24).
        assert_eq!(in_order, 3 * REQUEST_BYTES + 4 * 8192);
    }

    #[test]
    fn a_failed_transfer_gives_its_error_to_every_read_after_it() {
        for failure in [Error::Http("http://host/f.dbf: status 403".into()), Error::Tls("handshake".into())] {
            let expected = format!("{failure:?}");
            let (sender, pieces) = std::sync::mpsc::sync_channel(QUEUE_PIECES);
            drop(sender);
            let transfer = std::thread::spawn(move || Err(failure));
            let mut file = Streamed { pieces, piece: Vec::new(), at: 0, pos: 0, transfer: Some(transfer), failed: None, pending: None };
            for _ in 0..2 {
                let error = file.read(&mut [0u8; 8]).unwrap_err();
                let inner = error.get_ref().and_then(|e| e.downcast_ref::<Error>()).map(|e| format!("{e:?}"));
                assert_eq!(inner.as_deref(), Some(expected.as_str()));
            }
        }
    }

    #[test]
    fn a_file_written_at_once_is_queued_a_piece_at_a_time() {
        let (pieces, received) = std::sync::mpsc::sync_channel(QUEUE_PIECES);
        let sizes = std::thread::spawn(move || received.iter().map(|p: Vec<u8>| p.len()).collect::<Vec<_>>());
        let mut queue = Queue { pieces, piece: Vec::new() };
        std::io::Write::write_all(&mut queue, &vec![7u8; 3 * QUEUE_PIECE_BYTES + 5]).unwrap();
        std::io::Write::flush(&mut queue).unwrap();
        drop(queue);
        assert_eq!(sizes.join().unwrap(), [QUEUE_PIECE_BYTES, QUEUE_PIECE_BYTES, QUEUE_PIECE_BYTES, 5]);
    }

    #[test]
    fn cost_does_not_overflow_on_extreme_ranges_and_lengths() {
        assert_eq!(cost(8192, [(u64::MAX - 10, 100)].into_iter(), u64::MAX), 8192 + REQUEST_BYTES);
        assert_eq!(cost(u64::MAX, [(0, u64::MAX)].into_iter(), u64::MAX), u64::MAX);
        assert_eq!(cost(1, [(0, u64::MAX), (u64::MAX, 1)].into_iter(), u64::MAX), u64::MAX);
    }
}
