//! Reading point clouds: LAS, LAZ, COPC, EPT, PLY and E57, whole or in chunks.

use super::copc::{Copc, CopcInfo, CopcNode};
use super::crs::LasCrs;
use super::las::{Columns, LasHeader, Layout, record_core};
use super::values::{Dimension, ValueType, Values};
use super::{PointCloud, PointFilter, PointReadOptions};
use crate::crs::SpatialRef;
use crate::{Error, Result};
use std::io::{Cursor, Read, Seek, SeekFrom};

/// The points decoded at a time.
const CHUNK_POINTS: usize = 65_536;
/// The points of a chunk when reading in chunks, by default.
pub const DEFAULT_CHUNK_POINTS: usize = 1 << 20;

/// Where the bytes of a point cloud come from.
pub(crate) enum Source {
    File(std::io::BufReader<std::fs::File>),
    Memory(Cursor<Vec<u8>>),
    #[cfg(remote)]
    Http(crate::http::RangeReader),
    /// A remote file whose bytes the caller fetches (see [`crate::sparse`]).
    Sparse(crate::sparse::SparseFile),
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Source::File(f) => f.read(buf),
            Source::Memory(c) => c.read(buf),
            #[cfg(remote)]
            Source::Http(h) => h.read(buf),
            Source::Sparse(s) => s.read(buf),
        }
    }
}

impl Seek for Source {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match self {
            Source::File(f) => f.seek(pos),
            Source::Memory(c) => c.seek(pos),
            #[cfg(remote)]
            Source::Http(h) => h.seek(pos),
            Source::Sparse(s) => s.seek(pos),
        }
    }
}

impl Source {
    /// Fetches byte ranges `(offset, length)` ahead of reading them, when the source is remote.
    pub(crate) fn prefetch(&self, ranges: &[(u64, u64)]) -> Result<()> {
        #[cfg(remote)]
        if let Source::Http(h) = self {
            h.prefetch(ranges)?;
        }
        if let Source::Sparse(s) = self {
            s.prefetch(ranges)?;
        }
        Ok(())
    }

    /// The total byte length of the source.
    fn source_len(&self) -> Result<u64> {
        match self {
            Source::File(f) => Ok(f.get_ref().metadata()?.len()),
            Source::Memory(c) => Ok(c.get_ref().len() as u64),
            #[cfg(remote)]
            Source::Http(h) => Ok(h.len()),
            Source::Sparse(s) => Ok(s.len()),
        }
    }

    /// The bytes at `offset`.
    pub(crate) fn read_at(&mut self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let total = self.source_len()?;
        let end = offset.checked_add(len as u64).ok_or_else(|| Error::InvalidData("point cloud block offset overflows".into()))?;
        if end > total {
            return Err(Error::InvalidData(format!("point cloud block ({offset}..{end}) exceeds source length ({total} bytes)")));
        }
        crate::dataset::fallible::check_usable(Some(len), || format!("a point cloud block of {len} bytes"))
            .map_err(Error::ResourceLimit)?;
        self.seek(SeekFrom::Start(offset))?;
        let mut b = crate::dataset::fallible::filled(len, 0u8, "a point cloud block")?;
        self.read_exact(&mut b)?;
        Ok(b)
    }

    /// The length of a remote file, `None` for local files and memory.
    pub(crate) fn remote_len(&self) -> Option<u64> {
        #[cfg(remote)]
        if let Source::Http(h) = self {
            return Some(h.len());
        }
        if let Source::Sparse(s) = self {
            return Some(s.len());
        }
        None
    }

    /// Whether the bytes are fetched over HTTP.
    pub(crate) fn is_remote(&self) -> bool {
        #[cfg(remote)]
        if let Source::Http(_) = self {
            return true;
        }
        matches!(self, Source::Sparse(_))
    }

    /// Whether the caller fetches the bytes: reads fail until it has, and are run again.
    pub(crate) fn is_sparse(&self) -> bool {
        matches!(self, Source::Sparse(_))
    }

    /// An empty source, to stand in for one moved elsewhere for a while.
    fn placeholder() -> Self {
        Source::Memory(Cursor::new(Vec::new()))
    }

    /// Opens a local file (or downloads or extracts a remote or archived one).
    fn open_local(path: &str) -> Result<(Self, crate::vfs::LocalPath)> {
        let local = crate::vfs::resolve(path)?;
        let file = std::fs::File::open(local.path()).map_err(|e| {
            let shown = crate::vfs::shown_local_path(path);
            Error::Io(std::io::Error::new(e.kind(), format!("'{shown}': {e}")))
        })?;
        Ok((Source::File(std::io::BufReader::with_capacity(1 << 20, file)), local))
    }
}

/// A point cloud format's reader. Points are read whole or in chunks: [`FormatReader::start`]
/// sets up the chunks, [`FormatReader::next_chunk`] returns them until there are no more.
pub(crate) trait FormatReader: Send + Sync {
    /// The header: for formats other than LAS, made up from the file's metadata (point count,
    /// bounds, a point format that holds the dimensions, scale and offset).
    fn header(&self) -> &LasHeader;
    /// The CRS.
    fn crs(&self) -> &LasCrs;
    /// The dimensions: `(name, type)`.
    fn dimensions(&self) -> Vec<(String, ValueType)>;
    /// The LAS point record layout, for LAS, LAZ and COPC files.
    fn layout(&self) -> Option<&Layout> {
        None
    }
    /// The format's name.
    fn format_name(&self) -> &'static str;
    /// Prepares reading the points in chunks of about `chunk` points.
    fn start(&mut self, options: &PointReadOptions, chunk: usize) -> Result<()>;
    /// The next chunk, `None` when all the points are read.
    fn next_chunk(&mut self) -> Result<Option<Vec<Dimension>>>;
    /// Reads all the points.
    fn read(&mut self, options: &PointReadOptions) -> Result<Vec<Dimension>> {
        self.start(options, DEFAULT_CHUNK_POINTS)?;
        let mut parts = Vec::new();
        while let Some(c) = self.next_chunk()? {
            parts.push(c);
        }
        Ok(concat(parts, &self.dimensions()))
    }
    /// Prepares metadata needed by [`PointCloudReader::template`] (for formats like VPC that
    /// defer adopting tile dimensions and vertical CRS until a tile is opened).
    fn prepare_template(&mut self) -> Result<()> {
        Ok(())
    }
    /// The header to give the points read: [`FormatReader::header`], with what the points need
    /// from the file (a LAS file's waveform data packets).
    fn cloud_header(&mut self) -> Result<LasHeader> {
        Ok(self.header().clone())
    }
    /// The COPC information record.
    fn copc_info(&self) -> Option<&CopcInfo> {
        None
    }
    /// The COPC octree nodes.
    fn copc_nodes(&mut self) -> Result<Vec<CopcNode>> {
        Ok(Vec::new())
    }
    /// The EPT metadata.
    fn ept_info(&self) -> Option<&super::ept::EptInfo> {
        None
    }
    /// The `.wdp` file of the waveforms.
    fn waveform_file(&self) -> Option<&std::path::Path> {
        None
    }
    /// The waveform data packets: their bytes, from the file or its `.wdp` companion.
    fn waveform_data(&mut self, _offset: u64, _len: usize) -> Result<Vec<u8>> {
        Err(Error::Unsupported(format!("{} files have no waveform data packets", self.format_name())))
    }
}

/// Concatenates chunks of the same dimensions; an empty list gives empty columns of `dims`.
pub(crate) fn concat(parts: Vec<Vec<Dimension>>, dims: &[(String, ValueType)]) -> Vec<Dimension> {
    let mut parts = parts.into_iter();
    let Some(mut out) = parts.next() else {
        return dims.iter().map(|(n, t)| Dimension::new(n, Values::with_capacity(*t, 0))).collect();
    };
    for p in parts {
        for (d, o) in out.iter_mut().zip(p) {
            d.values.extend_from(&o.values);
        }
    }
    out
}

/// Which points of a chunk to keep: those that pass a filter, every `stride`-th point of the
/// file (`first` is the index of the chunk's first point).
pub(crate) fn apply_options(dims: Vec<Dimension>, filter: &PointFilter, stride: u64, first: u64) -> Vec<Dimension> {
    if filter.is_empty() && stride <= 1 {
        return dims;
    }
    let cloud = PointCloud::new(dims, SpatialRef::default());
    let n = cloud.len();
    let mut keep: Vec<bool> = (0..n).map(|i| stride <= 1 || (first + i as u64).is_multiple_of(stride)).collect();
    if !filter.is_empty() {
        let pass = cloud.filter_mask(filter);
        for (k, p) in keep.iter_mut().zip(pass) {
            *k &= p;
        }
    }
    cloud.select(&keep).dimensions
}

/// The stride that thins `n` points to about `max_points`.
pub(crate) fn stride_for(n: u64, max_points: Option<u64>) -> u64 {
    match max_points {
        Some(m) if m > 0 && n > m => n.div_ceil(m),
        _ => 1,
    }
}

/// An open point cloud file: its header is read, its points are read on demand, whole or in
/// chunks.
pub struct PointCloudReader {
    inner: Box<dyn FormatReader>,
    name: String,
}

impl std::fmt::Debug for PointCloudReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PointCloudReader")
            .field("name", &self.name)
            .field("format", &self.inner.format_name())
            .field("header", self.inner.header())
            .finish_non_exhaustive()
    }
}

/// Refuses a point cloud `driver` is about to open when the allow-list of point clouds leaves the
/// driver out: the process-wide list set for point clouds or for every kind, and
/// `TERRIO_ALLOWED_DRIVERS`, which applies to every kind (see
/// [`crate::formats::allowed_drivers`]), as a de-registered driver opens nothing.
pub(super) fn check_driver(driver: &str, name: &str) -> Result<()> {
    crate::formats::check_driver_allowed(driver, name, crate::formats::Kind::PointCloud)
}

/// Reads the header (with its VLRs) of a file of the LAS family, which LAS, LAZ and COPC share:
/// only if the allow-list of point clouds has one of them, and then refused unless it has the one
/// the header shows (COPC, by its information record; LAZ, by its compressed points; else LAS).
pub(super) fn read_las_header<R: Read + Seek>(r: &mut R, name: &str) -> Result<LasHeader> {
    check_las_allowed(name)?;
    let header = LasHeader::read(r)?;
    check_driver(
        if Copc::is_copc(&header) {
            "COPC"
        } else if header.compressed {
            "LAZ"
        } else {
            "LAS"
        },
        name,
    )?;
    Ok(header)
}

/// Refuses the LAS-family parser before reading a header when none of its drivers is allowed.
pub(super) fn check_las_allowed(name: &str) -> Result<()> {
    if let Some(list) = crate::formats::allowed_drivers(Some(crate::formats::Kind::PointCloud))
        && !["LAS", "LAZ", "COPC"].iter().any(|d| list.iter().any(|a| a == d))
    {
        check_driver("LAS", name)?;
    }
    Ok(())
}

/// The point cloud format of a path, by its name: `ept.json` (or an `ept://` path) is EPT,
/// `.vpc` a virtual point cloud, `.ply` PLY, `.e57` E57; others are read as LAS, LAZ or COPC.
pub(super) fn format_of(path: &str) -> &'static str {
    if path.starts_with("ept://") {
        return "EPT";
    }
    let name = crate::vfs::Location::parse(path).dataset_name().to_ascii_lowercase();
    let name = name.split(['?', '#']).next().unwrap_or_default();
    if name == "ept.json" {
        "EPT"
    } else if name.ends_with(".vpc") {
        "VPC"
    } else if name.ends_with(".ply") {
        "PLY"
    } else if name.ends_with(".e57") {
        "E57"
    } else {
        "LAS"
    }
}

/// Opens a point cloud: a LAS, LAZ or COPC file, an EPT dataset (its `ept.json`), a `.vpc`
/// virtual point cloud, or a PLY or E57 file; a path, URL, `s3://` object or zip archive member.
/// Only the header (or metadata) is read. Remote COPC files and EPT datasets are read in place,
/// with HTTP requests for the parts read; other remote files are downloaded first. A VPC's tiles
/// are opened only as their points are read, and only those whose footprint meets the requested
/// bounds.
pub fn open_points(path: &str) -> Result<PointCloudReader> {
    let location = crate::vfs::Location::parse(path);
    // A folder reaching File::open looks like a permission failure on Windows.
    // Validate before format dispatch so every point-cloud reader reports the
    // same actionable error, while remote range reads stay unchanged.
    let local = match &location {
        crate::vfs::Location::Local(file) => Some(file),
        crate::vfs::Location::Zip { archive, inner: None } => match archive.as_ref() {
            crate::vfs::Location::Local(file) => Some(file),
            _ => None,
        },
        _ => None,
    };
    if !path.starts_with("ept://") && local.is_some_and(|file| file.is_dir()) {
        return Err(Error::InvalidArgument(format!("'{path}' is a directory; select a point-cloud file (for EPT, select ept.json)")));
    }
    let name = location.file_name();
    let inner: Box<dyn FormatReader> = match format_of(path) {
        "EPT" => Box::new(super::ept::EptReader::open(path)?),
        "VPC" => Box::new(super::vpc::VpcReader::open(path)?),
        "PLY" => {
            check_driver("PLY", path)?;
            let (source, local) = Source::open_local(path)?;
            Box::new(super::ply::PlyReader::new(source, Some(local))?)
        }
        "E57" => {
            check_driver("E57", path)?;
            let (source, local) = Source::open_local(path)?;
            Box::new(super::e57::E57File::new(source, Some(local))?)
        }
        _ => Box::new(LasReader::open(path)?),
    };
    Ok(PointCloudReader { inner, name })
}

/// Opens a point cloud held in memory: LAS, LAZ, COPC, PLY or E57, told apart by their first
/// bytes.
pub fn open_points_bytes(bytes: Vec<u8>, name: &str) -> Result<PointCloudReader> {
    let inner: Box<dyn FormatReader> = if bytes.starts_with(b"ply") {
        check_driver("PLY", name)?;
        Box::new(super::ply::PlyReader::new(Source::Memory(Cursor::new(bytes)), None)?)
    } else if bytes.starts_with(b"ASTM-E57") {
        check_driver("E57", name)?;
        Box::new(super::e57::E57File::new(Source::Memory(Cursor::new(bytes)), None)?)
    } else {
        let mut source = Source::Memory(Cursor::new(bytes));
        let header = read_las_header(&mut source, name)?;
        Box::new(LasReader::new(source, header, None, None)?)
    };
    Ok(PointCloudReader { inner, name: name.to_string() })
}

/// Opens LAS records terrio has just encoded from points it holds, for the EPT writer, which reads
/// them back to describe or convert them. They are not a dataset from outside, so the allow-list
/// of point clouds (see [`check_driver`]) does not apply: a list that leaves the LAS family out
/// does not stop a dataset of another format from being written.
pub(super) fn open_encoded_las(bytes: Vec<u8>, name: &str) -> Result<PointCloudReader> {
    let mut source = Source::Memory(Cursor::new(bytes));
    let header = LasHeader::read(&mut source)?;
    let inner: Box<dyn FormatReader> = Box::new(LasReader::new(source, header, None, None)?);
    Ok(PointCloudReader { inner, name: name.to_string() })
}

/// Opens a remote COPC file whose bytes the caller fetches (see [`crate::sparse`]): reads fail
/// until the bytes they need are fetched, and are then run again. `name` is the file name.
pub fn open_points_sparse(file: crate::sparse::SparseFile, name: &str) -> Result<PointCloudReader> {
    let mut source = Source::Sparse(file);
    let header = read_las_header(&mut source, name)?;
    if !Copc::is_copc(&header) {
        return Err(Error::Unsupported(format!("'{name}' is not a COPC file: only COPC point clouds are read in place")));
    }
    let inner: Box<dyn FormatReader> = Box::new(LasReader::new(source, header, None, None)?);
    Ok(PointCloudReader { inner, name: name.to_string() })
}

impl PointCloudReader {
    /// The header. For formats other than LAS, LAZ and COPC, one made up from the file's
    /// metadata: the point count, bounds, a point format that holds the dimensions, a scale and
    /// an offset (those of the coordinates, when the format has them).
    pub fn header(&self) -> &LasHeader {
        self.inner.header()
    }

    /// The file name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The format: `COPC`, `LAZ`, `LAS`, `EPT`, `VPC`, `PLY` or `E57`.
    pub fn format_name(&self) -> &'static str {
        self.inner.format_name()
    }

    /// The horizontal CRS.
    pub fn crs(&self) -> &SpatialRef {
        &self.inner.crs().horizontal
    }

    /// The EPSG code and name of the vertical CRS, when the file declares one.
    pub fn vertical_crs(&self) -> (Option<u32>, Option<String>) {
        let c = self.inner.crs();
        (c.vertical_epsg, c.vertical_name.clone())
    }

    /// The CRS the file declares, horizontal and vertical.
    pub(crate) fn crs_record(&self) -> &LasCrs {
        self.inner.crs()
    }

    /// The dimensions of the points: `(name, type)`.
    pub fn dimensions(&self) -> Vec<(String, ValueType)> {
        self.inner.dimensions()
    }

    /// The LAS point record layout, for LAS, LAZ and COPC files.
    pub(crate) fn layout(&self) -> Option<&Layout> {
        self.inner.layout()
    }

    /// The COPC information record, for COPC files.
    pub fn copc_info(&self) -> Option<&CopcInfo> {
        self.inner.copc_info()
    }

    /// The nodes of a COPC file's octree (loading every hierarchy page). Empty for other files.
    pub fn copc_nodes(&mut self) -> Result<Vec<CopcNode>> {
        self.inner.copc_nodes()
    }

    /// The metadata of an EPT dataset.
    pub fn ept_info(&self) -> Option<&super::ept::EptInfo> {
        self.inner.ept_info()
    }

    /// A point cloud without points, with the header, CRS and dimensions of the points a read
    /// gives: the template of a [`super::PointWriter`]. For LAS files with waveforms in the file,
    /// [`super::PointWriter::finish_with_waveforms`] copies their packets.
    pub fn template(&mut self) -> Result<PointCloud> {
        self.inner.prepare_template()?;
        let dimensions = self.inner.dimensions().iter().map(|(n, t)| Dimension::new(n, Values::with_capacity(*t, 0))).collect();
        Ok(PointCloud { header: self.inner.header().clone(), crs: self.inner.crs().horizontal.clone(), dimensions })
    }

    /// Bytes of the waveform data packet record (its 60-byte header included), for writers.
    pub(crate) fn waveform_bytes(&mut self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.inner.waveform_data(offset, len)
    }

    /// The `.wdp` file that holds the waveforms of a LAS file's points, when they are in one.
    pub fn waveform_file(&self) -> Option<&std::path::Path> {
        self.inner.waveform_file()
    }

    /// Reads the points.
    pub fn read(&mut self, options: &PointReadOptions) -> Result<PointCloud> {
        let dimensions = self.inner.read(options)?;
        Ok(PointCloud { header: self.inner.cloud_header()?, crs: self.inner.crs().horizontal.clone(), dimensions })
    }

    /// Reads the points in chunks of about `chunk_points` points (the default when 0), for files
    /// larger than memory: an iterator of point clouds, each with the file's header.
    ///
    /// ```no_run
    /// let mut f = terrio::pointcloud::open_points("big.laz")?;
    /// let mut ground = 0;
    /// for chunk in f.chunks(&Default::default(), 1_000_000)? {
    ///     ground += chunk?.classification_counts().iter().filter(|(c, _)| *c == 2).map(|(_, n)| n).sum::<u64>();
    /// }
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn chunks(&mut self, options: &PointReadOptions, chunk_points: usize) -> Result<PointChunks<'_>> {
        self.start_chunks(options, chunk_points)?;
        Ok(PointChunks { reader: self })
    }

    /// Prepares reading the points in chunks, which [`PointCloudReader::next_chunk`] returns.
    pub fn start_chunks(&mut self, options: &PointReadOptions, chunk_points: usize) -> Result<()> {
        let chunk = if chunk_points == 0 { DEFAULT_CHUNK_POINTS } else { chunk_points };
        self.inner.start(options, chunk)
    }

    /// The next chunk of points after [`PointCloudReader::start_chunks`], `None` when all are
    /// read.
    pub fn next_chunk(&mut self) -> Result<Option<PointCloud>> {
        let Some(dimensions) = self.inner.next_chunk()? else { return Ok(None) };
        Ok(Some(PointCloud { header: self.inner.header().clone(), crs: self.inner.crs().horizontal.clone(), dimensions }))
    }

    /// The wave packet descriptors (LAS point formats 4, 5, 9 and 10), by index.
    pub fn wave_packet_descriptors(&self) -> Vec<super::waveform::WavePacketDescriptor> {
        super::waveform::WavePacketDescriptor::from_header(self.inner.header())
    }

    /// The waveform of a point: its samples, from the waveform data packets in the file or in its
    /// `.wdp` companion file, as its `wavepacket_index`, `wavepacket_offset` and
    /// `wavepacket_size` dimensions locate them.
    pub fn waveform(&mut self, index: u8, offset: u64, size: u32) -> Result<super::waveform::Waveform> {
        let descriptor = self
            .wave_packet_descriptors()
            .into_iter()
            .find(|d| d.index == index)
            .ok_or_else(|| Error::InvalidArgument(format!("no wave packet descriptor {index}")))?;
        let bytes = self.inner.waveform_data(offset, size as usize)?;
        super::waveform::Waveform::decode(descriptor, &bytes)
    }

    /// The bytes of the waveform data packet record (the 60-byte record header, then the
    /// packets), for LAS files that hold waveforms. Empty for other files.
    pub fn waveform_record(&mut self) -> Result<Vec<u8>> {
        let size = self.inner.header().waveform_data_size;
        if size == 0 {
            return Ok(Vec::new());
        }
        self.inner.waveform_data(0, super::las::EVLR_HEADER_LEN + size as usize)
    }
}

/// The chunks of points of a [`PointCloudReader`]: see [`PointCloudReader::chunks`].
pub struct PointChunks<'a> {
    reader: &'a mut PointCloudReader,
}

impl Iterator for PointChunks<'_> {
    type Item = Result<PointCloud>;

    fn next(&mut self) -> Option<Self::Item> {
        self.reader.next_chunk().transpose()
    }
}

/// A LAS, LAZ or COPC file.
pub(crate) struct LasReader {
    source: Source,
    header: LasHeader,
    layout: Layout,
    copc: Option<Copc>,
    crs: LasCrs,
    cursor: LasCursor,
    /// The `.wdp` file next to the file, for external waveforms.
    wdp: Option<std::path::PathBuf>,
    /// Keeps a downloaded or extracted copy alive.
    _local: Option<crate::vfs::LocalPath>,
}

/// Where a chunked read of a LAS, LAZ or COPC file is.
enum LasCursor {
    None,
    Sequential {
        /// The LASzip decompressor, which holds the source while it reads.
        laz: Option<Box<laz::LasZipDecompressor<'static, Source>>>,
        done: u64,
        stride: u64,
        filter: PointFilter,
        chunk: usize,
    },
    Copc {
        nodes: Vec<CopcNode>,
        next: usize,
        filter: PointFilter,
        chunk: usize,
    },
}

impl LasReader {
    fn open(path: &str) -> Result<Self> {
        #[cfg(remote)]
        if let Some(remote) = crate::vfs::Location::parse(path).remote() {
            let mut http = crate::http::RangeReader::open(&remote)?;
            let header = read_las_header(&mut http, path)?;
            if Copc::is_copc(&header) {
                return LasReader::new(Source::Http(http), header, None, None);
            }
            // A LAS or LAZ file is read whole: download it.
        }
        let (mut source, local) = Source::open_local(path)?;
        let header = read_las_header(&mut source, path)?;
        let wdp = local.path().with_extension("wdp");
        let wdp = (header.global_encoding & super::las::WAVEFORM_EXTERNAL_BIT != 0 && wdp.exists()).then_some(wdp);
        LasReader::new(source, header, wdp, Some(local))
    }

    fn new(mut source: Source, header: LasHeader, wdp: Option<std::path::PathBuf>, local: Option<crate::vfs::LocalPath>) -> Result<Self> {
        let copc = if Copc::is_copc(&header) { Some(Copc::open(&mut source, &header)?) } else { None };
        let layout = Layout::new(&header);
        let crs = super::crs::header_crs(&header);
        Ok(Self { source, header, layout, copc, crs, cursor: LasCursor::None, wdp, _local: local })
    }

    /// Ends a chunked read: gives the source back from the LASzip decompressor.
    fn finish_chunks(&mut self) {
        if let LasCursor::Sequential { laz: Some(d), .. } = std::mem::replace(&mut self.cursor, LasCursor::None) {
            self.source = d.into_inner();
        }
    }

    fn read_las(&mut self, options: &PointReadOptions) -> Result<Vec<Dimension>> {
        let h = &self.header;
        let n = h.point_count;
        let rl = h.point_record_length as usize;
        let stride = stride_for(n, options.max_points);
        let capacity = if options.filter.is_empty() { (n / stride) as usize } else { CHUNK_POINTS };
        let mut columns = Columns::new(&self.layout, capacity.min(1 << 28));
        self.source.seek(SeekFrom::Start(h.offset_to_point_data as u64))?;
        let mut buf = vec![0u8; CHUNK_POINTS * rl];
        let mut records = if h.compressed { Records::Laz(laz_decompressor(&mut self.source, h)?) } else { Records::Raw(&mut self.source) };
        let (scale, offset, format) = (h.scale, h.offset, h.point_format);
        let mut done = 0u64;
        while done < n {
            let k = ((n - done) as usize).min(CHUNK_POINTS);
            let bytes = &mut buf[..k * rl];
            records.fill(bytes).map_err(|e| Error::InvalidData(format!("point {done} of {n}: {e}")))?;
            decode_records(bytes, rl, done, stride, &options.filter, format, &scale, &offset, &mut columns);
            done += k as u64;
        }
        Ok(columns.into_dimensions())
    }
}

/// Decodes records into columns, keeping every `stride`-th point (counting from `first`) that
/// passes a filter.
#[allow(clippy::too_many_arguments)]
fn decode_records(
    bytes: &[u8],
    rl: usize,
    first: u64,
    stride: u64,
    filter: &PointFilter,
    format: u8,
    scale: &[f64; 3],
    offset: &[f64; 3],
    columns: &mut Columns,
) {
    for (j, rec) in bytes.chunks_exact(rl).enumerate() {
        if stride > 1 && !(first + j as u64).is_multiple_of(stride) {
            continue;
        }
        if !filter.is_empty() && !filter.keeps(&record_core(rec, format, scale, offset)) {
            continue;
        }
        columns.push(rec, scale, offset);
    }
}

impl FormatReader for LasReader {
    fn header(&self) -> &LasHeader {
        &self.header
    }

    fn crs(&self) -> &LasCrs {
        &self.crs
    }

    fn dimensions(&self) -> Vec<(String, ValueType)> {
        self.layout.fields.iter().map(|f| (f.name.clone(), f.value_type)).collect()
    }

    fn layout(&self) -> Option<&Layout> {
        Some(&self.layout)
    }

    fn format_name(&self) -> &'static str {
        if self.copc.is_some() {
            "COPC"
        } else if self.header.compressed {
            "LAZ"
        } else {
            "LAS"
        }
    }

    fn read(&mut self, options: &PointReadOptions) -> Result<Vec<Dimension>> {
        self.finish_chunks();
        match &mut self.copc {
            Some(copc) => copc.read(&mut self.source, &self.header, &self.layout, options),
            None => self.read_las(options),
        }
    }

    fn cloud_header(&mut self) -> Result<LasHeader> {
        let mut h = self.header.clone();
        // Points that refer to waveform data packets in the file carry them along, so that
        // writing them preserves their waveforms.
        let waves = self.layout.fields.iter().any(|f| f.name == "wavepacket_index");
        if waves && h.waveform_data_size > 0 && h.global_encoding & super::las::WAVEFORM_EXTERNAL_BIT == 0 {
            let data = self.waveform_data(super::las::EVLR_HEADER_LEN as u64, h.waveform_data_size as usize)?;
            if let Some(v) = h.evlrs.iter_mut().find(|v| v.is_waveform_data()) {
                v.data = data;
            }
        }
        Ok(h)
    }

    fn start(&mut self, options: &PointReadOptions, chunk: usize) -> Result<()> {
        self.finish_chunks();
        if let Some(copc) = &mut self.copc {
            let nodes = copc.select(&mut self.source, options)?;
            self.cursor = LasCursor::Copc { nodes, next: 0, filter: options.filter.clone(), chunk };
            return Ok(());
        }
        let h = &self.header;
        self.source.seek(SeekFrom::Start(h.offset_to_point_data as u64))?;
        let laz = if h.compressed {
            let vlr = laz_vlr(
                &h.find_vlr(super::las::LASZIP_USER_ID, super::las::LASZIP_RECORD_ID)
                    .ok_or_else(|| Error::InvalidData("the points are compressed but there is no LASzip record".into()))?
                    .data,
            )?;
            let source = std::mem::replace(&mut self.source, Source::placeholder());
            Some(Box::new(laz::LasZipDecompressor::new(source, vlr).map_err(|e| Error::InvalidData(format!("LAZ: {e}")))?))
        } else {
            None
        };
        self.cursor = LasCursor::Sequential {
            laz,
            done: 0,
            stride: stride_for(h.point_count, options.max_points),
            filter: options.filter.clone(),
            chunk,
        };
        Ok(())
    }

    fn next_chunk(&mut self) -> Result<Option<Vec<Dimension>>> {
        let h = &self.header;
        let out = match &mut self.cursor {
            LasCursor::None => None,
            LasCursor::Sequential { laz, done, stride, filter, chunk } => {
                let n = h.point_count;
                let rl = h.point_record_length as usize;
                let mut columns = Columns::new(&self.layout, (*chunk).min(1 << 24));
                let mut buf = vec![0u8; CHUNK_POINTS.min(*chunk) * rl];
                // Decode until the chunk is full (of points that pass the filter) or the file
                // ends.
                while *done < n && columns.len() < *chunk {
                    let k = ((n - *done) as usize).min(CHUNK_POINTS).min(*chunk);
                    let bytes = &mut buf[..k * rl];
                    let filled = match laz {
                        Some(d) => Records::Laz2(d).fill(bytes),
                        None => Records::Raw(&mut self.source).fill(bytes),
                    };
                    filled.map_err(|e| Error::InvalidData(format!("point {done} of {n}: {e}")))?;
                    decode_records(bytes, rl, *done, *stride, filter, h.point_format, &h.scale, &h.offset, &mut columns);
                    *done += k as u64;
                }
                (columns.len() > 0 || *done < n).then(|| columns.into_dimensions())
            }
            LasCursor::Copc { nodes, next, filter, chunk } => {
                if *next >= nodes.len() {
                    None
                } else {
                    let mut j = *next;
                    let mut count = 0usize;
                    while j < nodes.len() && (j == *next || count + nodes[j].point_count.max(0) as usize <= *chunk) {
                        count += nodes[j].point_count.max(0) as usize;
                        j += 1;
                    }
                    let mut columns = Columns::new(&self.layout, count);
                    let copc = self.copc.as_ref().ok_or_else(|| Error::InvalidData("not a COPC file".into()))?;
                    copc.decode(&mut self.source, h, &self.layout, &nodes[*next..j], filter, &mut columns)?;
                    *next = j;
                    Some(columns.into_dimensions())
                }
            }
        };
        if out.is_none() {
            self.finish_chunks();
        }
        Ok(out)
    }

    fn copc_info(&self) -> Option<&CopcInfo> {
        self.copc.as_ref().map(|c| &c.info)
    }

    fn copc_nodes(&mut self) -> Result<Vec<CopcNode>> {
        self.finish_chunks();
        match &mut self.copc {
            Some(c) => c.all_nodes(&mut self.source),
            None => Ok(Vec::new()),
        }
    }

    fn waveform_file(&self) -> Option<&std::path::Path> {
        self.wdp.as_deref()
    }

    fn waveform_data(&mut self, offset: u64, len: usize) -> Result<Vec<u8>> {
        if len as u64 > 1 << 34 {
            return Err(Error::InvalidData(format!("waveform data of {len} bytes")));
        }
        if self.header.global_encoding & super::las::WAVEFORM_EXTERNAL_BIT != 0 {
            let path = self.wdp.as_ref().ok_or_else(|| Error::InvalidData("the waveforms are in a .wdp file, which is missing".into()))?;
            let mut f = std::fs::File::open(path)?;
            f.seek(SeekFrom::Start(offset))?;
            let mut b = vec![0u8; len];
            f.read_exact(&mut b)?;
            return Ok(b);
        }
        if self.header.waveform_data_size == 0 || self.header.start_of_waveform_data == 0 {
            return Err(Error::InvalidData("the file has no waveform data packets".into()));
        }
        let at = self.header.start_of_waveform_data + offset;
        // Read with a handle of its own, so that a chunked read goes on where it is.
        if let Some(local) = &self._local {
            let mut f = std::fs::File::open(local.path())?;
            f.seek(SeekFrom::Start(at))?;
            let mut b = vec![0u8; len];
            f.read_exact(&mut b)?;
            return Ok(b);
        }
        if !matches!(self.cursor, LasCursor::None) {
            return Err(Error::InvalidArgument("waveforms of files in memory cannot be read during a chunked read".into()));
        }
        self.source.read_at(at, len)
    }
}

/// The point records of a LAS or LAZ file, read in order.
enum Records<'a> {
    Raw(&'a mut Source),
    Laz(laz::LasZipDecompressor<'a, &'a mut Source>),
    Laz2(&'a mut laz::LasZipDecompressor<'static, Source>),
}

impl Records<'_> {
    fn fill(&mut self, bytes: &mut [u8]) -> Result<()> {
        // `laz` panics on some corrupt data: report it as an error.
        let laz = |r: std::thread::Result<std::io::Result<()>>| match r {
            Ok(r) => r.map_err(|e| Error::InvalidData(format!("LAZ: {e}"))),
            Err(_) => Err(Error::InvalidData("the LAZ data could not be decompressed".into())),
        };
        match self {
            Records::Raw(s) => s.read_exact(bytes).map_err(|e| Error::InvalidData(format!("the point records end early: {e}"))),
            Records::Laz(d) => laz(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.decompress_many(bytes)))),
            Records::Laz2(d) => laz(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.decompress_many(bytes)))),
        }
    }
}

/// The LASzip decompressor of a LAZ file's points; the source is at the start of the points.
fn laz_decompressor<'a>(source: &'a mut Source, h: &LasHeader) -> Result<laz::LasZipDecompressor<'a, &'a mut Source>> {
    let vlr = h
        .find_vlr(super::las::LASZIP_USER_ID, super::las::LASZIP_RECORD_ID)
        .ok_or_else(|| Error::InvalidData("the points are compressed but there is no LASzip record".into()))?;
    laz::LasZipDecompressor::new(source, laz_vlr(&vlr.data)?).map_err(|e| Error::InvalidData(format!("LAZ: {e}")))
}

/// Parses a LASzip record. Files written by LASzip's first, unchunked ("pointwise") compressor
/// have a chunk size of 0, which `laz` reads as variable-size chunks with a chunk table they do
/// not have (and panics): give them a fixed chunk size, which the pointwise decompressor ignores.
pub(crate) fn laz_vlr(data: &[u8]) -> Result<laz::LazVlr> {
    let mut data = data.to_vec();
    let compressor = data.get(0..2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    if compressor == Some(1) && data.len() >= 16 {
        data[12..16].copy_from_slice(&(u32::MAX - 1).to_le_bytes());
    }
    laz::LazVlr::from_buffer(&data).map_err(|e| Error::InvalidData(format!("LASzip record: {e}")))
}

/// A header for points of a format other than LAS: the count, the bounds, the smallest LAS 1.4
/// point format that holds the dimensions, and a scale and offset for the coordinates (the given
/// ones, or 0.001, or 1e-7 for geographic CRSs, with the bounds' minimum rounded down).
pub(crate) fn made_up_header(
    dims: &[(String, ValueType)],
    point_count: u64,
    bounds: Option<[f64; 6]>,
    crs: &SpatialRef,
    scale_offset: Option<([f64; 3], [f64; 3])>,
) -> LasHeader {
    let probe: Vec<Dimension> = dims.iter().map(|(n, t)| Dimension::new(n, Values::with_capacity(*t, 0))).collect();
    let mut probe = PointCloud::new(probe, crs.clone());
    probe.header.point_format = super::write::format_for(&probe, 6, false);
    let mut h = probe.header;
    h.point_count = point_count;
    h.system_identifier = String::new();
    let b = bounds.unwrap_or([0.0; 6]);
    h.min = [b[0], b[1], b[2]];
    h.max = [b[3], b[4], b[5]];
    match scale_offset {
        Some((s, o)) => {
            h.scale = s;
            h.offset = o;
        }
        None => {
            let s = if crs.is_angular() { 1e-7 } else { 0.001 };
            h.scale = [s, s, 0.001];
            h.offset = [super::round_offset(b[0], s), super::round_offset(b[1], s), super::round_offset(b[2], 0.001)];
        }
    }
    h.point_record_length = super::las::standard_record_length(h.point_format) as u16;
    h
}

#[cfg(test)]
mod tests {
    use super::open_points;

    #[test]
    fn directory_inputs_report_that_a_point_cloud_file_is_required() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["Downloads", "directory.las", "directory.laz", "directory.copc.laz", "directory.ply", "directory.e57", "directory.zip"]
        {
            let path = temp.path().join(name);
            std::fs::create_dir(&path).unwrap();
            let error = open_points(path.to_str().unwrap()).unwrap_err();
            assert!(matches!(error, crate::Error::InvalidArgument(_)), "{name}: {error:?}");
            let message = error.to_string();
            assert!(message.contains("directory") && message.contains("point-cloud file"), "{name}: {message}");
            assert!(message.contains(path.to_str().unwrap()), "{name}: {message}");
            assert!(!message.contains("denied") && !message.contains("os error"), "{name}: {message}");
        }
        let missing = temp.path().join("missing.las");
        let error = open_points(missing.to_str().unwrap()).unwrap_err();
        assert!(matches!(error, crate::Error::Io(ref e) if e.kind() == std::io::ErrorKind::NotFound), "{error:?}");
    }

    #[test]
    fn source_read_at_rejects_ranges_past_source_length_before_allocating() {
        let mut source = super::Source::Memory(std::io::Cursor::new(vec![10, 20, 30, 40]));
        assert_eq!(source.read_at(1, 2).unwrap(), vec![20, 30]);
        // Requesting 64 MiB from a 4-byte source fails as InvalidData before allocation.
        let err = source.read_at(0, 64 << 20).unwrap_err();
        assert!(matches!(err, crate::Error::InvalidData(_)), "expected InvalidData, got: {err:?}");
        // Offset + len overflow is rejected as InvalidData.
        let err = source.read_at(u64::MAX - 2, 10).unwrap_err();
        assert!(matches!(err, crate::Error::InvalidData(_)), "expected InvalidData on overflow, got: {err:?}");
    }
}
