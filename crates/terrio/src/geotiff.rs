// Written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/gtiff/gtiffdataset_read.cpp, gt_wkt_srs.cpp
//   libtiff 4.7.1 (bundled with GDAL v3.12.1):
//     frmts/gtiff/libtiff/tif_dirread.c
//     frmts/gtiff/libtiff/tif_codec.c
// No code is translated from these sources.

//! Reads a GeoTIFF's georeferencing tags directly, to fill in what the raster driver misses:
//! `ModelTransformationTag` geotransforms, user-defined projected CRSs (common in NASA products)
//! and `GDAL_NODATA`.

use std::io::{Read, Seek, SeekFrom};

const MODEL_PIXEL_SCALE: u16 = 33550;
const MODEL_TIEPOINT: u16 = 33922;
const MODEL_TRANSFORMATION: u16 = 34264;
const GEO_KEY_DIRECTORY: u16 = 34735;
const GEO_DOUBLE_PARAMS: u16 = 34736;
const GEO_ASCII_PARAMS: u16 = 34737;
const GDAL_METADATA: u16 = 42112;
const GDAL_NODATA: u16 = 42113;
const PHOTOMETRIC: u16 = 262;
const RPC_COEFFICIENTS: u16 = 50844;

/// The georeferencing read from a GeoTIFF's first image.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct GeoTags {
    /// GDAL-style geotransform: `[x_origin, pixel_width, row_rotation, y_origin, col_rotation, pixel_height]`.
    pub geo_transform: Option<[f64; 6]>,
    /// The EPSG code of the CRS, from the GeoKeys or a sidecar.
    pub epsg: Option<u32>,
    /// The full CRS from the GeoKeys (an EPSG code with the registry's WKT, a user-defined CRS by
    /// its WKT or PROJ string, a PE citation) or a sidecar. It can retain an EPSG identifier that
    /// does not resolve to the same full definition in the registry.
    pub crs: Option<crate::raster::CrsInfo>,
    /// Dataset metadata items from the `GDAL_METADATA` tag.
    pub metadata: Vec<(String, String)>,
    /// Band metadata items from the `GDAL_METADATA` tag: `(band from 0, name, value)`.
    pub band_metadata: Vec<(usize, String, String)>,
    /// Descriptive properties, including TIFF photometric colors and GDAL role overrides.
    pub band_properties: Vec<crate::BandMetadata>,
    /// Named metadata domains of the dataset and bands from the `.aux.xml` sidecar (see
    /// [`crate::RasterDataset::metadata_domains`]).
    pub metadata_domains: Vec<crate::dataset::MetadataDomain>,
    /// TIFF palette converted from UInt16 channels to Byte RGBA.
    pub color_table: Vec<[u8; 4]>,
    /// Whether the raster type is `RasterPixelIsPoint`.
    pub pixel_is_point: bool,
    /// The `GDAL_NODATA` value.
    pub nodata: Option<f64>,
    /// The exact value of a 64-bit integer GDAL_NODATA tag, before conversion to metadata f64.
    pub integer_nodata: Option<i128>,
    /// One-based nodata overrides from PAM.
    pub band_nodata: Vec<(usize, f64)>,
    /// For palette images, the file offsets of the `PhotometricInterpretation` values, in every
    /// image (overviews included).
    pub palette_photometric_offsets: Vec<u64>,
    /// Whether the file is little-endian.
    pub little_endian: bool,
    /// Ground control points: the tie points of a file without a pixel scale or transformation
    /// matrix, as GDAL reads them.
    pub gcps: Vec<crate::Gcp>,
    /// A GeoKeys projection method terrio cannot read (or whose parameters are incomplete),
    /// which left the raster without CRS: warned of by [`GeoTags::warn_unreadable`].
    pub unreadable_method: Option<u16>,
    /// The 92 values of the `RPCCoefficientTag`.
    pub rpc: Option<Vec<f64>>,
    /// Why libtiff cannot read the first image's directory, so that GDAL cannot open the file:
    /// a structural tag whose type or count it cannot read (see [`structural_tag_problem`]).
    pub unreadable_structure: Option<String>,
    /// The baseline TIFF tags GDAL lists as `TIFFTAG_*` dataset metadata (`TIFFTAG_SOFTWARE`,
    /// `TIFFTAG_XRESOLUTION`...), formatted as GDAL formats them.
    pub tiff_tag_items: Vec<(String, String)>,
    /// The `OVERVIEW_RESAMPLING` item of the `IMAGE_STRUCTURE` domain (COGs), which GDAL reports
    /// as the `RESAMPLING` metadata of overview bands.
    pub overview_resampling: Option<String>,
}

/// The structural tags libtiff's `TIFFReadDirectory` reads first, and fails the directory on
/// when it cannot (`TIFFFetchNormalTag(tif, dp, 0)`, without recovery; GDAL 3.12.1's libtiff
/// 4.7): their names, and whether they hold one value (`TIFF_SETGET_UINT16` and `_UINT32`;
/// ExtraSamples is an array).
const STRUCTURAL_TAGS: [(u16, &str, bool); 10] = [
    (256, "ImageWidth", true),
    (257, "ImageLength", true),
    (32997, "ImageDepth", true),
    (322, "TileWidth", true),
    (323, "TileLength", true),
    (32998, "TileDepth", true),
    (284, "PlanarConfiguration", true),
    (278, "RowsPerStrip", true),
    (277, "SamplesPerPixel", true),
    (338, "ExtraSamples", false),
];

/// Why libtiff refuses a structural tag of type `typ` holding `count` values, as
/// `TIFFReadDirEntryShort`, `TIFFReadDirEntryLong` and `TIFFReadDirEntryShortArray` do: only
/// integer types (BYTE, SHORT, LONG, LONG8 and their signed forms) are read, and a single-valued
/// tag must hold exactly one value. `None` for other tags, and for readable ones.
fn structural_tag_problem(tag: u16, typ: u16, count: u64) -> Option<String> {
    let &(_, name, single) = STRUCTURAL_TAGS.iter().find(|(t, ..)| *t == tag)?;
    if !matches!(typ, 1 | 3 | 4 | 6 | 8 | 9 | 16 | 17) {
        return Some(format!("incompatible type {typ} for \"{name}\""));
    }
    if single && count != 1 {
        return Some(format!("incorrect count {count} for \"{name}\""));
    }
    None
}

impl GeoTags {
    /// An error when libtiff cannot read the first image's directory (see
    /// [`GeoTags::unreadable_structure`]): such a file is refused at open, as GDAL refuses it.
    pub(crate) fn check_structure(&self) -> crate::Result<()> {
        match &self.unreadable_structure {
            Some(problem) => Err(crate::Error::InvalidData(format!("TIFF directory: {problem}"))),
            None => Ok(()),
        }
    }
}

/// The compressions libtiff has a codec for (`_TIFFBuiltinCODECS`, GDAL 3.12.1's libtiff 4.7),
/// and the JPEG XL ones GDAL registers with it: GDAL opens no image of another, whatever its build.
const LIBTIFF_CODECS: [u16; 23] =
    [1, 2, 3, 4, 5, 6, 7, 8, 32766, 32771, 32773, 32809, 32909, 32946, 34661, 34676, 34677, 34887, 34925, 50000, 50001, 50002, 52546];

/// GDAL's checks of an image's tags before it reads a band (`GTiffDataset::OpenOffset`), made
/// before terrio does any work per band: a compression no codec decodes, and tiles of more than
/// 2^31 - 1 pixels a side, refused with GDAL's errors. A file declaring thousands of samples per
/// pixel besides is refused in no time, as GDAL refuses it.
pub(crate) fn check_open<R: Read + Seek>(
    dec: &mut tiff::decoder::Decoder<R>,
    tiff_err: impl Fn(tiff::TiffError) -> crate::Error,
) -> crate::Result<()> {
    let compression = dec.find_tag_unsigned::<u16>(tiff::tags::Tag::Compression).map_err(tiff_err)?.unwrap_or(1);
    if !LIBTIFF_CODECS.contains(&compression) {
        // `GTIFFGetCompressionMethodName`: the codes GDAL names without a codec for them.
        let codec = match compression {
            32908 => "PIXARFILM".to_string(),
            32947 => "DCS".to_string(),
            34712 => "JP2000".to_string(),
            code => format!("of code {code}"),
        };
        return Err(crate::Error::InvalidData(format!("Cannot open TIFF file due to missing codec {codec}.")));
    }
    if dec.get_chunk_type() == tiff::decoder::ChunkType::Tile {
        let (w, h) = dec.chunk_dimensions();
        if w > i32::MAX as u32 || h > i32::MAX as u32 {
            return Err(crate::Error::InvalidData(format!("Too large block size: {w} x {h}")));
        }
    }
    Ok(())
}

/// `GTIFFGetCompressionMethodName` (GDAL 3.13.3): the name GDAL reports as the `COMPRESSION` item
/// of the `IMAGE_STRUCTURE` domain for a TIFF compression code. `None` for uncompressed images
/// (code 1), which GDAL reports without a `COMPRESSION` item, and for codes it does not name.
pub(crate) fn compression_name(code: u16) -> Option<&'static str> {
    Some(match code {
        1 => return None,
        2 => "CCITTRLE",
        3 => "CCITTFAX3",
        4 => "CCITTFAX4",
        5 => "LZW",
        6 => "OJPEG",
        7 => "JPEG",
        8 | 32946 => "DEFLATE",
        9 => "T85",
        10 => "T43",
        32766 => "NEXT",
        32771 => "CCITTRLEW",
        32773 => "PACKBITS",
        32809 => "THUNDERSCAN",
        32895 => "IT8CTPAD",
        32896 => "IT8LW",
        32897 => "IT8MP",
        32898 => "IT8BL",
        32908 => "PIXARFILM",
        32909 => "PIXARLOG",
        32947 => "DCS",
        34661 => "JBIG",
        34676 => "SGILOG",
        34677 => "SGILOG24",
        34712 => "JP2000",
        34887 => "LERC",
        34925 => "LZMA",
        50000 => "ZSTD",
        50001 => "WEBP",
        50002 | 52546 => "JXL",
        _ => return None,
    })
}

impl GeoTags {
    /// The geotransform of the pixels' corners: PixelIsPoint tie points refer to pixel centres,
    /// shifted by half a pixel as GDAL does. Rotated and south-up geotransforms included.
    pub(crate) fn corner_geo_transform(&self) -> Option<[f64; 6]> {
        let gt = self.geo_transform?;
        if !self.pixel_is_point {
            return Some(gt);
        }
        Some([gt[0] - (gt[1] * 0.5 + gt[2] * 0.5), gt[1], gt[2], gt[3] - (gt[4] * 0.5 + gt[5] * 0.5), gt[4], gt[5]])
    }
}

/// One TIFF tag's raw values.
enum Values {
    Shorts(Vec<u16>),
    Doubles(Vec<f64>),
    Ascii(String),
    /// GeoAsciiParamsTag, kept as bytes: its keys' offsets count bytes, which decoding invalid
    /// UTF-8 to U+FFFD would shift.
    Bytes(Vec<u8>),
}

/// The ASCII baseline tags GDAL reports as `TIFFTAG_*` metadata, in its order.
const ASCII_TAGS: [(u16, &str); 7] = [
    (269, "TIFFTAG_DOCUMENTNAME"),
    (270, "TIFFTAG_IMAGEDESCRIPTION"),
    (305, "TIFFTAG_SOFTWARE"),
    (306, "TIFFTAG_DATETIME"),
    (315, "TIFFTAG_ARTIST"),
    (316, "TIFFTAG_HOSTCOMPUTER"),
    (33432, "TIFFTAG_COPYRIGHT"),
];
const X_RESOLUTION: u16 = 282;
const Y_RESOLUTION: u16 = 283;
const RESOLUTION_UNIT: u16 = 296;
const MIN_SAMPLE_VALUE: u16 = 280;
const MAX_SAMPLE_VALUE: u16 = 281;

/// The most images (IFDs) looked at for palette images.
const MAX_IFDS: usize = 1024;

/// Reads the georeferencing tags of a TIFF file's first image. Returns `None` when the file is not
/// a TIFF.
pub(crate) fn read_geo_tags(path: &std::path::Path) -> Option<GeoTags> {
    read_geo_tags_from(crate::vfs::NearSeek::new(std::fs::File::open(path).ok()?))
}

/// Refuses a file whose first bytes show a TIFF when the process-wide raster allow-list leaves out
/// the GTiff driver, before a reader of its tags opens it (`read_gcps`, `ops::rpc::read_rpc`,
/// `open_raster_with_tiff_limits`, `ops::overview::delete_overviews`), as a de-registered GDAL
/// driver opens no file. `shown` names it in the refusal. Other files are left to the reader,
/// which reads no TIFF from them.
pub(crate) fn check_tiff_allowed(path: &std::path::Path, shown: &str) -> crate::Result<()> {
    let mut head = [0u8; 4];
    let n = std::fs::File::open(path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    if crate::formats::sniff(&head[..n]) == Some("GTIFF") {
        crate::formats::check_driver_allowed("GTiff", shown, crate::formats::Kind::Raster)?;
    }
    Ok(())
}

/// Result of reading TIFF georeferencing tags over range requests for a remote location.
#[cfg(remote)]
pub(crate) struct RemoteGeoTags {
    pub tags: Option<GeoTags>,
    pub in_zip: bool,
}

#[cfg(remote)]
enum RemoteTagReader {
    Http(crate::http::RangeReader),
    #[cfg(not(target_family = "wasm"))]
    Zip(Box<crate::vsi::sozip::MemberReader>),
}

#[cfg(remote)]
impl RemoteTagReader {
    fn changed(&self) -> bool {
        match self {
            Self::Http(r) => r.changed(),
            #[cfg(not(target_family = "wasm"))]
            Self::Zip(r) => r.changed(),
        }
    }
}

#[cfg(remote)]
impl Read for RemoteTagReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Http(r) => r.read(buf),
            #[cfg(not(target_family = "wasm"))]
            Self::Zip(r) => r.read(buf),
        }
    }
}

#[cfg(remote)]
impl Seek for RemoteTagReader {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match self {
            Self::Http(r) => r.seek(pos),
            #[cfg(not(target_family = "wasm"))]
            Self::Zip(r) => r.seek(pos),
        }
    }
}

#[derive(Debug)]
struct TiffTagParseError(&'static str);

impl std::fmt::Display for TiffTagParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TiffTagParseError {}

fn tiff_tag_parse_error(message: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, TiffTagParseError(message))
}

#[cfg(remote)]
fn is_tiff_tag_parse_error(err: &std::io::Error) -> bool {
    err.get_ref().is_some_and(|e| e.is::<TiffTagParseError>())
}

#[cfg(remote)]
fn remote_changed_error() -> crate::Error {
    crate::Error::Http("the remote file changed while it was being read".into())
}

/// Reads the georeferencing tags of a remote HTTP/S3 TIFF, `/vsisubfile/` slice, or
/// seekable remote `/vsizip/` member via range requests without downloading the whole file or
/// decoding pixel sample formats. Returns `Ok(None)` for local paths, local-backed subfiles,
/// missing or directory ZIP selectors, or non-seekable archive members so callers fall back to
/// [`crate::vfs::resolve`].
#[cfg(remote)]
pub(crate) fn read_remote_geo_tags(path: &str) -> crate::Result<Option<RemoteGeoTags>> {
    let loc = crate::vfs::Location::parse(path);
    let is_direct_remote = matches!(loc, crate::vfs::Location::Url(_) | crate::vfs::Location::S3 { .. });
    let (mut reader, in_zip): (RemoteTagReader, bool) = match &loc {
        crate::vfs::Location::Url(_) | crate::vfs::Location::S3 { .. } => {
            let remote = loc.remote().ok_or_else(|| crate::Error::InvalidArgument(format!("'{path}' is not remote")))?;
            (RemoteTagReader::Http(crate::http::RangeReader::open(&remote)?), false)
        }
        #[cfg(not(target_family = "wasm"))]
        crate::vfs::Location::Zip { archive, inner: Some(inner) } if archive.is_remote() => {
            let member = match crate::vsi::sozip::open_vfs_member(archive, inner.trim_start_matches('/')) {
                Ok(Some(member)) => member,
                Ok(None) => return Ok(None),
                Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            (RemoteTagReader::Zip(Box::new(member)), true)
        }
        #[cfg(not(target_family = "wasm"))]
        crate::vfs::Location::Subfile { .. } => {
            let (base, offset, length) = loc.flatten_subfile()?;
            match base {
                crate::vfs::Location::Url(_) | crate::vfs::Location::S3 { .. } => {
                    let remote = base.remote().ok_or_else(|| crate::Error::InvalidArgument(format!("'{path}' is not remote")))?;
                    (
                        RemoteTagReader::Http(crate::http::RangeReader::open_subfile(
                            &remote,
                            offset,
                            length,
                            crate::http::HttpOptions::from_env(),
                        )?),
                        false,
                    )
                }
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    let want = if is_direct_remote { crate::http::FIRST_READ as usize } else { 4 };
    let mut head = vec![0u8; want];
    let mut n = 0;
    while n < head.len() {
        match reader.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(err) => {
                if reader.changed() {
                    return Err(remote_changed_error());
                }
                #[cfg(not(target_family = "wasm"))]
                if in_zip && crate::vsi::sozip::is_sozip_index_error(&err) {
                    return Ok(None);
                }
                return Err(err.into());
            }
        }
    }
    let file_len = reader.seek(SeekFrom::End(0))?;
    // Match `vfs`: only direct remote downloads check filename vs header signature
    // (`/vsisubfile/` slices can differ in format from the outer container's filename).
    if is_direct_remote {
        let name = crate::vfs::download_file_name(&loc.file_name());
        crate::formats::check_remote_head(&name, &loc.shown(), &head[..n], file_len)?;
    }
    if reader.changed() {
        return Err(remote_changed_error());
    }
    if crate::formats::sniff(&head[..n]) == Some("GTIFF") {
        crate::formats::check_driver_allowed("GTiff", path, crate::formats::Kind::Raster)?;
    } else {
        return Ok(Some(RemoteGeoTags { tags: None, in_zip }));
    }
    reader.seek(SeekFrom::Start(0))?;
    let tags = match read_first_geo_tags_from(&mut reader) {
        Ok(tags) => tags,
        Err(err) => {
            if reader.changed() {
                return Err(remote_changed_error());
            }
            #[cfg(not(target_family = "wasm"))]
            if in_zip && crate::vsi::sozip::is_sozip_index_error(&err) {
                return Ok(None);
            }
            if is_tiff_tag_parse_error(&err)
                || (err.kind() == std::io::ErrorKind::UnexpectedEof && reader.stream_position().is_ok_and(|pos| pos >= file_len))
            {
                None
            } else {
                return Err(err.into());
            }
        }
    };
    if reader.changed() {
        return Err(remote_changed_error());
    }
    Ok(Some(RemoteGeoTags { tags, in_zip }))
}

/// Reads the georeferencing tags of a TIFF stream's first image, and finds the palette images
/// among its readable images. Returns `None` when the stream is not a TIFF or its first image
/// cannot be read. Later directory failures retain the collected metadata; use
/// `try_read_geo_tags_from` when any directory read failure must be reported.
pub(crate) fn read_geo_tags_from<R: Read + Seek>(f: R) -> Option<GeoTags> {
    read_geo_tags_impl::<true, _>(f, false, ImageScope::BestEffort).ok().flatten()
}

/// Reads TIFF metadata while preserving read and seek failures for lazy opens.
pub(crate) fn try_read_geo_tags_from<R: Read + Seek>(f: R) -> std::io::Result<Option<GeoTags>> {
    read_geo_tags_impl::<true, _>(f, false, ImageScope::All)
}

/// [`try_read_geo_tags_from`] with the CRS reduced to the EPSG code the GeoKeys name, without the
/// CRS engine (see [`apply_geokeys`]).
pub(crate) fn try_read_geo_tags_epsg_only<R: Read + Seek>(f: R) -> std::io::Result<Option<GeoTags>> {
    read_geo_tags_impl::<false, _>(f, false, ImageScope::All)
}

/// First-image metadata for inventory, without reading the next-directory pointer or later IFDs.
pub(crate) fn read_first_geo_tags_from<R: Read + Seek>(f: R) -> std::io::Result<Option<GeoTags>> {
    read_geo_tags_impl::<true, _>(f, false, ImageScope::First)
}

/// Comparison-only TIFF metadata; ordinary lazy opens avoid its out-of-line reads.
pub(crate) fn read_compare_geo_tags(path: &std::path::Path) -> Option<GeoTags> {
    read_geo_tags_impl::<true, _>(crate::vfs::NearSeek::new(std::fs::File::open(path).ok()?), true, ImageScope::BestEffort).ok().flatten()
}

enum ImageScope {
    /// Read only the base image's tags, without requiring a trailing directory pointer.
    First,
    /// Require the complete image chain for lazy decoding.
    All,
    /// Keep collected metadata if a later directory cannot be read.
    BestEffort,
}

fn read_geo_tags_impl<const ENGINE: bool, R: Read + Seek>(
    mut f: R,
    compare_metadata: bool,
    images: ImageScope,
) -> std::io::Result<Option<GeoTags>> {
    let mut header = [0u8; 16];
    f.read_exact(&mut header[..8])?;
    let le = match &header[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Ok(None),
    };
    let u16_at = |b: &[u8]| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) };
    let u32_at = |b: &[u8]| {
        let a = [b[0], b[1], b[2], b[3]];
        if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
    };
    let u64_at = |b: &[u8]| {
        let a: [u8; 8] = b[..8].try_into().unwrap_or_default();
        if le { u64::from_le_bytes(a) } else { u64::from_be_bytes(a) }
    };
    let big = match u16_at(&header[2..4]) {
        42 => false,
        43 => true,
        _ => return Ok(None),
    };
    let ifd_offset = if big {
        f.read_exact(&mut header[8..16])?;
        u64_at(&header[8..16])
    } else {
        u32_at(&header[4..8]) as u64
    };

    f.seek(SeekFrom::Start(ifd_offset))?;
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
    let mut entries = vec![0u8; count.min(4096) as usize * entry_len];
    f.read_exact(&mut entries)?;

    let mut tags: Vec<(u16, Values)> = Vec::new();
    let mut palette_offset = None;
    let mut unreadable_structure = None;
    let mut structural_seen: Vec<u16> = Vec::new();
    for e in entries.chunks(entry_len) {
        let tag = u16_at(&e[0..2]);
        // The first entry of each structural tag (libtiff ignores duplicates).
        if STRUCTURAL_TAGS.iter().any(|(t, ..)| *t == tag) && !structural_seen.contains(&tag) {
            structural_seen.push(tag);
            let count = if big { u64_at(&e[4..12]) } else { u32_at(&e[4..8]) as u64 };
            if unreadable_structure.is_none() {
                unreadable_structure = structural_tag_problem(tag, u16_at(&e[2..4]), count);
            }
        }
        if tag == PHOTOMETRIC && u16_at(&e[2..4]) == 3 {
            let value = &e[if big { 12 } else { 8 }..];
            if u16_at(value) == 3 {
                let entry_start = f.stream_position()? - entries.len() as u64;
                let index = (e.as_ptr() as usize - entries.as_ptr() as usize) as u64;
                palette_offset = Some(entry_start + index + if big { 12 } else { 8 });
            }
        }
        if !matches!(
            tag,
            PHOTOMETRIC
                | 258
                | 259
                | 277
                | 284
                | 320
                | 332
                | 338
                | 339
                | MODEL_PIXEL_SCALE
                | MODEL_TIEPOINT
                | MODEL_TRANSFORMATION
                | GEO_KEY_DIRECTORY
                | GEO_DOUBLE_PARAMS
                | GEO_ASCII_PARAMS
                | GDAL_METADATA
                | GDAL_NODATA
                | RPC_COEFFICIENTS
                | 269
                | 270
                | 305
                | 306
                | 315
                | 316
                | 33432
                | X_RESOLUTION
                | Y_RESOLUTION
                | RESOLUTION_UNIT
                | MIN_SAMPLE_VALUE
                | MAX_SAMPLE_VALUE
        ) {
            continue;
        }
        if !compare_metadata
            && (ASCII_TAGS.iter().any(|(extra, _)| *extra == tag)
                || matches!(tag, X_RESOLUTION | Y_RESOLUTION | RESOLUTION_UNIT | MIN_SAMPLE_VALUE | MAX_SAMPLE_VALUE))
        {
            continue;
        }
        let typ = u16_at(&e[2..4]);
        let (n, inline, value_bytes) =
            if big { (u64_at(&e[4..12]), &e[12..20], 8usize) } else { (u32_at(&e[4..8]) as u64, &e[8..12], 4usize) };
        let size = match typ {
            2 => 1,  // ASCII
            3 => 2,  // SHORT
            5 => 8,  // RATIONAL
            12 => 8, // DOUBLE
            _ => continue,
        };
        let len =
            usize::try_from(n).ok().and_then(|n| n.checked_mul(size)).ok_or_else(|| tiff_tag_parse_error("TIFF tag length overflow"))?;
        if len > 1 << 24 {
            continue;
        }
        let data = if len <= value_bytes {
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
        let values = match typ {
            2 if tag == GEO_ASCII_PARAMS => Values::Bytes(data),
            2 => Values::Ascii(String::from_utf8_lossy(&data).trim_end_matches('\0').to_string()),
            3 => Values::Shorts(data.chunks(2).map(u16_at).collect()),
            // A zero denominator gives a non-finite value, which is not reported.
            5 => Values::Doubles(data.as_chunks::<8>().0.iter().map(|c| f64::from(u32_at(&c[..4])) / f64::from(u32_at(&c[4..]))).collect()),
            _ => Values::Doubles(data.chunks(8).map(|c| f64::from_bits(u64_at(c))).collect()),
        };
        tags.push((tag, values));
    }
    // The other images: overviews and masks.
    let mut palette_offsets: Vec<u64> = palette_offset.into_iter().collect();
    if !matches!(images, ImageScope::First) {
        let chain = (|| -> std::io::Result<()> {
            let mut seen = vec![ifd_offset];
            skip_remaining_ifd_entries(&mut f, count, entry_len)?;
            let mut next = read_offset(&mut f, big, le)?;
            while next != 0 && seen.len() < MAX_IFDS && !seen.contains(&next) {
                let offset = next;
                seen.push(offset);
                next = palette_offset_in_ifd(&mut f, offset, big, le, &mut palette_offsets)?;
            }
            Ok(())
        })();
        // BestEffort deliberately retains the collected metadata when the chain walk fails.
        if matches!(images, ImageScope::All) {
            chain?;
        }
    }

    let doubles = |t: u16| {
        tags.iter().find_map(|(k, v)| match v {
            Values::Doubles(d) if *k == t => Some(d.as_slice()),
            _ => None,
        })
    };
    let ascii = |t: u16| {
        tags.iter().find_map(|(k, v)| match v {
            Values::Ascii(s) if *k == t => Some(s.as_str()),
            _ => None,
        })
    };
    let geo_ascii = tags.iter().find_map(|(k, v)| match v {
        Values::Bytes(b) if *k == GEO_ASCII_PARAMS => Some(b.as_slice()),
        _ => None,
    });
    let keys = tags.iter().find_map(|(k, v)| match v {
        Values::Shorts(s) if *k == GEO_KEY_DIRECTORY => Some(s.as_slice()),
        _ => None,
    });

    let mut out = GeoTags { palette_photometric_offsets: palette_offsets, little_endian: le, unreadable_structure, ..Default::default() };
    let shorts = |tag: u16| {
        tags.iter().find_map(|(k, v)| match v {
            Values::Shorts(s) if *k == tag => Some(s.as_slice()),
            _ => None,
        })
    };
    let photometric = shorts(PHOTOMETRIC).and_then(|s| s.first()).copied().unwrap_or(1);
    let samples = shorts(277).and_then(|s| s.first()).copied().unwrap_or(1) as usize;
    let jpeg = shorts(259).and_then(|s| s.first()).copied() == Some(7);
    let base = match photometric {
        2 | 6 | 8 | 9 | 10 => 3,
        5 => 4,
        _ => 1,
    };
    // 8-bit CMYK that GDAL reads through libtiff's RGBA interface is read as RGBA here too
    // (`cog::reads_cmyk_as_rgba`, the same rule on the same tags): its bands are red, green, blue
    // and alpha.
    let first = |tag: u16, default: u16| shorts(tag).and_then(|s| s.first()).copied().unwrap_or(default);
    let bits = first(258, 1);
    let cmyk_as_rgba =
        photometric == 5 && bits == 8 && first(339, 1) == 1 && first(332, 1) == 1 && samples >= 4 && (first(284, 1) != 2 || samples == 4);
    // GDAL 3.12+ reads TIFFTAG_COLORMAP (tag 320) on palette and grayscale photometrics: a
    // GeoTIFF whose color table is written after pixels keeps PhotometricInterpretation=1 beside
    // ColorMap and GDAL_METADATA COLORINTERP=Palette. For PhotometricInterpretation=3 (Palette)
    // keep lenient acceptance of any non-empty table; for grayscale photometrics (0 | 1) require
    // the exact count `3 * (1 << bits)` matching libtiff so stray tags are ignored.
    if matches!(photometric, 0 | 1 | 3)
        && let Some(map) = shorts(320)
        && ((photometric == 3 && map.len() >= 3) || (bits <= 16 && map.len() == 3 * (1usize << bits)))
    {
        out.color_table = decode_color_map(map);
    }
    out.band_properties = (0..if cmyk_as_rgba { 4 } else { samples })
        .map(|i| {
            let color = match (photometric, i) {
                (5, 0) if cmyk_as_rgba => "Red",
                (5, 1) if cmyk_as_rgba => "Green",
                (5, 2) if cmyk_as_rgba => "Blue",
                (5, 3) if cmyk_as_rgba => "Alpha",
                (0 | 1 | 3, 0) if !out.color_table.is_empty() => "Palette",
                (0 | 1, 0) => "Gray",
                (2, 0) => "Red",
                (2, 1) => "Green",
                (2, 2) => "Blue",
                (6, 0) if jpeg => "Red",
                (6, 1) if jpeg => "Green",
                (6, 2) if jpeg => "Blue",
                (6, 0) => "YCbCr_Y",
                (6, 1) => "YCbCr_Cb",
                (6, 2) => "YCbCr_Cr",
                (5, 0) => "Cyan",
                (5, 1) => "Magenta",
                (5, 2) => "Yellow",
                (5, 3) => "Black",
                (3, 0) => "Palette",
                _ if i >= base && shorts(338).and_then(|v| v.get(i - base)).is_some_and(|v| matches!(v, 1 | 2)) => "Alpha",
                _ => "Undefined",
            };
            crate::BandMetadata { color_interp: Some(color.into()), ..Default::default() }
        })
        .collect();
    if let Some(xml) = ascii(GDAL_METADATA) {
        for item in crate::drivers::gtiff_write::gdal_metadata_items(xml) {
            let Some(i) = item.attr("sample").and_then(|s| s.parse::<usize>().ok()) else { continue };
            let Some(band) = out.band_properties.get_mut(i) else { continue };
            if item.attr("domain").is_some() {
                continue;
            }
            // The band properties GDAL writes as items with a role (`GDALMetadata` of the GTiff driver).
            match item.attr("role") {
                Some("colorinterp") => band.color_interp = Some(color_interpretation(&item.text).into()),
                Some("scale") => band.scale = item.text.trim().parse().ok(),
                Some("offset") => band.offset = item.text.trim().parse().ok(),
                Some("unittype") => band.unit = Some(crate::drivers::gtiff_write::xml_unescape(&item.text)),
                Some("description") => band.description = Some(crate::drivers::gtiff_write::xml_unescape(&item.text)),
                Some("rat") => {
                    if let Some(el) = item.child("GDALRasterAttributeTable") {
                        match crate::rat::parse_rat_xml(el) {
                            Ok(Some(rat)) => band.rat = Some(rat),
                            Ok(None) => {}
                            Err(err) => crate::warnings::warn(err.to_string()),
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let has_scale = doubles(MODEL_PIXEL_SCALE).is_some_and(|s| s.len() >= 2);
    if let Some(tie) = doubles(MODEL_TIEPOINT).filter(|t| t.len() >= 6)
        && doubles(MODEL_TRANSFORMATION).is_none()
        && (tie.len() > 6 || !has_scale)
    {
        out.gcps = tie
            .as_chunks::<6>()
            .0
            .iter()
            .enumerate()
            .map(|(i, t)| crate::Gcp { id: (i + 1).to_string(), info: String::new(), pixel: t[0], line: t[1], x: t[3], y: t[4], z: t[5] })
            .collect();
    }
    if let Some(m) = doubles(MODEL_TRANSFORMATION).filter(|m| m.len() >= 8) {
        out.geo_transform = Some([m[3], m[0], m[1], m[7], m[4], m[5]]);
    } else if let (Some(scale), Some(tie)) = (doubles(MODEL_PIXEL_SCALE), doubles(MODEL_TIEPOINT))
        && scale.len() >= 2
        && tie.len() == 6
    {
        let (i, j, x, y) = (tie[0], tie[1], tie[3], tie[4]);
        // A negative Y scale is taken as positive, as GDAL does: the image is north-up.
        let sy = scale[1].abs();
        out.geo_transform = Some([x - i * scale[0], scale[0], 0.0, y + j * sy, 0.0, -sy]);
    }
    if compare_metadata {
        for (tag, name) in ASCII_TAGS {
            if let Some(v) = ascii(tag) {
                out.tiff_tag_items.push((name.to_string(), v.to_string()));
            }
        }
        let first = |t: u16| doubles(t).and_then(|d| d.first()).copied();
        if let (Some(x), Some(y)) = (first(X_RESOLUTION), first(Y_RESOLUTION))
            && x.is_finite()
            && y.is_finite()
        {
            // libtiff holds resolutions as floats.
            let g8 = |v: f64| crate::drivers::common::fmt_g(f64::from(v as f32), 8);
            out.tiff_tag_items.push(("TIFFTAG_XRESOLUTION".into(), g8(x)));
            out.tiff_tag_items.push(("TIFFTAG_YRESOLUTION".into(), g8(y)));
            let unit = shorts(RESOLUTION_UNIT).and_then(|s| s.first()).copied().unwrap_or(2);
            let name = match unit {
                1 => "unitless",
                2 => "pixels/inch",
                3 => "pixels/cm",
                _ => "unknown",
            };
            out.tiff_tag_items.push(("TIFFTAG_RESOLUTIONUNIT".into(), format!("{unit} ({name})")));
        }
        for (tag, name) in [(MIN_SAMPLE_VALUE, "TIFFTAG_MINSAMPLEVALUE"), (MAX_SAMPLE_VALUE, "TIFFTAG_MAXSAMPLEVALUE")] {
            if let Some(v) = shorts(tag).and_then(|s| s.first()) {
                out.tiff_tag_items.push((name.to_string(), v.to_string()));
            }
        }
        out.overview_resampling = ascii(GDAL_METADATA).and_then(|xml| {
            crate::drivers::gtiff_write::gdal_metadata_items(xml)
                .into_iter()
                .find(|i| i.attr("domain") == Some("IMAGE_STRUCTURE") && i.attr("name") == Some("OVERVIEW_RESAMPLING"))
                .map(|i| i.text.trim().to_string())
        });
    }
    out.rpc = doubles(RPC_COEFFICIENTS).filter(|v| v.len() == 92).map(<[f64]>::to_vec);
    let first = |tag: u16| shorts(tag).and_then(|s| s.first()).copied();
    // The nodata of 64-bit integer samples is the integer `strtoll` or `strtoull` reads at the
    // start of the text, as GDAL 3.12.1 reads it (`GTiffDataset::OpenOffset`, for 33 to 64 bits
    // of SampleFormat 2 or 1, libtiff's default): `9.2233720368547758e+18`, which GDAL writes for
    // 2^63 given as a double, is 9. Other samples take the text as a number.
    let raw_nodata = ascii(GDAL_NODATA).filter(|s| !s.is_empty());
    out.integer_nodata = raw_nodata.and_then(|s| match (first(258).unwrap_or(1), first(339).unwrap_or(1)) {
        (33..=64, 2) => Some(i128::from(c_strtoll(s))),
        (33..=64, 1) => Some(i128::from(c_strtoull(s))),
        _ => None,
    });
    out.nodata = out.integer_nodata.map(|v| v as f64).or_else(|| raw_nodata.and_then(|s| parse_nodata(s.trim())));
    // GDAL rounds the nodata value of Float32 bands to Float32, so that it equals the samples
    // written with it (-9999.1 is -9999.099609375).
    if first(258) == Some(32) && first(339) == Some(3) {
        out.nodata = out.nodata.map(|v| v as f32 as f64);
    }
    out.metadata = ascii(GDAL_METADATA).map(crate::drivers::gtiff_write::parse_gdal_metadata).unwrap_or_default();
    out.band_metadata = ascii(GDAL_METADATA).map(crate::drivers::gtiff_write::parse_gdal_band_metadata).unwrap_or_default();
    // Expose default-domain items alongside the band's descriptive roles. Lazy
    // headers and eager reads both carry band_properties into output datasets.
    for (index, name, value) in &out.band_metadata {
        if let Some(band) = out.band_properties.get_mut(*index) {
            band.items.push((name.clone(), value.clone()));
        }
    }

    if let Some(keys) = keys {
        apply_geokeys::<ENGINE>(&mut out, keys, doubles(GEO_DOUBLE_PARAMS), geo_ascii);
    }
    // Raster type is a GeoKey, exposed as dataset metadata by GDAL.
    out.metadata.retain(|(k, _)| k != "AREA_OR_POINT");
    if keys.and_then(|k| k.get(4..)).is_some_and(|entries| entries.as_chunks::<4>().0.iter().any(|k| k[0] == 1025)) {
        out.metadata.push(("AREA_OR_POINT".into(), if out.pixel_is_point { "Point" } else { "Area" }.into()));
    }
    if out.pixel_is_point {
        // GCPs of PixelIsPoint files refer to pixel centres, as GDAL reads them.
        for g in &mut out.gcps {
            g.pixel += 0.5;
            g.line += 0.5;
        }
    }
    Ok(Some(out))
}

/// Canonical GDAL band roles; unknown metadata roles map to Undefined as GDAL does.
pub(crate) fn color_interpretation(value: &str) -> &'static str {
    const NAMES: &[&str] = &[
        "Undefined",
        "Gray",
        "Palette",
        "Red",
        "Green",
        "Blue",
        "Alpha",
        "Hue",
        "Saturation",
        "Lightness",
        "Cyan",
        "Magenta",
        "Yellow",
        "Black",
        "YCbCr_Y",
        "YCbCr_Cb",
        "YCbCr_Cr",
        "Pan",
        "Coastal",
        "RedEdge",
        "NIR",
        "SWIR",
        "MWIR",
        "LWIR",
        "TIR",
        "OtherIR",
        "IR_Reserved_1",
        "IR_Reserved_2",
        "IR_Reserved_3",
        "IR_Reserved_4",
        "SAR_Ka",
        "SAR_K",
        "SAR_Ku",
        "SAR_X",
        "SAR_C",
        "SAR_S",
        "SAR_L",
        "SAR_P",
        "SAR_Reserved_1",
        "SAR_Reserved_2",
    ];
    NAMES.iter().copied().find(|name| name.eq_ignore_ascii_case(value.trim())).unwrap_or("Undefined")
}

/// The CRS of a GeoKey directory and its double and ASCII parameters (as stored in GeoTIFF tags
/// or LAS `LASF_Projection` records).
pub(crate) fn crs_from_geokeys(keys: &[u16], doubles: Option<&[f64]>, ascii: Option<&[u8]>) -> crate::raster::CrsInfo {
    let mut out = GeoTags::default();
    apply_geokeys::<true>(&mut out, keys, doubles, ascii);
    out.warn_unreadable("GeoKeys");
    out.crs_info()
}

/// Sets the CRS (and the raster type) of `out` from a GeoKey directory, as GDAL reads it (see
/// `terrio_crs::geokeys::read`). Without the CRS engine (`ENGINE` false), only the EPSG code of
/// ProjectedCSTypeGeoKey or GeographicTypeGeoKey: no user-defined CRS, no vertical CRS.
fn apply_geokeys<const ENGINE: bool>(out: &mut GeoTags, keys: &[u16], doubles: Option<&[f64]>, ascii: Option<&[u8]>) {
    let short_key = |id: u16| keys.get(4..)?.chunks(4).find(|k| k.len() == 4 && k[0] == id && k[1] == 0).map(|k| k[3]);
    out.pixel_is_point = short_key(1025) == Some(2);
    if !ENGINE {
        let code = |c: Option<u16>| c.filter(|c| *c != 0 && *c != 32767).map(u32::from);
        out.epsg = code(short_key(3072)).or_else(|| if short_key(1024) == Some(2) { code(short_key(2048)) } else { None });
        return;
    }
    let read = crate::crs::SpatialRef::read_geokeys(keys, doubles.unwrap_or_default(), ascii.unwrap_or_default());
    out.unreadable_method = read.unsupported_method;
    if let Some(crs) = read.crs {
        out.epsg = crs.epsg;
        out.crs = Some(crate::raster::CrsInfo { epsg: crs.epsg, wkt: crs.wkt, proj4: crs.proj4 });
    }
}

impl GeoTags {
    /// Takes the CRS of the `.aux.xml` sidecar of the file at `path`, when it holds one: it
    /// overrides the GeoKeys, as GDAL reads it (GDAL writes there the CRSs GeoKeys cannot hold).
    /// Returns whether the sidecar was read.
    pub(crate) fn apply_sidecar_crs(&mut self, path: &std::path::Path) -> bool {
        let Some(pam) = crate::drivers::common::read_pam(path) else {
            return false;
        };
        self.nodata = self.nodata.or(pam.dataset_nodata);
        self.band_nodata = pam.band_nodata;
        // The sidecar's color table, color interpretations, categories and RAT override the file's,
        // as GDAL reads them.
        for (band, table) in pam.band_color_table {
            if crate::drivers::common::pam_supports_color_table(crate::formats::RasterDriver::GTiff, band) {
                self.color_table = table;
                if let Some(properties) = self.band_properties.first_mut() {
                    properties.color_table.clear();
                    properties.color_interp = Some("Palette".into());
                }
            }
        }
        for (band, color) in pam.band_color_interp {
            if let Some(properties) = band.checked_sub(1).and_then(|i| self.band_properties.get_mut(i)) {
                properties.color_interp = Some(color);
            }
        }
        for (band, categories) in pam.band_categories {
            if let Some(properties) = band.checked_sub(1).and_then(|i| self.band_properties.get_mut(i)) {
                properties.categories = categories;
            }
        }
        for (band, rat) in pam.band_rat {
            if let Some(properties) = band.checked_sub(1).and_then(|i| self.band_properties.get_mut(i)) {
                properties.rat = Some(rat);
            }
        }
        // The sidecar's metadata items, descriptions, scales, offsets and units are set over the
        // `GDAL_METADATA` tag's, item by item, as GDAL reads them (GDAL 3.13.2, measured). The
        // tag's own band items (`band_metadata`) stay as the file holds them: stored statistics
        // read the sidecar's apart, unless sidecars are disabled.
        crate::drivers::common::apply_pam_metadata(
            &pam.metadata,
            &pam.band_properties,
            &mut self.metadata,
            &mut self.band_properties,
            &mut self.metadata_domains,
        );
        if let Some(crs) = pam.crs {
            self.epsg = crs.epsg;
            self.crs = Some(crs);
            self.unreadable_method = None;
        }
        true
    }

    /// Warns of a GeoKeys projection method that left the raster without CRS (see
    /// [`GeoTags::unreadable_method`]), once the sidecar had its chance to give one. `source`
    /// names the file in the warning.
    pub(crate) fn warn_unreadable(&self, source: &str) {
        if let Some(method) = self.unreadable_method {
            let source = crate::vsi::redact_diagnostic_location(source);
            crate::warnings::warn(format!(
                "{source}: GeoTIFF projection method {method} (ProjCoordTransGeoKey) is not supported, or its parameters are incomplete: the raster has no CRS"
            ));
        }
    }

    /// The CRS, from the EPSG code or the user-defined parameters.
    pub(crate) fn crs_info(&self) -> crate::raster::CrsInfo {
        // An identifier is a summary, not a replacement for a retained definition. This
        // matters for engineering IDs absent from the EPSG table and for custom WKT.
        if let Some(crs) = &self.crs {
            return crs.clone();
        }
        self.epsg.map(crate::raster::CrsInfo::from_epsg).unwrap_or_default()
    }
}

/// Reads a file offset (4 bytes, or 8 in a BigTIFF) at the stream's position.
fn read_offset<R: Read>(f: &mut R, big: bool, le: bool) -> std::io::Result<u64> {
    let mut b = [0u8; 8];
    if big {
        f.read_exact(&mut b)?;
        Ok(if le { u64::from_le_bytes(b) } else { u64::from_be_bytes(b) })
    } else {
        f.read_exact(&mut b[..4])?;
        let a = [b[0], b[1], b[2], b[3]];
        Ok(if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) } as u64)
    }
}

/// Seeks past entries outside the bounded decoded prefix to the actual next-IFD pointer.
fn skip_remaining_ifd_entries<R: Seek>(f: &mut R, count: u64, entry_len: usize) -> std::io::Result<()> {
    if count > 4096 {
        let position = f.stream_position()?;
        let next = (count - 4096)
            .checked_mul(entry_len as u64)
            .and_then(|bytes| position.checked_add(bytes))
            .ok_or_else(|| tiff_tag_parse_error("TIFF directory offset overflow"))?;
        f.seek(SeekFrom::Start(next))?;
    }
    Ok(())
}

/// Looks for a palette `PhotometricInterpretation` in the IFD at `offset`, recording its value's
/// offset. Returns the offset of the next IFD.
fn palette_offset_in_ifd<R: Read + Seek>(f: &mut R, offset: u64, big: bool, le: bool, out: &mut Vec<u64>) -> std::io::Result<u64> {
    let u16_at = |b: &[u8]| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) };
    f.seek(SeekFrom::Start(offset))?;
    let count = if big {
        read_offset(f, true, le)?
    } else {
        let mut b = [0u8; 2];
        f.read_exact(&mut b)?;
        u16_at(&b) as u64
    };
    let start = offset + if big { 8 } else { 2 };
    let entry_len = if big { 20 } else { 12 };
    let mut entries = vec![0u8; count.min(4096) as usize * entry_len];
    f.read_exact(&mut entries)?;
    for (i, e) in entries.chunks(entry_len).enumerate() {
        let value = if big { 12 } else { 8 };
        if u16_at(&e[0..2]) == PHOTOMETRIC && u16_at(&e[2..4]) == 3 && u16_at(&e[value..]) == 3 {
            out.push(start + (i * entry_len + value) as u64);
        }
    }
    skip_remaining_ifd_entries(f, count, entry_len)?;
    read_offset(f, big, le)
}

/// TIFF stores separate red, green and blue maps of 16-bit values (or 8-bit values in some
/// non-standard files, which GDAL 3.12+ reads unscaled when every entry is <= 255).
pub(crate) fn decode_color_map(map: &[u16]) -> Vec<[u8; 4]> {
    let n = map.len() / 3;
    let shift = if map.iter().all(|&v| v <= 255) { 0 } else { 8 };
    (0..n).map(|i| [(map[i] >> shift) as u8, (map[n + i] >> shift) as u8, (map[2 * n + i] >> shift) as u8, 255]).collect()
}

pub(crate) fn parse_nodata(s: &str) -> Option<f64> {
    match s.to_ascii_lowercase().as_str() {
        "nan" => Some(f64::NAN),
        "inf" | "+inf" => Some(f64::INFINITY),
        "-inf" => Some(f64::NEG_INFINITY),
        _ => s.parse().ok(),
    }
}

/// The sign and magnitude of the base-10 integer C's `strtoll` and `strtoull` read at the start
/// of `s`: after white space, an optional sign, then digits (none read as 0). A magnitude past
/// `u64::MAX` is returned as `u64::MAX + 1`, which both functions take as an overflow.
fn c_leading_integer(s: &str) -> (bool, u128) {
    const OVERFLOW: u128 = u64::MAX as u128 + 1;
    let s = s.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let magnitude = digits.bytes().take_while(u8::is_ascii_digit).fold(0u128, |m, d| (m * 10 + u128::from(d - b'0')).min(OVERFLOW));
    (negative, magnitude)
}

/// `strtoll(s, NULL, 10)`: `i64::MIN` or `i64::MAX` on overflow.
fn c_strtoll(s: &str) -> i64 {
    // The magnitude is at most 2^64: its negation fits an i128.
    let (negative, m) = c_leading_integer(s);
    let value = if negative { -(m as i128) } else { m as i128 };
    i64::try_from(value).unwrap_or(if negative { i64::MIN } else { i64::MAX })
}

/// `strtoull(s, NULL, 10)`: a negative value wraps (`-1` is `u64::MAX`), and an overflow is
/// `u64::MAX`.
fn c_strtoull(s: &str) -> u64 {
    let (negative, m) = c_leading_integer(s);
    match u64::try_from(m) {
        Ok(m) if negative => m.wrapping_neg(),
        Ok(m) => m,
        Err(_) => u64::MAX,
    }
}

/// Independent cursors sharing one open file identity, including after a rename/unlink.
/// Positioned reads avoid the shared kernel offset of `File::try_clone` on Unix/Windows.
/// Optionally bounded to a byte range `[base, base + limit)` for `/vsisubfile/` reads.
#[derive(Clone)]
pub(crate) struct FileCursor {
    file: std::sync::Arc<std::fs::File>,
    base: u64,
    limit: Option<u64>,
    pos: u64,
    #[cfg(not(any(unix, windows)))]
    lock: std::sync::Arc<std::sync::Mutex<()>>,
}

impl FileCursor {
    pub(crate) fn new(file: std::fs::File) -> Self {
        Self {
            file: std::sync::Arc::new(file),
            base: 0,
            limit: None,
            pos: 0,
            #[cfg(not(any(unix, windows)))]
            lock: Default::default(),
        }
    }

    /// A cursor bounded to `[offset, offset + effective_len)` of `file`, matching GDAL 3.13.3's
    /// `/vsisubfile/` bounds: an `offset` past the end of the file is refused; a `length` extending
    /// past EOF is clamped to the remaining bytes.
    pub(crate) fn new_subfile(file: std::fs::File, offset: u64, length: Option<u64>) -> crate::Result<Self> {
        let total = file.metadata()?.len();
        let effective = crate::vfs::bounded_subfile_len(total, offset, length)?;
        Ok(Self {
            file: std::sync::Arc::new(file),
            base: offset,
            limit: Some(effective),
            pos: 0,
            #[cfg(not(any(unix, windows)))]
            lock: Default::default(),
        })
    }

    pub(crate) fn len(&self) -> std::io::Result<u64> {
        match self.limit {
            Some(limit) => Ok(limit),
            None => Ok(self.file.metadata()?.len()),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How many times this thread read a file from its first byte ([`FileCursor`]).
    pub(crate) static READS_FROM_START: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Read for FileCursor {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let buf = if let Some(limit) = self.limit {
            if self.pos >= limit {
                return Ok(0);
            }
            let remaining = (limit - self.pos).min(buf.len() as u64) as usize;
            &mut buf[..remaining]
        } else {
            buf
        };
        if buf.is_empty() {
            return Ok(0);
        }
        let file_pos =
            self.base.checked_add(self.pos).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "file offset overflow"))?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(&*self.file, buf, file_pos)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(&*self.file, buf, file_pos)?;
        #[cfg(not(any(unix, windows)))]
        let n = {
            let _guard = self.lock.lock().map_err(|_| std::io::Error::other("file cursor lock poisoned"))?;
            let mut file = &*self.file;
            file.seek(SeekFrom::Start(file_pos))?;
            file.read(buf)?
        };
        #[cfg(test)]
        if self.pos == 0 {
            READS_FROM_START.with(|n| n.set(n.get() + 1));
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for FileCursor {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let pos = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len()?.checked_add_signed(delta),
        };
        self.pos = pos.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid file seek"))?;
        Ok(self.pos)
    }
}

/// A TIFF decoder over a local file.
pub(crate) type FileDecoder = tiff::decoder::Decoder<PatchedReader<crate::vfs::NearSeek<FileCursor>>>;

/// Read buffer capacity for local GeoTIFF `NearSeek` file decoders (charged to spare-decoder budgets).
pub(crate) const LOCAL_READ_BUFFER_BYTES: usize = 64 * 1024;

fn file_decoder(
    mut file: FileCursor,
    tags: &GeoTags,
    limits: crate::cog::TiffReadLimits,
    path: &std::path::Path,
) -> crate::Result<FileDecoder> {
    let len = file.len()?;
    file.seek(SeekFrom::Start(0))?;
    let file = PatchedReader::new(crate::vfs::NearSeek::with_capacity(LOCAL_READ_BUFFER_BYTES, file), tags);
    let dec = tiff::decoder::Decoder::new(file).map_err(|e| match e {
        tiff::TiffError::LimitsExceeded => limits.error()(e),
        tiff::TiffError::IoError(e) if e.kind() == std::io::ErrorKind::OutOfMemory => crate::Error::Io(e),
        e => crate::Error::InvalidData(format!("{}: {e}", path.display())),
    })?;
    Ok(dec.with_limits(limits.tiff_within(len)))
}

/// The `tiff` crate's bounds for a file of `len` bytes, which [`crate::TiffReadLimits::tiff_within`]
/// applies with the caller's limits: the tag values the crate allocates are read from the file, so
/// bounded by its size (tag values decode to 24 bytes each). Decoded chunks are bounded by
/// [`crate::TiffReadLimits::chunk_bytes`], checked before their buffers are allocated (see
/// [`read_chunk`]). A chunk's stored byte count is not bounded by the file: an uncompressed strip
/// is read as far as the file goes, as GDAL reads it (a 4 x 4 strip declaring 4 GiB reads).
pub(crate) fn file_limits(len: u64) -> tiff::decoder::Limits {
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    let mut limits = tiff::decoder::Limits::unlimited();
    limits.decoding_buffer_size = len.saturating_mul(32);
    limits.ifd_value_size = len;
    limits
}

/// Refuses the chunks `(offset, byte count)` whose stored bytes run past the end of a file of `len`
/// bytes when they are compressed: GDAL (libtiff) reads a compressed chunk's stored bytes whole,
/// and fails there, where the `tiff` crate reads a stream as far as it goes. An uncompressed chunk
/// is read as far as its pixels go, as GDAL reads it. Chunks without bytes (sparse) are not read.
pub(crate) fn check_stored_chunks(compression: u16, chunks: impl IntoIterator<Item = (u64, u64)>, len: u64) -> crate::Result<()> {
    if compression == 1 {
        return Ok(());
    }
    for (offset, count) in chunks.into_iter().filter(|(_, n)| *n > 0) {
        if offset.checked_add(count).is_none_or(|end| end > len) {
            return Err(crate::Error::InvalidData(format!(
                "TIFF: a compressed chunk of {count} bytes at offset {offset} runs past the end of the file ({len} bytes)"
            )));
        }
    }
    Ok(())
}

/// Opens another decoder over the same TIFF (a local file, or bytes in memory), for decoding
/// chunks in parallel.
pub(crate) type Reopen<D> = std::sync::Arc<dyn Fn() -> crate::Result<tiff::decoder::Decoder<D>> + Send + Sync>;

/// The decoders that the workers of [`decode_chunks`] leave for the next window read of the same
/// TIFF.
///
/// Opening a decoder makes the `tiff` crate read the chunk offset and byte count tables of its
/// image whole, which costs as much as the image has chunks, whatever the window. A worker thus
/// takes a decoder that an earlier read left, one on its own image first, and opens one only when
/// none is left. A decoder taken from another image moves to the worker's image and reads its
/// tables again, so reads that alternate between images save the opening but not the tables.
///
/// A decoder is opened only when the pool has none to spare, so the pool grows to the workers of
/// the widest read so far and never past [`crate::par::threads`]. Each kept decoder holds the
/// tables of its image, 16 bytes a chunk plus retained JPEG coding tables, so all open readers keep their decoders
/// within one budget ([`SPARE_DECODER_BYTES`], see [`SpareDecoders`]): a decoder given back past it
/// closes the least recently used decoders of the other pools, which open theirs again when they
/// are next read. A reader that is closed gives up its share. Every reader has a pool of its own,
/// also the reader of a raster's external overviews (`.ovr`) and each of the readers that a
/// binding opens on one file to read it from several threads.
pub(crate) struct DecoderPool<D: Read + Seek> {
    /// The identity of the pool in `spares`.
    id: u64,
    /// The store that holds this pool's spare decoders: [`SPARE_DECODERS`], except in tests.
    spares: &'static SpareDecoders,
    /// How many decoders the workers opened because none was spare.
    #[cfg(test)]
    pub(crate) opened: std::sync::atomic::AtomicUsize,
    _decoders: std::marker::PhantomData<fn() -> D>,
}

/// The most bytes the spare decoders of all the open readers hold together (see
/// [`SpareDecoders`]): 256 MiB, which keeps one decoder per thread for a raster of 500,000 chunks
/// on 32 threads, or for 250 rasters of 1,000 chunks. `TERRIO_TIFF_SPARE_CACHEMAX` overrides it
/// process-wide at first use (bytes, optional K/M/G suffix; 0 disables spare retention).
const SPARE_DECODER_BYTES: u64 = 256 << 20;

/// The bytes counted for a spare decoder besides its tables, so that the decoders of many rasters
/// of few chunks count too: what the decoder of a local file holds, its read buffer and its
/// directory (10 KiB measured), rounded up. The decoder of a zip member holds more, a buffer of
/// 64 KiB and the state of its decompressor, which is not counted.
pub(crate) const SPARE_DECODER_OVERHEAD: u64 = 16 << 10;

/// The spare decoders of all the open readers. The sentinel defers reading the process-wide
/// `TERRIO_TIFF_SPARE_CACHEMAX` until first use, without a lazy-initialization lock across fork.
static SPARE_DECODERS: SpareDecoders = SpareDecoders::new(u64::MAX);

/// Holds the decode worker pool's and spare decoders' locks across a fork, for [`crate::par`]:
/// the forking thread first joins decode worker threads that have already exited and are
/// mid-teardown, then holds both locks across the fork so the child never inherits a locked
/// mutex or a half-exited worker thread.
#[cfg(all(unix, not(target_family = "wasm")))]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    held.push(Box::new(DECODE_POOL.hold_for_fork()));
    held.push(Box::new(SPARE_DECODERS.lock()));
}

/// A spare decoder, whatever it reads from.
type AnyDecoder = Box<dyn std::any::Any + Send>;

/// One spare decoder: the image it is on, the bytes counted for it and its place in the order of
/// use.
struct Spare {
    ifd: usize,
    cost: u64,
    tick: u64,
    decoder: AnyDecoder,
}

/// The spare decoders of the pools that share a budget.
struct Spares {
    /// The spare decoders of each pool, by its identity.
    pools: std::collections::BTreeMap<u64, Vec<Spare>>,
    /// The pool of each spare decoder, by the tick of its last use: the first is the least
    /// recently used.
    order: std::collections::BTreeMap<u64, u64>,
    bytes: u64,
    tick: u64,
}

impl Spares {
    /// Takes the decoder of `pool` that was last used at `tick` out, if it is kept.
    fn remove(&mut self, pool: u64, tick: u64) -> Option<Spare> {
        self.order.remove(&tick);
        let spares = self.pools.get_mut(&pool)?;
        let spare = spares.swap_remove(spares.iter().position(|s| s.tick == tick)?);
        if spares.is_empty() {
            self.pools.remove(&pool);
        }
        self.bytes -= spare.cost;
        Some(spare)
    }
}

/// The spare decoders that the [`DecoderPool`]s of the open readers keep, within one budget of
/// bytes: the tables each decoder holds (16 bytes a chunk plus JPEG coding tables) and a fixed part
/// ([`SPARE_DECODER_OVERHEAD`]).
///
/// A decoder kept past the budget closes the least recently used decoders of the other pools
/// until the rest fits. Those of its own pool stay: the workers of one read give theirs back
/// together, and a pool that kept only some of them would open the others again on every read,
/// which takes the read as long as opening them all. What the pools hold together is thus the
/// budget, or the decoders of one pool when they alone take more (at most one per thread, as
/// before the budget).
pub(crate) struct SpareDecoders {
    budget: std::sync::atomic::AtomicU64,
    kept: std::sync::Mutex<Spares>,
}

impl SpareDecoders {
    /// No decoders, to be kept within `budget` bytes.
    pub(crate) const fn new(budget: u64) -> Self {
        let spares = Spares { pools: std::collections::BTreeMap::new(), order: std::collections::BTreeMap::new(), bytes: 0, tick: 0 };
        Self { budget: std::sync::atomic::AtomicU64::new(budget), kept: std::sync::Mutex::new(spares) }
    }

    fn budget(&self) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        let budget = self.budget.load(Relaxed);
        if budget != u64::MAX {
            return budget;
        }
        // Read outside the store lock, as the block cache does. Thread-local options cannot
        // change this process-wide budget. Invalid values retain the default.
        let configured = std::env::var("TERRIO_TIFF_SPARE_CACHEMAX")
            .ok()
            .and_then(|v| crate::block_cache::parse_byte_size(&v))
            .unwrap_or(SPARE_DECODER_BYTES);
        self.budget.compare_exchange(u64::MAX, configured, Relaxed, Relaxed).map(|_| configured).unwrap_or_else(|already_set| already_set)
    }

    /// The decoders, also after a panic elsewhere poisoned their lock. The lock is held for map
    /// operations only: no decoder is opened or closed under it.
    fn lock(&self) -> std::sync::MutexGuard<'_, Spares> {
        crate::par::fork_safe();
        self.kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A spare decoder of `pool` and the image it is on: the most recently used one on `ifd`, else
    /// the most recently used one.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn take(&self, pool: u64, ifd: usize) -> Option<(usize, AnyDecoder)> {
        let mut all = self.lock();
        let spares = all.pools.get(&pool)?;
        let latest = |on_image: bool| spares.iter().filter(|s| !on_image || s.ifd == ifd).map(|s| s.tick).max();
        let tick = latest(true).or_else(|| latest(false))?;
        let spare = all.remove(pool, tick)?;
        Some((spare.ifd, spare.decoder))
    }

    /// Keeps a decoder of `pool`, positioned on image `ifd` and counted for `cost` bytes, as the
    /// most recently used one, unless the pool keeps `most` already. Returns the decoders that are
    /// not kept, for the caller to close once the lock is let go: this one, or the least recently
    /// used ones of the other pools, as many as bring the total within the budget.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn keep(&self, pool: u64, ifd: usize, cost: u64, most: usize, decoder: AnyDecoder) -> Vec<AnyDecoder> {
        let budget = self.budget();
        if budget == 0 {
            return vec![decoder];
        }
        let mut all = self.lock();
        if all.pools.get(&pool).map_or(0, Vec::len) >= most {
            return vec![decoder];
        }
        all.tick += 1;
        let tick = all.tick;
        all.bytes += cost;
        all.order.insert(tick, pool);
        all.pools.entry(pool).or_default().push(Spare { ifd, cost, tick, decoder });
        let mut closed = Vec::new();
        let mut after = std::ops::Bound::Unbounded;
        while all.bytes > budget {
            let Some((&tick, &other)) = all.order.range((after, std::ops::Bound::Unbounded)).find(|&(_, &other)| other != pool) else {
                break;
            };
            after = std::ops::Bound::Excluded(tick);
            closed.extend(all.remove(other, tick).map(|spare| spare.decoder));
        }
        closed
    }

    /// Takes every spare decoder of `pool` out, for the caller to close once the lock is let go.
    fn remove_pool(&self, pool: u64) -> Vec<Spare> {
        let mut all = self.lock();
        let spares = all.pools.remove(&pool).unwrap_or_default();
        for spare in &spares {
            all.order.remove(&spare.tick);
            all.bytes -= spare.cost;
        }
        spares
    }

    /// The bytes counted for the decoders kept.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> u64 {
        self.lock().bytes
    }
}

impl<D: Read + Seek> Default for DecoderPool<D> {
    fn default() -> Self {
        Self::sharing(&SPARE_DECODERS)
    }
}

impl<D: Read + Seek> Drop for DecoderPool<D> {
    fn drop(&mut self) {
        // Closed once `remove_pool` has let the lock go.
        drop(self.spares.remove_pool(self.id));
    }
}

impl<D: Read + Seek> DecoderPool<D> {
    /// A pool that keeps its decoders within the budget of `spares`, with the pools that share it.
    pub(crate) fn sharing(spares: &'static SpareDecoders) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            spares,
            #[cfg(test)]
            opened: Default::default(),
            _decoders: std::marker::PhantomData,
        }
    }

    /// How many decoders are kept.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.spares.lock().pools.get(&self.id).map_or(0, Vec::len)
    }
}

impl<D: Read + Seek + Send + 'static> DecoderPool<D> {
    /// A spare decoder and the image it is on, one on `ifd` first.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn take(&self, ifd: usize) -> Option<(usize, tiff::decoder::Decoder<D>)> {
        let (at, decoder) = self.spares.take(self.id, ifd)?;
        // The pool's identity is its own, so the decoders kept under it are the ones it gave back.
        decoder.downcast().ok().map(|decoder| (at, *decoder))
    }

    /// Keeps a decoder positioned on image `ifd` for a later read, unless the pool is full; the
    /// decoders of other rasters that no longer fit the budget are closed.
    #[cfg(test)]
    fn give_back(&self, ifd: usize, dec: tiff::decoder::Decoder<D>) {
        self.give_back_with_overhead(ifd, dec, 0);
    }

    /// Keeps the decoder of a job that is about to wait, as [`Self::give_back_with_overhead`] does: when the
    /// pool is full it is closed, and the job takes one of the others. Returns the decoder when no spare one
    /// is kept at all (a budget of 0).
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn leave_while_waiting(&self, ifd: usize, dec: tiff::decoder::Decoder<D>, extra_overhead: u64) -> Option<tiff::decoder::Decoder<D>> {
        if self.spares.budget() == 0 {
            return Some(dec);
        }
        self.give_back_with_overhead(ifd, dec, extra_overhead);
        None
    }

    /// Keeps a decoder positioned on image `ifd` for a later read, charging `extra_overhead`
    /// bytes (for example a local `NearSeek` read buffer) on top of [`SPARE_DECODER_OVERHEAD`].
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn give_back_with_overhead(&self, ifd: usize, mut dec: tiff::decoder::Decoder<D>, extra_overhead: u64) {
        let chunks = match dec.get_chunk_type() {
            tiff::decoder::ChunkType::Tile => dec.tile_count(),
            tiff::decoder::ChunkType::Strip => dec.strip_count(),
        };
        // Offset and byte count, 8 bytes each.
        let Ok(chunks) = chunks else { return };
        let Some(mut cost) = SPARE_DECODER_OVERHEAD.checked_add(extra_overhead).and_then(|c| c.checked_add(16 * u64::from(chunks))) else {
            return;
        };
        // Image's JPEG tables are an owned byte vector. Read only the loaded directory entry,
        // not the tag's payload: accounting must not copy or reread a potentially large table.
        if let Some(entry) = dec.image_ifd().find_entry(tiff::tags::Tag::JPEGTables) {
            match dec.find_tag_unsigned::<u16>(tiff::tags::Tag::Compression) {
                Ok(Some(7)) => {
                    let Some(total) = cost.checked_add(entry.count()) else { return };
                    cost = total;
                }
                Ok(_) => {} // Non-JPEG images do not retain the tag in their decoder state.
                Err(_) => return,
            }
        }
        // Closed here, once `keep` has let the lock go.
        drop(self.spares.keep(self.id, ifd, cost, crate::par::threads(), Box::new(dec)));
    }
}

/// A decoded chunk: its index, its samples and the size `(width, height)` of the image data it
/// holds.
pub(crate) type DecodedChunk = (u32, tiff::decoder::DecodingResult, (usize, usize));

/// Places decoded chunks on the thread that decoded them; it may take them out of the vector.
pub(crate) type PlaceBatch = std::sync::Arc<dyn Fn(&mut Vec<DecodedChunk>) -> crate::Result<()> + Send + Sync>;

/// The bytes a chunk takes decoded.
fn chunk_bytes<R: Read + Seek>(
    dec: &mut tiff::decoder::Decoder<R>,
    codec: Option<&crate::tiff_codecs::ChunkCodec>,
    idx: u32,
) -> tiff::TiffResult<usize> {
    match codec {
        Some(codec) => codec.allocation_bytes(dec, idx),
        None => Ok(dec.image_chunk_buffer_layout(idx)?.len),
    }
}

/// Decodes one chunk as [`read_chunk`] does, turning a panic in a decoder (a bug that a corrupt
/// file reaches) into an error: the file is refused, the caller and its other threads go on.
fn decode_chunk<R: Read + Seek>(
    dec: &mut tiff::decoder::Decoder<R>,
    codec: Option<&crate::tiff_codecs::ChunkCodec>,
    idx: u32,
    limit: usize,
    err: &(dyn Fn(tiff::TiffError) -> crate::Error + Sync),
) -> crate::Result<DecodedChunk> {
    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let bytes = chunk_bytes(dec, codec, idx).map_err(err)?;
        if codec.is_none() && bytes > limit {
            return Err(err(tiff::TiffError::LimitsExceeded));
        }
        // Even unlimited chunk limits cannot make an unusable allocation safe: a one-pixel
        // window can require a whole tile. Check before any decoder fills its chunk buffer.
        let addressable = (bytes <= isize::MAX as usize).then_some(bytes);
        crate::dataset::fallible::check_usable(addressable, || format!("decoded TIFF chunk {idx} is too large to allocate"))
            .map_err(crate::Error::ResourceLimit)?;
        read_chunk(dec, codec, idx, limit).map_err(err)
    }));
    match decoded {
        Ok(chunk) => {
            let chunk = chunk?;
            let (w, h) = dec.chunk_data_dimensions(idx);
            Ok((idx, chunk, (w as usize, h as usize)))
        }
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown error".to_string());
            Err(crate::Error::InvalidData(format!("TIFF chunk {idx} could not be decoded: {message}")))
        }
    }
}

/// The offsets and byte counts of the chunks (tiles or strips) of one TIFF image, from its
/// `TileOffsets` and `TileByteCounts` (or `StripOffsets` and `StripByteCounts`). The `tiff` crate
/// keeps its own copy out of reach: its `get_tag_u64_vec` reads and decodes the tags again.
#[derive(Debug, Default)]
pub(crate) struct ChunkTables {
    pub offsets: Vec<u64>,
    pub counts: Vec<u64>,
}

impl ChunkTables {
    /// The tables of the image the decoder is positioned on, read whole.
    pub(crate) fn read<R: Read + Seek>(dec: &mut tiff::decoder::Decoder<R>) -> tiff::TiffResult<Self> {
        use tiff::tags::Tag;
        let (offsets, counts) = match dec.get_chunk_type() {
            tiff::decoder::ChunkType::Tile => (Tag::TileOffsets, Tag::TileByteCounts),
            tiff::decoder::ChunkType::Strip => (Tag::StripOffsets, Tag::StripByteCounts),
        };
        Ok(Self { offsets: dec.get_tag_u64_vec(offsets)?, counts: dec.get_tag_u64_vec(counts)? })
    }

    /// The offset and byte count of chunk `i`, `None` past the end of either table.
    pub(crate) fn get(&self, i: usize) -> Option<(u64, u64)> {
        Some((*self.offsets.get(i)?, *self.counts.get(i)?))
    }
}

/// Decodes one chunk, with `codec` when the `tiff` crate does not decode the image's compression.
/// A chunk the crate decodes is refused before its buffer is allocated when it takes more than
/// `limit` bytes ([`crate::TiffReadLimits::chunk_bytes`]): the buffer is allocated here, so the
/// crate's own check of its decoding limit is not reached.
fn read_chunk<R: Read + Seek>(
    dec: &mut tiff::decoder::Decoder<R>,
    codec: Option<&crate::tiff_codecs::ChunkCodec>,
    idx: u32,
    limit: usize,
) -> tiff::TiffResult<tiff::decoder::DecodingResult> {
    match codec {
        Some(c) => c.read(dec, idx),
        None => {
            // Into a buffer allocated here, fallibly, rather than by the crate, once its size is
            // known to be within the limit: a header can declare a chunk of terabytes, which a
            // fallible allocation does not refuse where the system overcommits memory.
            let layout = dec.image_chunk_buffer_layout(idx)?;
            if layout.len > limit {
                return Err(tiff::TiffError::LimitsExceeded);
            }
            let mut chunk = chunk_buffer(layout.sample_type, layout.len)?;
            let mut bytes = chunk.as_buffer(0);
            dec.read_chunk_bytes(idx, bytes.as_bytes_mut())?;
            Ok(chunk)
        }
    }
}

/// A chunk's buffer of `bytes` bytes of samples of type `t`, allocated fallibly.
fn chunk_buffer(t: Option<tiff::decoder::DecodingSampleType>, bytes: usize) -> tiff::TiffResult<tiff::decoder::DecodingResult> {
    use crate::dataset::fallible::filled_now as filled;
    use tiff::decoder::{DecodingResult as R, DecodingSampleType as S};
    let what = "a TIFF chunk";
    let n = |size: usize| bytes.div_ceil(size);
    Ok(match t {
        Some(S::U8) => R::U8(filled(n(1), 0, what)?),
        Some(S::I8) => R::I8(filled(n(1), 0, what)?),
        Some(S::U16) => R::U16(filled(n(2), 0, what)?),
        Some(S::I16) => R::I16(filled(n(2), 0, what)?),
        Some(S::F16) => R::F16(filled(n(2), half::f16::ZERO, what)?),
        Some(S::U32) => R::U32(filled(n(4), 0, what)?),
        Some(S::I32) => R::I32(filled(n(4), 0, what)?),
        Some(S::F32) => R::F32(filled(n(4), 0.0, what)?),
        Some(S::U64) => R::U64(filled(n(8), 0, what)?),
        Some(S::I64) => R::I64(filled(n(8), 0, what)?),
        Some(S::F64) => R::F64(filled(n(8), 0.0, what)?),
        None => return Err(tiff::TiffError::UnsupportedError(tiff::TiffUnsupportedError::UnknownInterpretation)),
    })
}

/// Decodes chunks (tiles or strips) of the image `ifd`, handing each to `place`, in no particular
/// order, with `codec` when the `tiff` crate does not decode the image's compression (alone). With
/// `reopen`, several threads decode, each with its own decoder over the file, while the calling
/// thread places the chunks, and decodes some while other reads run; `dec`, positioned on the image,
/// decodes those and the chunks no thread did (all of them without `reopen`). A chunk taking more than `limit` bytes
/// ([`crate::TiffReadLimits::chunk_bytes`]) is refused, whichever decodes it.
///
/// With `on_workers`, the other threads place the chunks they decode with it, each chunk once, and hand
/// none to the calling thread; `place` is then given those the calling thread decodes. No other thread uses
/// it, nor will, once this returns or unwinds.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_chunks<R: Read + Seek, D: Read + Seek + Send + 'static>(
    dec: &mut tiff::decoder::Decoder<R>,
    reopen: Option<Reopen<D>>,
    pool: Option<&std::sync::Arc<DecoderPool<D>>>,
    extra_overhead: u64,
    ifd: usize,
    chunks: &[u32],
    codec: Option<&std::sync::Arc<crate::tiff_codecs::ChunkCodec>>,
    limit: usize,
    err: std::sync::Arc<dyn Fn(tiff::TiffError) -> crate::Error + Send + Sync>,
    cancel: Option<&crate::cancel::Cancellation>,
    on_workers: Option<PlaceBatch>,
    mut place: impl FnMut(DecodedChunk) -> crate::Result<()>,
) -> crate::Result<()> {
    if let Some(c) = cancel {
        c.check()?;
    }
    #[cfg(all(threads, not(target_family = "wasm")))]
    let _active_reader = (chunks.len() >= 2 && reopen.is_some()).then(ActiveDecodeReader::enter);
    // Chunks `..first` were decoded by other threads.
    #[cfg(threads)]
    let first = match reopen {
        Some(reopen) => match decode_in_threads(
            waits_for_workers(dec),
            reopen,
            pool,
            extra_overhead,
            ifd,
            chunks,
            codec,
            limit,
            err.clone(),
            cancel,
            on_workers,
            &mut |idx| decode_chunk(dec, codec.map(std::sync::Arc::as_ref), idx, limit, &*err),
            &mut place,
        ) {
            // Quiet worker reads can discover bytes beyond the prefetched ranges. Replay
            // through the primary decoder so its nonquiet source records the missing blocks.
            // Placement overwrites output samples; resource refusals remain terminal.
            // Without the decoded cache, each retry repeats already decoded chunks.
            Err(crate::Error::Io(e)) if e.get_ref().is_some_and(|e| e.is::<crate::sparse::NotFetched>()) => 0,
            result => result?,
        },
        None => 0,
    };
    #[cfg(not(threads))]
    let first = {
        let _ = (reopen, pool, extra_overhead, ifd, on_workers);
        0
    };
    #[cfg(all(threads, not(target_family = "wasm")))]
    let _serial_reader = (_active_reader.is_some() && first < chunks.len()).then(SerialDecodeReader::enter);
    let codec_ref = codec.map(std::sync::Arc::as_ref);
    for &idx in &chunks[first..] {
        if let Some(c) = cancel {
            c.check()?;
        }
        place(decode_chunk(dec, codec_ref, idx, limit, &*err)?)?;
    }
    Ok(())
}

/// Resolves `(want, minimum, worker_limit)` for [`decode_in_threads`], or `None` to decode
/// serially. Early returns for a single chunk, a limit of 1, or a CPU-pool codec happen before
/// `default_threads`, which settles the number of threads for the process without starting the pool;
/// once it has run, `read_explicit` is checked again so a concurrent `set_max_threads` that came
/// first is respected.
#[cfg(not(target_family = "wasm"))]
fn resolve_decode_budget(
    chunks: usize,
    codec_uses_cpu_pool: bool,
    scoped: Option<usize>,
    mut read_explicit: impl FnMut() -> Option<usize>,
    default_threads: impl FnOnce() -> usize,
) -> Option<(usize, usize, usize)> {
    if chunks < 2 {
        return None;
    }
    let mut explicit = read_explicit();
    if let Some(cap) = explicit.into_iter().chain(scoped).min()
        && (cap <= 1 || codec_uses_cpu_pool)
    {
        return None;
    }
    let pool_threads = if explicit.is_none() {
        let threads = default_threads();
        explicit = read_explicit();
        Some(threads)
    } else {
        None
    };
    match explicit.into_iter().chain(scoped).min() {
        None => {
            let threads = pool_threads.expect("pool started when no thread limit is active");
            Some((threads, 2, decode_worker_limit(threads)))
        }
        Some(cap) => {
            if cap <= 1 || codec_uses_cpu_pool {
                return None;
            }
            let worker_limit = explicit
                .map_or_else(|| decode_worker_limit(pool_threads.expect("pool started when no explicit limit is active")), |g| g - 1);
            let want = (cap - 1).min(worker_limit);
            (want > 0).then_some((want, 1, worker_limit))
        }
    }
}

/// Idle-expiring reusable pool of OS threads for [`decode_in_threads`].
///
/// Reusing warm decode threads avoids per-window OS thread creation and teardown overhead (hundreds
/// of microseconds per thread on Windows) while staying decoupled from `par::pool` (no work
/// stealing into caller pools) and cleanly expiring idle threads after a short timeout.
#[cfg(not(target_family = "wasm"))]
struct DecodeThreadPool {
    state: std::sync::Mutex<DecodeThreadPoolState>,
    /// Signals [`DecodeThreadPool::hold_for_fork`] when in-flight thread spawns finish.
    spawn_done: std::sync::Condvar,
    /// Signals deterministic reuse tests when a worker parks in the idle loop.
    #[cfg(test)]
    parked: std::sync::Condvar,
}

#[cfg(not(target_family = "wasm"))]
struct DecodeThreadPoolState {
    queue: std::collections::VecDeque<Box<dyn FnOnce() + Send>>,
    /// Jobs of reads that found the budget full, in the order they came: a worker takes the first when
    /// its own job ends.
    waiting: std::collections::VecDeque<DecodeJob>,
    /// What wakes each parked worker, the last one to park at the end. Tasks go to those: their caches
    /// are warm, and the workers that a wider read left expire.
    idle: Vec<std::sync::Arc<std::sync::Condvar>>,
    /// The buffers of the tiles of a file just closed, and the parked workers that drop them in time.
    spares: crate::spare_tiles::SpareTiles,
    watching: usize,
    fork_gen: u64,
    next_id: u64,
    spawning: usize,
    /// Live worker handles, keyed by worker id. Moved to `exiting` before a worker returns so
    /// [`DecodeThreadPool::hold_for_fork`] (and subsequent submits) can join exiting workers
    /// before a `fork()` copies the process.
    handles: std::collections::BTreeMap<u64, std::thread::JoinHandle<()>>,
    /// Worker threads that have left the pool and are finishing thread teardown.
    exiting: Vec<std::thread::JoinHandle<()>>,
    /// Workers that decided to exit before `submit` stored their `JoinHandle`.
    exited_early: std::collections::BTreeSet<u64>,
    /// Thread IDs currently parked in the idle wait (for deterministic reuse tests).
    #[cfg(test)]
    parked_ids: Vec<std::thread::ThreadId>,
    /// When true in tests, idle workers stay parked until woken instead of expiring on timeout.
    #[cfg(test)]
    hold_idle: bool,
}

#[cfg(not(target_family = "wasm"))]
impl DecodeThreadPoolState {
    /// Forgets the parent's threads in a forked child, of fork generation `now_gen`.
    fn renew(&mut self, now_gen: u64) {
        if self.fork_gen == now_gen {
            return;
        }
        // In a forked child, parent JoinHandles refer to threads that do not exist here;
        // never drop them (which would call pthread_detach on a stale thread id). Nor the jobs,
        // which lock this pool when dropped.
        std::mem::forget(std::mem::take(&mut self.queue));
        std::mem::forget(std::mem::take(&mut self.waiting));
        std::mem::forget(std::mem::take(&mut self.idle));
        self.spares = crate::spare_tiles::SpareTiles::new();
        self.watching = 0;
        self.spawning = 0;
        self.exited_early.clear();
        #[cfg(test)]
        {
            self.parked_ids.clear();
            self.hold_idle = false;
        }
        std::mem::forget(std::mem::take(&mut self.handles));
        std::mem::forget(std::mem::take(&mut self.exiting));
        self.fork_gen = now_gen;
    }
}

/// A share of a read's decoding, which runs on a worker of [`DECODE_POOL`] until the read has no chunk
/// left, or until it makes room for the job of another read, which it returns.
#[cfg(not(target_family = "wasm"))]
struct DecodeJob {
    /// The read ([`TaskBarrier::id`]).
    read: usize,
    /// The jobs of the read that have a worker.
    running: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    run: Box<dyn FnOnce(RunningJob) -> Option<DecodeJob> + Send>,
}

#[cfg(not(target_family = "wasm"))]
impl DecodeJob {
    /// Counts the job among those of its read that have a worker, until the value is dropped.
    fn assign(&self) -> RunningJob {
        RunningJob::new(self.read, &self.running)
    }
}

/// A job that has a worker. When the last of a read ends, those of the read that wait are dropped: they
/// hold the channel open, on which the caller waits.
#[cfg(not(target_family = "wasm"))]
struct RunningJob {
    read: usize,
    running: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Whether it gave its worker to another read, and is no longer counted.
    left: bool,
}

#[cfg(not(target_family = "wasm"))]
impl RunningJob {
    fn new(read: usize, running: &std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Self {
        running.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self { read, running: running.clone(), left: false }
    }

    /// Takes the job off those that have a worker, unless they are at most `keep`.
    fn make_room(&mut self, keep: usize) -> bool {
        use std::sync::atomic::Ordering;
        let mut running = self.running.load(Ordering::Relaxed);
        while running > keep {
            match self.running.compare_exchange_weak(running, running - 1, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => {
                    self.left = true;
                    return true;
                }
                Err(now) => running = now,
            }
        }
        false
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for RunningJob {
    fn drop(&mut self) {
        if !self.left && self.running.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            DECODE_POOL.withdraw(self.read);
        }
    }
}

#[cfg(not(target_family = "wasm"))]
impl DecodeThreadPool {
    /// Starts `jobs` on as many workers as the budget of `limit` over all reads has free. The others
    /// wait for a worker that ends its job.
    fn submit_shared(&self, jobs: Vec<DecodeJob>, limit: usize) {
        let mut start: Vec<Box<dyn FnOnce() + Send>> = Vec::with_capacity(jobs.len());
        {
            let mut state = self.lock();
            state.renew(crate::par::fork_generation());
            for job in jobs {
                match shared_decode_worker(limit) {
                    Some(slot) => start.push(Self::start(job, slot, limit)),
                    None => state.waiting.push_back(job),
                }
            }
        }
        self.submit(start);
    }

    /// Starts jobs that wait on the workers that the shared budget has free.
    fn start_waiting(&self) {
        let mut start: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
        {
            let mut state = self.lock();
            state.renew(crate::par::fork_generation());
            if state.waiting.is_empty() {
                // Without settling the number of threads, which no read may have asked for yet.
                return;
            }
            let limit = decode_worker_limit(crate::par::pool_threads());
            while !state.waiting.is_empty()
                && let Some(slot) = shared_decode_worker(limit)
            {
                start.extend(state.waiting.pop_front().map(|job| Self::start(job, slot, limit)));
            }
        }
        self.submit(start);
    }

    /// The task that runs `job`, then those that wait, on the worker counted by `slot`.
    fn start(job: DecodeJob, slot: DecodeWorkers<'static>, limit: usize) -> Box<dyn FnOnce() + Send> {
        let running = job.assign();
        Box::new(move || Self::work(job, running, slot, limit))
    }

    /// Runs `job`, then those that wait while the budget of `limit` has this worker.
    fn work(job: DecodeJob, running: RunningJob, slot: DecodeWorkers<'static>, limit: usize) {
        let mut now = (job, running);
        loop {
            // It returned the job of another read, which takes its worker.
            if let Some(other) = (now.0.run)(now.1) {
                let running = other.assign();
                now = (other, running);
                continue;
            }
            let mut state = DECODE_POOL.lock();
            // Readers may have come that decode on their own threads.
            let within = DECODE_WORKERS.load(std::sync::atomic::Ordering::Relaxed) <= shared_decode_budget(limit);
            let Some(job) = within.then(|| state.waiting.pop_front()).flatten() else {
                // Within the lock: a job submitted from now on finds this worker's place free.
                drop(slot);
                return;
            };
            let running = job.assign();
            now = (job, running);
        }
    }

    /// The first job that waits, of a read other than `job`'s, in exchange for `job`, which then waits;
    /// `job` back when there is none or when `more` is false: its read has no chunk left, was stopped, or
    /// has no other job with a worker.
    fn exchange(&self, job: DecodeJob, more: impl Fn() -> bool) -> Result<DecodeJob, DecodeJob> {
        let mut state = self.lock();
        // Within the lock: once a read has no chunk left, `withdraw` leaves none of its jobs waiting.
        match state.waiting.iter().position(|w| w.read != job.read) {
            Some(i) if more() => {
                let other = state.waiting.remove(i).expect("a waiting job");
                state.waiting.push_back(job);
                Ok(other)
            }
            _ => Err(job),
        }
    }

    /// Whether a job of a read other than `read` waits.
    fn others_wait(&self, read: usize) -> bool {
        self.lock().waiting.iter().any(|w| w.read != read)
    }

    /// Drops the jobs of `read` that wait.
    fn withdraw(&self, read: usize) {
        let mut state = self.lock();
        state.renew(crate::par::fork_generation());
        if state.waiting.iter().any(|w| w.read == read) {
            let (gone, kept): (Vec<_>, Vec<_>) = state.waiting.drain(..).partition(|w| w.read == read);
            state.waiting.extend(kept);
            drop(state);
            drop(gone);
        }
    }

    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(DecodeThreadPoolState {
                queue: std::collections::VecDeque::new(),
                waiting: std::collections::VecDeque::new(),
                idle: Vec::new(),
                spares: crate::spare_tiles::SpareTiles::new(),
                watching: 0,
                fork_gen: 0,
                next_id: 1,
                spawning: 0,
                handles: std::collections::BTreeMap::new(),
                exiting: Vec::new(),
                exited_early: std::collections::BTreeSet::new(),
                #[cfg(test)]
                parked_ids: Vec::new(),
                #[cfg(test)]
                hold_idle: false,
            }),
            spawn_done: std::sync::Condvar::new(),
            #[cfg(test)]
            parked: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DecodeThreadPoolState> {
        crate::par::fork_safe();
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Joins every decode worker that has left the pool and is finishing thread teardown, then
    /// returns the pool lock held across `fork()`. Any remaining parked idle worker is blocked on
    /// `self.state` inside `wait_timeout_while`, so no worker can enter thread teardown while the
    /// returned guard is held.
    #[cfg(unix)]
    fn hold_for_fork(&self) -> std::sync::MutexGuard<'_, DecodeThreadPoolState> {
        loop {
            let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while state.spawning > 0 {
                state = self.spawn_done.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if state.exiting.is_empty() {
                return state;
            }
            let to_join = std::mem::take(&mut state.exiting);
            drop(state);
            for handle in to_join {
                let _ = handle.join();
            }
        }
    }

    /// Dispatches each job in `tasks` either to a parked idle worker or to a newly spawned worker
    /// thread. If spawning a new OS thread fails, that job is dropped immediately (just like a
    /// failed `spawn_scoped` call), leaving the remaining workers or caller to handle its chunks.
    fn submit(&self, mut tasks: Vec<Box<dyn FnOnce() + Send>>) {
        if tasks.is_empty() {
            return;
        }
        let now_gen = crate::par::fork_generation();
        let (reap, spawn_jobs) = {
            let mut state = self.lock();
            state.renew(now_gen);
            let reap = std::mem::take(&mut state.exiting);
            let free_idle = state.idle.len().saturating_sub(state.queue.len());
            let reuse = free_idle.min(tasks.len());
            let remaining = tasks.split_off(reuse);
            if reuse > 0 {
                state.queue.extend(tasks);
                // Those woken before that have not taken their task yet are still among them.
                for worker in state.idle.iter().rev().take(state.queue.len()) {
                    worker.notify_one();
                }
            }
            let mut jobs = Vec::with_capacity(remaining.len());
            for job in remaining {
                let id = state.next_id;
                state.next_id = state.next_id.wrapping_add(1).max(1);
                jobs.push((id, job));
            }
            state.spawning += jobs.len();
            (reap, jobs)
        };
        for handle in reap {
            let _ = handle.join();
        }
        if spawn_jobs.is_empty() {
            return;
        }
        let spawned_count = spawn_jobs.len();
        let mut spawned = Vec::with_capacity(spawned_count);
        for (id, job) in spawn_jobs {
            if let Ok(handle) = std::thread::Builder::new().spawn(move || Self::worker_loop(id, now_gen, job)) {
                spawned.push((id, handle));
            }
        }
        let reap_now = {
            let mut state = self.lock();
            state.spawning = state.spawning.saturating_sub(spawned_count);
            let mut reap_now = Vec::new();
            if state.fork_gen == now_gen {
                for (id, handle) in spawned {
                    if state.exited_early.remove(&id) {
                        reap_now.push(handle);
                    } else {
                        state.handles.insert(id, handle);
                    }
                }
            } else {
                std::mem::forget(spawned);
            }
            if state.spawning == 0 {
                self.spawn_done.notify_all();
            }
            reap_now
        };
        for handle in reap_now {
            let _ = handle.join();
        }
    }

    fn worker_loop(worker_id: u64, my_gen: u64, first_job: Box<dyn FnOnce() + Send>) {
        struct ExitGuard {
            worker_id: u64,
            my_gen: u64,
            retired: bool,
        }
        impl ExitGuard {
            fn retire_locked(&mut self, state: &mut DecodeThreadPoolState) {
                if self.retired {
                    return;
                }
                self.retired = true;
                if state.fork_gen == self.my_gen {
                    if let Some(handle) = state.handles.remove(&self.worker_id) {
                        state.exiting.push(handle);
                    } else {
                        state.exited_early.insert(self.worker_id);
                    }
                }
            }
        }
        impl Drop for ExitGuard {
            fn drop(&mut self) {
                if !self.retired {
                    let mut state = DECODE_POOL.lock();
                    self.retire_locked(&mut state);
                }
            }
        }

        // Keep idle decode workers alive across short inter-request gaps in tiled reads so
        // repeated strips do not churn OS threads, while retiring them promptly once idle; tests
        // use a shorter timeout so pool-retirement checks finish quickly.
        #[cfg(test)]
        const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
        #[cfg(not(test))]
        const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
        let mut exit = ExitGuard { worker_id, my_gen, retired: false };
        let wake = std::sync::Arc::new(std::sync::Condvar::new());
        let mut job = Some(first_job);
        loop {
            if let Some(j) = job.take() {
                j();
            }
            let mut state = DECODE_POOL.lock();
            if state.fork_gen != my_gen {
                exit.retired = true;
                return;
            }
            if let Some(next_job) = state.queue.pop_front() {
                drop(state);
                job = Some(next_job);
                continue;
            }
            state.idle.push(wake.clone());
            #[cfg(test)]
            let tid = std::thread::current().id();
            #[cfg(test)]
            {
                state.parked_ids.push(tid);
                DECODE_POOL.parked.notify_all();
            }
            // First for as long as a file closed now would leave its tiles to the next, and longer while
            // there are some; then for the rest of the time.
            let parked = std::time::Instant::now();
            let mut watching = true;
            state.watching += 1;
            let timed_out = loop {
                #[cfg(test)]
                if state.hold_idle {
                    state = wake
                        .wait_while(state, |s| s.fork_gen == my_gen && s.queue.is_empty() && s.hold_idle)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    break false;
                }
                let until = match state.spares.until() {
                    Some(until) if watching => until,
                    None if watching => parked + crate::spare_tiles::KEEP,
                    _ => parked + IDLE_TIMEOUT,
                };
                let left = until.saturating_duration_since(std::time::Instant::now());
                let (s, wait) = wake
                    .wait_timeout_while(state, left, |s| s.fork_gen == my_gen && s.queue.is_empty())
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state = s;
                if !wait.timed_out() {
                    break false;
                }
                if !watching {
                    break true;
                }
                if state.spares.until().is_some_and(|until| until > std::time::Instant::now()) {
                    continue; // left, or used, since
                }
                watching = false;
                state.watching -= 1;
                let dropped = state.spares.clear();
                if !dropped.is_empty() {
                    drop(state);
                    drop(dropped);
                    state = DECODE_POOL.lock();
                }
            };
            if watching && state.fork_gen == my_gen {
                state.watching -= 1;
            }
            #[cfg(test)]
            state.parked_ids.retain(|&id| id != tid);
            state.idle.retain(|w| !std::sync::Arc::ptr_eq(w, &wake));
            if state.fork_gen != my_gen {
                exit.retired = true;
                return;
            }
            if let Some(next_job) = state.queue.pop_front() {
                drop(state);
                job = Some(next_job);
                continue;
            }
            if timed_out {
                exit.retire_locked(&mut state);
                return;
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
static DECODE_POOL: DecodeThreadPool = DecodeThreadPool::new();

/// The least tiles of a closed file whose memory goes back to the system at once.
#[cfg(not(target_family = "wasm"))]
const GIVE_BACK_BYTES: usize = 8 << 20;

/// Drops the decoded chunks of a file that is closed, but for the buffers that the next one may use
/// ([`crate::spare_tiles`]).
#[cfg(not(target_family = "wasm"))]
pub(crate) fn release_tiles(chunks: Vec<std::sync::Arc<crate::block_cache::CachedChunk>>) {
    if chunks.is_empty() {
        return;
    }
    // Those that no read holds any longer.
    let mut tiles: Vec<_> = chunks.into_iter().filter_map(std::sync::Arc::into_inner).map(|chunk| chunk.samples).collect();
    let bytes: usize = tiles.iter().map(crate::block_cache::samples_bytes).sum();
    let (room, others_cached) = crate::block_cache::room();
    {
        let mut state = DECODE_POOL.lock();
        state.renew(crate::par::fork_generation());
        // Held only while a worker is there to drop them, and for files read one after another: not beside
        // the tiles of another file, cached or being decoded, to whose memory they would add.
        let hold = state.watching > 0 && !others_cached && ACTIVE_DECODE_READERS.load(std::sync::atomic::Ordering::Relaxed) == 0;
        // Two less for each thread, for what the allocator keeps to itself beside them.
        state.spares.release(&mut tiles, room, hold.then(|| 2 * crate::par::threads()), std::time::Instant::now());
    }
    drop(tiles);
    if bytes >= GIVE_BACK_BYTES {
        crate::spare_tiles::give_back_freed_memory();
    }
}

/// The buffer of a tile of a file closed just before, with that tile's samples, for a chunk of `bytes` bytes
/// of samples of the type of `like`, if there is one. With `copied`, the tile is decoded into a buffer of
/// its own first: a buffer less is held for each thread that does.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn spare_tile(like: &tiff::decoder::DecodingResult, bytes: usize, copied: bool) -> Option<tiff::decoder::DecodingResult> {
    let kind = crate::spare_tiles::Kind::new(like, bytes)?;
    let less = if copied { crate::par::threads() } else { 0 };
    let mut dropped = Vec::new();
    let spare = {
        let mut state = DECODE_POOL.lock();
        state.renew(crate::par::fork_generation());
        state.spares.take(kind, less, copied, std::time::Instant::now(), &mut dropped)
    };
    drop(dropped);
    spare
}

/// Gives the buffers of `chunks`, whose samples were copied, to the next ones that a read decodes, one for
/// each thread at most. The read is to hold a [`ReusedTiles`].
#[cfg(not(target_family = "wasm"))]
pub(crate) fn reuse_tiles(chunks: &mut Vec<DecodedChunk>) {
    let most = crate::par::threads();
    for (_, tile, _) in chunks.drain(..) {
        let dropped = {
            let mut state = DECODE_POOL.lock();
            state.renew(crate::par::fork_generation());
            state.spares.reuse(tile, most, std::time::Instant::now())
        };
        drop(dropped);
    }
}

/// Of a read that keeps none of its tiles: the spare buffers are dropped at its start, which makes room for
/// its output, and at its end.
pub(crate) struct ReusedTiles(());

impl ReusedTiles {
    pub(crate) fn new() -> Self {
        drop_spare_tiles();
        Self(())
    }
}

impl Drop for ReusedTiles {
    fn drop(&mut self) {
        drop_spare_tiles();
    }
}

/// Drops the buffers that [`release_tiles`] and [`reuse_tiles`] held.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn drop_spare_tiles() {
    let dropped = DECODE_POOL.lock().spares.clear();
    drop(dropped);
}

#[cfg(target_family = "wasm")]
pub(crate) fn release_tiles(chunks: Vec<std::sync::Arc<crate::block_cache::CachedChunk>>) {
    drop(chunks);
}

#[cfg(target_family = "wasm")]
pub(crate) fn spare_tile(_like: &tiff::decoder::DecodingResult, _bytes: usize, _copied: bool) -> Option<tiff::decoder::DecodingResult> {
    None
}

#[cfg(target_family = "wasm")]
pub(crate) fn drop_spare_tiles() {}

/// Join barrier for a batch of tasks submitted to [`DECODE_POOL`].
#[cfg(not(target_family = "wasm"))]
struct TaskBarrier {
    remaining: std::sync::Mutex<usize>,
    done: std::sync::Condvar,
    panicked: std::sync::atomic::AtomicBool,
}

#[cfg(not(target_family = "wasm"))]
impl TaskBarrier {
    fn new(count: usize) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            remaining: std::sync::Mutex::new(count),
            done: std::sync::Condvar::new(),
            panicked: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Identifies the read among those that run.
    fn id(self: &std::sync::Arc<Self>) -> usize {
        std::sync::Arc::as_ptr(self) as usize
    }

    fn wait_all(self: &std::sync::Arc<Self>) {
        self.wait_all_ignoring_panic();
        // The last worker lets go of the barrier a few instructions after it signals. Were this thread
        // to let go first, the worker would free a block of this thread's allocator arena, get it again
        // for the bytes of each strip it decodes, and move those as they grow under the lock of that
        // arena. A worker that was interrupted there is not waited for long.
        for _ in 0..100 {
            if std::sync::Arc::strong_count(self) == 1 {
                break;
            }
            std::thread::yield_now();
        }
        if self.panicked.load(std::sync::atomic::Ordering::Acquire) {
            panic!("TIFF decode worker panicked");
        }
    }

    fn wait_all_ignoring_panic(&self) {
        let mut guard = self.remaining.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *guard > 0 {
            guard = self.done.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

/// Ensures pool decode tasks stop and finish before `_running` (fork gate) and `reserved`
/// (`DECODE_WORKERS`) are released, even if `place` unwinds with a panic.
#[cfg(not(target_family = "wasm"))]
struct DecodeCleanup<D: Read + Seek, T> {
    read: std::sync::Arc<SharedRead<D>>,
    rx: Option<std::sync::mpsc::Receiver<T>>,
    barrier: std::sync::Arc<TaskBarrier>,
    finished: bool,
}

#[cfg(not(target_family = "wasm"))]
impl<D: Read + Seek, T> DecodeCleanup<D, T> {
    fn finish(mut self) {
        self.finished = true;
        self.read.stop.store(true, std::sync::atomic::Ordering::Release);
        self.rx.take();
        DECODE_POOL.withdraw(self.barrier.id());
        self.barrier.wait_all();
    }
}

#[cfg(not(target_family = "wasm"))]
impl<D: Read + Seek, T> Drop for DecodeCleanup<D, T> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.read.stop.store(true, std::sync::atomic::Ordering::Release);
        self.rx.take();
        DECODE_POOL.withdraw(self.barrier.id());
        if std::thread::panicking() {
            self.barrier.wait_all_ignoring_panic();
        } else {
            self.barrier.wait_all();
        }
    }
}

#[cfg(not(target_family = "wasm"))]
struct TaskBarrierGuard(std::sync::Arc<TaskBarrier>);

#[cfg(not(target_family = "wasm"))]
impl Drop for TaskBarrierGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.panicked.store(true, std::sync::atomic::Ordering::Release);
        }
        let mut guard = self.0.remaining.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard -= 1;
        if *guard == 0 {
            self.0.done.notify_all();
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
static RECORDED_DECODE_WORKERS: std::sync::Mutex<Option<Vec<std::thread::ThreadId>>> = std::sync::Mutex::new(None);

/// Queue slots for [`decode_in_threads`]: about `workers * 2` chunks in flight. The floor of 2
/// keeps `sync_channel` from becoming a rendezvous channel, so when `batch` exceeds `workers` up
/// to `2 * batch` chunks can be queued (each slot still bounded by its bytes).
#[cfg(not(target_family = "wasm"))]
fn decode_channel_capacity(workers: usize, batch: usize) -> usize {
    (workers * 2 / batch.max(1)).max(2)
}

/// How long a read whose jobs all wait for a worker leaves it to them before it decodes on its own
/// thread: about what a large tile takes. The workers are then all busy, one ends its tile by then, and
/// one more thread would slow them down.
#[cfg(not(target_family = "wasm"))]
const WORKER_WAIT: std::time::Duration = std::time::Duration::from_millis(5);

/// The decoded bytes a worker of [`decode_in_threads`] hands over at once, about.
#[cfg(not(target_family = "wasm"))]
const CHANNEL_BATCH_BYTES: usize = 512 * 1024;

/// The chunks a worker of [`decode_in_threads`] claims at once, of at most `batch`, when one takes
/// `bytes` decoded: as many as it hands over at once. A large tile takes milliseconds to decode, and
/// a thread left with several at the end of a read would keep the others waiting.
#[cfg(not(target_family = "wasm"))]
fn claim_of(batch: usize, bytes: usize) -> usize {
    (CHANNEL_BATCH_BYTES / bytes.max(1)).clamp(1, batch)
}

/// Whether a read of this image should wait for workers held by other reads: true only for
/// compressed tiles. Raw tiles are read in less time than it takes to hand them over. Strips are as
/// wide as the image, so windows beside each other need the same ones: reads of them in step decode
/// each strip twice before the cache has it.
#[cfg(threads)]
fn waits_for_workers<R: Read + Seek>(dec: &mut tiff::decoder::Decoder<R>) -> bool {
    dec.get_chunk_type() == tiff::decoder::ChunkType::Tile
        && dec.find_tag_unsigned::<u16>(tiff::tags::Tag::Compression).is_ok_and(|c| c.is_some_and(|c| c != 1))
}

/// The chunks a worker claims before it has decoded any, by the size chunk `idx` takes decoded: one
/// when that cannot be told, which decoding it reports.
#[cfg(not(target_family = "wasm"))]
fn first_claim<R: Read + Seek>(
    dec: &mut tiff::decoder::Decoder<R>,
    codec: Option<&crate::tiff_codecs::ChunkCodec>,
    idx: u32,
    batch: usize,
) -> usize {
    // The `tiff` crate may panic on a damaged file (see `decode_chunk`).
    let bytes = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| chunk_bytes(dec, codec, idx)));
    claim_of(batch, bytes.ok().and_then(Result::ok).unwrap_or(usize::MAX))
}

/// What the jobs of one read share ([`decode_in_threads`]).
#[cfg(not(target_family = "wasm"))]
struct SharedRead<D: Read + Seek> {
    /// [`TaskBarrier::id`].
    id: usize,
    /// The next chunk to decode.
    next: std::sync::atomic::AtomicUsize,
    /// Whether the workers must stop.
    stop: std::sync::atomic::AtomicBool,
    /// The jobs that have a worker.
    running: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// The budget of workers that the read takes its part of while others wait; None when its workers
    /// are reserved until it ends.
    shared: Option<usize>,
    chunks: Box<[u32]>,
    /// The most chunks handed over at once.
    batch: usize,
    reopen: Reopen<D>,
    pool: Option<std::sync::Arc<DecoderPool<D>>>,
    extra_overhead: u64,
    ifd: usize,
    codec: Option<std::sync::Arc<crate::tiff_codecs::ChunkCodec>>,
    limit: usize,
    err: std::sync::Arc<dyn Fn(tiff::TiffError) -> crate::Error + Send + Sync>,
    cancel: Option<crate::cancel::Cancellation>,
    /// What places the chunks on the threads that decode them, rather than hand them over.
    place: Option<PlaceBatch>,
    /// The workers' range requests (over HTTP, a block evicted since the prefetch) stop with the
    /// caller's.
    #[cfg(remote)]
    cancellation: Option<crate::http::ReadCancellation>,
    /// The caller's scoped options and STAC asset read policy: a worker's HTTP reads check
    /// consent against them, as `par::map_waiting`'s threads do.
    context: crate::stac::AssetReadContext,
}

#[cfg(not(target_family = "wasm"))]
type Decoded = crate::Result<Vec<DecodedChunk>>;

#[cfg(not(target_family = "wasm"))]
impl<D: Read + Seek + Send + 'static> SharedRead<D> {
    fn job(
        self: std::sync::Arc<Self>,
        tx: std::sync::mpsc::SyncSender<Decoded>,
        guard: TaskBarrierGuard,
        decoder: Option<tiff::decoder::Decoder<D>>,
    ) -> DecodeJob {
        let running = self.running.clone();
        DecodeJob { read: self.id, running, run: Box::new(move |running| self.run(running, tx, guard, decoder)) }
    }

    /// Places the chunks decoded, or sends them to the caller. False when the read stops: the caller did,
    /// or they could not be placed.
    fn hand_over(&self, chunks: &mut Vec<DecodedChunk>, tx: &std::sync::mpsc::SyncSender<Decoded>) -> bool {
        let Some(place) = &self.place else {
            return tx.send(Ok(std::mem::replace(chunks, Vec::with_capacity(self.batch)))).is_ok();
        };
        let placed = place(chunks);
        chunks.clear();
        match placed {
            Ok(()) => true,
            Err(e) => {
                let _ = tx.send(Err(e));
                false
            }
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(std::sync::atomic::Ordering::Acquire) || self.cancel.as_ref().is_some_and(crate::cancel::Cancellation::is_cancelled)
    }

    /// Whether this read may queue a continuation job in [`DECODE_POOL`]: chunks remain, it has
    /// not been stopped, and at least one other worker is still counted in `running` so a drop
    /// will withdraw the queued job if all other workers exit.
    fn can_queue_continuation(&self) -> bool {
        self.more() && !self.stopped() && self.running.load(std::sync::atomic::Ordering::Acquire) > 0
    }

    /// Decodes chunks until none is left, or until another read's job takes this one's place, which
    /// it returns.
    fn run(
        self: std::sync::Arc<Self>,
        running: RunningJob,
        tx: std::sync::mpsc::SyncSender<Decoded>,
        guard: TaskBarrierGuard,
        decoder: Option<tiff::decoder::Decoder<D>>,
    ) -> Option<DecodeJob> {
        use std::sync::atomic::Ordering;
        // Dropped in the reverse order, after the guards below: this job's hold on the read, the
        // sender, and last the guard, on which the thread that began the read waits. That thread then
        // frees what it allocated for the read, not a worker.
        let guard = guard;
        let tx = tx;
        let read = self;
        #[cfg(test)]
        let _live = LiveWorker::enter();
        let mut running = running;
        #[cfg(remote)]
        let _cancellation = read.cancellation.as_ref().map(crate::http::ReadCancellation::enter);
        // A thread that cannot enter it (consent revoked since the read began) leaves the
        // chunks to the others, or to the caller.
        let Ok(_context) = read.context.enter() else { return None };
        let pool = read.pool.as_deref();
        if decoder.is_none() && read.stopped() {
            return None;
        }
        let mut d = match decoder {
            Some(d) => d,
            None => {
                // A decoder that an earlier read left, else a new one. A thread that cannot
                // open the file leaves the chunks to the others.
                let (at, mut d) = match pool.and_then(|p| p.take(read.ifd)) {
                    Some(spare) => spare,
                    None => {
                        let d = (read.reopen)().ok()?;
                        #[cfg(test)]
                        if let Some(p) = pool {
                            p.opened.fetch_add(1, Ordering::Relaxed);
                        }
                        (0, d)
                    }
                };
                if at != read.ifd && d.seek_to_image(read.ifd).is_err() {
                    return None;
                }
                d
            }
        };
        let (chunks, batch) = (&read.chunks, read.batch);
        let codec_ref = read.codec.as_deref();
        let mut out_batch: Vec<DecodedChunk> = Vec::with_capacity(batch);
        let mut batch_bytes = 0usize;
        let mut claim = first_claim(&mut d, codec_ref, chunks[0], batch);
        'outer: while !read.stopped() {
            let start = read.next.fetch_add(claim, Ordering::Relaxed);
            if start >= chunks.len() {
                break;
            }
            let end = (start + claim).min(chunks.len());
            for &idx in &chunks[start..end] {
                if read.stopped() {
                    break 'outer;
                }
                match decode_chunk(&mut d, codec_ref, idx, read.limit, &*read.err) {
                    Ok(decoded) => {
                        #[cfg(test)]
                        if let Some(log) = RECORDED_DECODE_WORKERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut() {
                            log.push(std::thread::current().id());
                        }
                        let bytes = crate::block_cache::samples_bytes(&decoded.1);
                        claim = claim_of(batch, bytes);
                        batch_bytes += bytes;
                        out_batch.push(decoded);
                        if out_batch.len() >= batch || batch_bytes >= CHANNEL_BATCH_BYTES {
                            batch_bytes = 0;
                            if !read.hand_over(&mut out_batch, &tx) {
                                break 'outer;
                            }
                        }
                    }
                    Err(e) => {
                        // The decoder is not kept: its state is not known.
                        let _ = tx.send(Err(e));
                        return None;
                    }
                }
            }
            if !out_batch.is_empty() {
                batch_bytes = 0;
                if !read.hand_over(&mut out_batch, &tx) {
                    break;
                }
            }
            // Room for a read that waits, when this one has more workers than its share.
            if read.shared.is_some()
                && !read.stopped()
                && read.more()
                && DECODE_POOL.others_wait(read.id)
                && running.make_room(read.share())
            {
                // The decoder is spare meanwhile: a job that is withdrawn would close the one it held, and
                // another of this read that starts first would open one more.
                let d = match pool {
                    Some(p) => p.leave_while_waiting(read.ifd, d, read.extra_overhead),
                    None => Some(d),
                };
                match DECODE_POOL.exchange(read.clone().job(tx, guard, d), || read.can_queue_continuation()) {
                    Ok(other) => return Some(other),
                    // It was taken since, or this read stopped/lost its other workers: go on with this read.
                    Err(this) => return Some(this),
                }
            }
        }
        if let Some(p) = pool {
            p.give_back_with_overhead(read.ifd, d, read.extra_overhead);
        }
        // Every chunk is claimed: a job that waits would hold the channel open.
        DECODE_POOL.withdraw(read.id);
        None
    }
}

#[cfg(not(target_family = "wasm"))]
impl<D: Read + Seek> SharedRead<D> {
    /// The workers that the read keeps while others wait: its part of the budget, by the reads there are.
    fn share(&self) -> usize {
        let readers = ACTIVE_DECODE_READERS.load(std::sync::atomic::Ordering::Relaxed).max(1);
        self.shared.map_or(usize::MAX, |limit| (limit / readers).max(1))
    }

    /// Whether chunks are left to claim.
    fn more(&self) -> bool {
        self.next.load(std::sync::atomic::Ordering::Relaxed) < self.chunks.len()
    }
}

/// Decodes chunks on several threads, each with its own decoder over the file, handing them to
/// `place` on the calling thread: as many threads as the chunks, up to [`crate::par::threads`],
/// within the budget that all reads share ([`DECODE_WORKERS`]). When other reads have the workers, the
/// jobs of a read that `waits` do so ([`DecodeThreadPool::submit_shared`]), and the calling thread
/// decodes (`decode_here`) if none gets one ([`WORKER_WAIT`]). When such a read has a chunk for each core,
/// the thread pool has at least as many threads as cores, no other read runs, and the last read of the
/// process was by the same thread and alone too ([`reads_alone`]), it has a worker less and its calling
/// thread decodes too. Any other read, and any with
/// an explicit or scoped thread limit, reserves its workers until it ends, and its calling thread decodes
/// too while other reads take their share. A thread limit counts the caller, and leaves codecs that use the
/// CPU pool to the primary decoder. Returns how many of the first chunks were decoded: a thread that cannot
/// open the file leaves its share to the caller.
#[cfg(not(target_family = "wasm"))]
#[allow(clippy::too_many_arguments)]
fn decode_in_threads<D: Read + Seek + Send + 'static>(
    waits: bool,
    reopen: Reopen<D>,
    pool: Option<&std::sync::Arc<DecoderPool<D>>>,
    extra_overhead: u64,
    ifd: usize,
    chunks: &[u32],
    codec: Option<&std::sync::Arc<crate::tiff_codecs::ChunkCodec>>,
    limit: usize,
    err: std::sync::Arc<dyn Fn(tiff::TiffError) -> crate::Error + Send + Sync>,
    cancel: Option<&crate::cancel::Cancellation>,
    on_workers: Option<PlaceBatch>,
    decode_here: &mut dyn FnMut(u32) -> crate::Result<DecodedChunk>,
    place: &mut impl FnMut(DecodedChunk) -> crate::Result<()>,
) -> crate::Result<usize> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let Some((want, minimum, worker_limit)) = resolve_decode_budget(
        chunks.len(),
        codec.is_some_and(|c| c.uses_cpu_pool()),
        crate::par::scoped_thread_limit(),
        crate::par::explicit_thread_limit,
        crate::par::pool_threads,
    ) else {
        return Ok(0);
    };
    let active_readers = ACTIVE_DECODE_READERS.load(Ordering::Relaxed).max(1);
    let waits = waits && crate::par::explicit_thread_limit().is_none() && crate::par::scoped_thread_limit().is_none();
    // The only read, of a tile for each core: this thread decodes one of them. Idle beside a worker for
    // each core, it would often leave two of them to share one: they start as it still runs, and the system
    // moves none for some milliseconds, about what a tile takes. In a longer read, it is busy placing, and
    // the tiles it decoded, kept in the cache, would be spread over its heap among the results. Threads
    // that read in turn are each alone for a moment: the next one would find a worker less.
    let lone = reads_alone(active_readers) && waits && chunks.len() == cores() && want >= cores();
    let Some(share) = fair_decode_want(want, worker_limit, minimum, active_readers, crate::par::explicit_thread_limit().is_some()) else {
        return Ok(0);
    };
    // Skip fork-gate traffic when the shared budget is already full (for example, concurrent
    // multi-threaded reads): no workers are spawned on this fast fallback path.
    if !waits && DECODE_WORKERS.load(Ordering::Relaxed) + minimum > worker_limit {
        return Ok(0);
    }
    // Placement overlaps decoding. Count the caller and keep the workers inside
    // the fork gate so no child inherits a reservation without its decoder threads.
    let Some(_running) = crate::par::count_scoped_workers() else { return Ok(0) };
    // A read that does not wait and cannot reserve workers stays serial for its entire window. Waiting
    // for space would increase latency for a small read concurrent with a larger one.
    let reserved = if !waits {
        let Some(reserved) = DecodeWorkers::reserve_from(&DECODE_WORKERS, chunks.len().min(share), worker_limit, minimum) else {
            return Ok(0);
        };
        Some(reserved)
    } else {
        None
    };
    // Waiting reads submit up to `want` jobs so they can expand once concurrent reads finish,
    // yielding workers back down to `SharedRead::share` while others wait.
    let workers = reserved.as_ref().map_or_else(|| (chunks.len().min(want) - usize::from(lone)).max(1), |r| r.count);
    // Claim contiguous runs of chunks per worker so striped files keep `NearSeek` buffer hits
    // and avoid per-strip channel wakeups; small chunk counts keep batch = 1 for load balance, and
    // so do large chunks (see `claim_of`).
    let batch = (chunks.len() / (workers * 4)).clamp(1, 32);
    // A bounded queue: decoding never runs far ahead of placing. Each slot holds up to `batch`
    // chunks (or `CHANNEL_BATCH_BYTES`), so scale the slot count down with `batch` instead of
    // buffering `workers * 2` full batches in flight at once.
    let (tx, rx) = std::sync::mpsc::sync_channel::<crate::Result<Vec<DecodedChunk>>>(decode_channel_capacity(workers, batch));
    let barrier = TaskBarrier::new(workers);
    let read = Arc::new(SharedRead {
        id: barrier.id(),
        next: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
        running: Arc::new(AtomicUsize::new(0)),
        shared: waits.then_some(worker_limit),
        chunks: Box::from(chunks),
        batch,
        reopen,
        pool: pool.cloned(),
        extra_overhead,
        ifd,
        codec: codec.cloned(),
        limit,
        err,
        cancel: cancel.cloned(),
        place: on_workers,
        #[cfg(remote)]
        cancellation: crate::http::ReadCancellation::current(),
        context: crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current()),
    });
    let guards: Vec<_> = (0..workers).map(|_| (tx.clone(), TaskBarrierGuard(barrier.clone()))).collect();
    // Declared after `_running` and `reserved` so unwind drops workers first, and before any worker starts,
    // so that none still places chunks once this function is left, however it is.
    let cleanup = DecodeCleanup { read: read.clone(), rx: Some(rx), barrier, finished: false };
    let guards = guards.into_iter();
    if waits {
        DECODE_POOL.submit_shared(guards.map(|(tx, guard)| read.clone().job(tx, guard, None)).collect(), worker_limit);
    } else {
        // One block for each, with room for a decoder, and no small one: a worker would free it, then
        // get it again for the bytes of a strip, and move those as they grow under the lock of this
        // thread's allocator arena, for which the workers would wait at each strip.
        let start = |(tx, guard)| {
            let (read, running, decoder) = (read.clone(), RunningJob::new(read.id, &read.running), None);
            let task = move || drop(read.run(running, tx, guard, decoder));
            Box::new(task) as Box<dyn FnOnce() + Send>
        };
        DECODE_POOL.submit(guards.map(start).collect());
    }
    drop(tx);
    let next = &read.next;
    let mut result = Ok(());
    let rx = cleanup.rx.as_ref().expect("receiver live");
    // Whether this thread decodes too: beside its workers when they are reserved or no other read runs,
    // else once none of its jobs has had a worker for `WORKER_WAIT`.
    let mut help = waits || active_readers > 1;
    let alone = || lone && ACTIVE_DECODE_READERS.load(Ordering::Relaxed) <= 1;
    let mut waited = std::time::Duration::ZERO;
    'recv: loop {
        let r = match rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            Err(std::sync::mpsc::TryRecvError::Empty) if help && (!waits || alone() || read.running.load(Ordering::Relaxed) == 0) => {
                if let Some(Err(e)) = cancel.map(crate::cancel::Cancellation::check) {
                    result = Err(e);
                    break 'recv;
                } else if waits && !alone() && waited < WORKER_WAIT {
                    // More readers than the workers can serve, by now: this one decodes on its own
                    // thread, as those do.
                    let readers = ACTIVE_DECODE_READERS.load(Ordering::Relaxed).max(1);
                    if fair_decode_want(want, worker_limit, minimum, readers, false).is_none() {
                        DECODE_POOL.withdraw(read.id);
                    }
                    match rx.recv_timeout(WORKER_WAIT / 10) {
                        Ok(r) => r,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            waited += WORKER_WAIT / 10;
                            continue;
                        }
                    }
                } else {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    match chunks.get(at) {
                        Some(&idx) => decode_here(idx).map(|chunk| vec![chunk]),
                        None => {
                            help = false;
                            DECODE_POOL.withdraw(read.id);
                            continue;
                        }
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => match rx.recv() {
                Ok(r) => r,
                Err(_) => break,
            },
        };
        if let Some(c) = cancel
            && let Err(e) = c.check()
        {
            result = Err(e);
            break 'recv;
        }
        match r {
            Ok(decoded_batch) => {
                for chunk in decoded_batch {
                    if let Some(c) = cancel
                        && let Err(e) = c.check()
                    {
                        result = Err(e);
                        break 'recv;
                    }
                    if let Err(e) = place(chunk) {
                        result = Err(e);
                        break 'recv;
                    }
                }
            }
            Err(e) => {
                result = Err(e);
                break 'recv;
            }
        }
    }
    // Stop the workers early on an error, drop the receiver so any blocked sender unblocks,
    // and wait for every worker to exit before releasing `_running` and `reserved`.
    cleanup.finish();
    result?;
    if let Some(c) = cancel {
        c.check()?;
    }
    Ok(next.load(Ordering::Relaxed).min(chunks.len()))
}

/// Decode worker threads running, over all reads: a read starts only as many as keep the total
/// within the applicable budget. The jobs of the others wait, or a read decodes its chunks itself, so
/// reads on several threads do not each start one thread per core.
#[cfg(not(target_family = "wasm"))]
static DECODE_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Concurrent multi-chunk readers currently inside [`decode_chunks`], used to divide the shared
/// decode worker budget fairly instead of letting one reader claim all workers and oversubscribe
/// the machine while other caller threads are actively reading.
#[cfg(not(target_family = "wasm"))]
static ACTIVE_DECODE_READERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The readers of several chunks that decode on their own threads, each on a core that the shared
/// workers then leave to it ([`shared_decode_budget`]).
#[cfg(not(target_family = "wasm"))]
static SERIAL_DECODE_READERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The workers that reads without a thread limit may have together, of `limit`.
#[cfg(not(target_family = "wasm"))]
fn shared_decode_budget(limit: usize) -> usize {
    limit.saturating_sub(SERIAL_DECODE_READERS.load(std::sync::atomic::Ordering::Relaxed))
}

/// Reserves one worker of that budget, if it has one free.
#[cfg(not(target_family = "wasm"))]
fn shared_decode_worker(limit: usize) -> Option<DecodeWorkers<'static>> {
    DecodeWorkers::reserve_from(&DECODE_WORKERS, 1, shared_decode_budget(limit), 1)
}

/// Counts a reader in [`SERIAL_DECODE_READERS`] until dropped in the same process generation, when the
/// jobs that wait get its core.
#[cfg(all(threads, not(target_family = "wasm")))]
struct SerialDecodeReader {
    forks: u64,
}

#[cfg(all(threads, not(target_family = "wasm")))]
impl SerialDecodeReader {
    fn enter() -> Self {
        crate::par::fork_safe();
        let forks = crate::par::fork_generation();
        SERIAL_DECODE_READERS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self { forks }
    }
}

#[cfg(all(threads, not(target_family = "wasm")))]
impl Drop for SerialDecodeReader {
    fn drop(&mut self) {
        if self.forks == crate::par::fork_generation() {
            SERIAL_DECODE_READERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            DECODE_POOL.start_waiting();
        }
    }
}

/// Tracks one active multi-chunk reader in [`ACTIVE_DECODE_READERS`] until dropped in the same
/// process generation.
#[cfg(all(threads, not(target_family = "wasm")))]
struct ActiveDecodeReader {
    forks: u64,
}

#[cfg(all(threads, not(target_family = "wasm")))]
impl ActiveDecodeReader {
    fn enter() -> Self {
        crate::par::fork_safe();
        let forks = crate::par::fork_generation();
        ACTIVE_DECODE_READERS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self { forks }
    }
}

#[cfg(all(threads, not(target_family = "wasm")))]
impl Drop for ActiveDecodeReader {
    fn drop(&mut self) {
        if self.forks == crate::par::fork_generation() {
            ACTIVE_DECODE_READERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

/// Fair per-reader decode worker target for `active_readers` concurrent multi-chunk readers.
///
/// A lone reader keeps its full `want`. When several callers decode concurrently, reserve one
/// logical CPU per active caller thread and split the remaining budget evenly so no single reader
/// starves its peers (and on Windows, fewer workers contend on each reader's shared file handle).
/// Without an explicit cap, readers whose share then falls below `minimum` still get that many while
/// the budget has them for every reader: two readers would leave half of four cores idle. Returns `None`
/// when the fair share is below `minimum` all the same, letting the caller threads decode directly on
/// their own threads. The number is the target of a read that reserves its workers; the others ask for all
/// the workers and pass them on ([`SharedRead::share`]).
#[cfg(not(target_family = "wasm"))]
fn fair_decode_want(want: usize, worker_limit: usize, minimum: usize, active_readers: usize, has_explicit_cap: bool) -> Option<usize> {
    let per_reader = if active_readers <= 1 {
        want
    } else {
        // Explicit caps already subtracted one slot for a single caller (`worker_limit = cap - 1`);
        // account for the remaining `active_readers - 1` callers. Default limits equal core count.
        let caller_slots = if has_explicit_cap { active_readers - 1 } else { active_readers };
        let share = worker_limit.saturating_sub(caller_slots) / active_readers;
        let enough = !has_explicit_cap && worker_limit / active_readers >= minimum;
        want.min(if enough { share.max(minimum) } else { share })
    };
    (per_reader >= minimum).then_some(per_reader)
}

/// Number of GeoTIFF decode workers currently reserved across all reads.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn active_decode_workers() -> usize {
    DECODE_WORKERS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Clears [`DECODE_WORKERS`] and the counts of readers in a child after `fork()`
/// (async-signal-safe atomic stores). Surviving guards from the parent carry the previous fork
/// generation and skip their decrement when dropped in the child.
#[cfg(all(unix, not(target_family = "wasm")))]
pub(crate) fn reset_decode_workers_after_fork() {
    DECODE_WORKERS.store(0, std::sync::atomic::Ordering::SeqCst);
    ACTIVE_DECODE_READERS.store(0, std::sync::atomic::Ordering::SeqCst);
    SERIAL_DECODE_READERS.store(0, std::sync::atomic::Ordering::SeqCst);
}

/// Worker threads reserved for one read, given back when dropped in the same process generation.
#[cfg(not(target_family = "wasm"))]
struct DecodeWorkers<'a> {
    count: usize,
    total: &'a std::sync::atomic::AtomicUsize,
    forks: u64,
}

#[cfg(not(target_family = "wasm"))]
impl<'a> DecodeWorkers<'a> {
    /// Up to `want` workers within the total, or None if that leaves less than `minimum`.
    fn reserve_from(total: &'a std::sync::atomic::AtomicUsize, want: usize, limit: usize, minimum: usize) -> Option<Self> {
        use std::sync::atomic::Ordering;
        let forks = crate::par::fork_generation();
        let mut running = total.load(Ordering::Relaxed);
        loop {
            let n = want.min(limit.saturating_sub(running));
            if n < minimum {
                return None;
            }
            match total.compare_exchange_weak(running, running + n, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(Self { count: n, total, forks }),
                Err(now) => running = now,
            }
        }
    }
}

/// The default decode worker budget over all reads: the machine's cores, or the thread count
/// when it is set higher. Each read can start up to `threads` workers, so reads on several
/// callers can keep every core busy even when `RAYON_NUM_THREADS` is lower.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn decode_worker_limit(threads: usize) -> usize {
    cores().max(threads)
}

/// Whether this read, which found `readers` in progress with itself, is the only one, and so was the one
/// before it, by the same thread, if there was any. Every read that reaches [`decode_in_threads`] counts,
/// whatever its chunks. A thread may be taken for one that has ended, which only changes who decodes a chunk.
#[cfg(not(target_family = "wasm"))]
fn reads_alone(readers: usize) -> bool {
    use std::sync::atomic::{AtomicUsize, Ordering};
    /// The address of `HERE` in the thread that made the last read; 0 before any, 1 if it was not alone.
    static LAST: AtomicUsize = AtomicUsize::new(0);
    thread_local!(static HERE: u16 = const { 0 });
    let here = if readers > 1 { 1 } else { HERE.with(|here| std::ptr::from_ref(here).addr()) };
    let last = LAST.swap(here, Ordering::Relaxed);
    readers <= 1 && (last == 0 || last == here)
}

/// The machine's cores that this process may use.
#[cfg(not(target_family = "wasm"))]
fn cores() -> usize {
    static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get))
}

/// The decode workers that no read holds now, of [`decode_worker_limit`]: about as many as the next
/// read can start (reads starting at once may take them first).
#[cfg(not(target_family = "wasm"))]
pub(crate) fn decode_workers_free() -> usize {
    let scoped = crate::par::scoped_thread_limit();
    if scoped == Some(1) {
        return 0;
    }
    let threads = crate::par::pool_threads();
    let limit = crate::par::explicit_thread_limit().map_or_else(|| decode_worker_limit(threads), |cap| cap - 1);
    let free = limit.saturating_sub(DECODE_WORKERS.load(std::sync::atomic::Ordering::Relaxed));
    match scoped {
        Some(cap) => free.min(cap.saturating_sub(1)),
        None => free,
    }
}

/// Reserve copy threads from the same explicit or scoped budget as decoding. The calling thread
/// keeps one slot; a read without an explicit or scoped cap retains the usual separate copy workers.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn reserve_copy_workers(groups: usize) -> Option<impl Drop> {
    match (crate::par::explicit_thread_limit(), crate::par::scoped_thread_limit()) {
        (Some(cap), _) => DecodeWorkers::reserve_from(&DECODE_WORKERS, groups, cap - 1, groups),
        (None, Some(_)) => DecodeWorkers::reserve_from(&DECODE_WORKERS, groups, decode_worker_limit(crate::par::pool_threads()), groups),
        (None, None) => Some(DecodeWorkers { count: 0, total: &DECODE_WORKERS, forks: crate::par::fork_generation() }),
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for DecodeWorkers<'_> {
    fn drop(&mut self) {
        // A guard inherited from the parent across `fork()` must not decrement or underflow
        // the child's freshly reset counter.
        if self.count > 0 && self.forks == crate::par::fork_generation() {
            self.total.fetch_sub(self.count, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

/// Decode worker threads alive, and the most there were at once.
#[cfg(test)]
pub(crate) static LIVE_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static PEAK_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Decode and copy workers together, to check explicit CPU caps without changing the default
/// decode-only counter (default copy workers have their own sizing policy).
#[cfg(test)]
pub(crate) static LIVE_CPU_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static PEAK_CPU_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Counts a worker thread, recording decoder workers separately from copy workers.
#[cfg(test)]
pub(crate) struct LiveWorker(bool);

#[cfg(test)]
impl LiveWorker {
    fn enter() -> Self {
        use std::sync::atomic::Ordering;
        let live = LIVE_WORKERS.fetch_add(1, Ordering::AcqRel) + 1;
        PEAK_WORKERS.fetch_max(live, Ordering::AcqRel);
        Self::cpu(true)
    }

    pub(crate) fn enter_copy() -> Self {
        Self::cpu(false)
    }

    fn cpu(decoder: bool) -> Self {
        use std::sync::atomic::Ordering;
        let live = LIVE_CPU_WORKERS.fetch_add(1, Ordering::AcqRel) + 1;
        PEAK_CPU_WORKERS.fetch_max(live, Ordering::AcqRel);
        Self(decoder)
    }
}

#[cfg(test)]
impl Drop for LiveWorker {
    fn drop(&mut self) {
        if self.0 {
            LIVE_WORKERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
        LIVE_CPU_WORKERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Decodes chunks on the thread pool of WebAssembly built with threads, a few per thread at a
/// time, each thread with its own decoder over the TIFF's bytes, and hands them to `place` on the
/// calling thread. Returns how many of the first chunks were decoded (none without a pool).
#[cfg(all(threads, target_family = "wasm"))]
#[allow(clippy::too_many_arguments)]
fn decode_in_threads<D: Read + Seek + Send + 'static>(
    _waits: bool,
    reopen: Reopen<D>,
    _pool: Option<&std::sync::Arc<DecoderPool<D>>>,
    _extra_overhead: u64,
    ifd: usize,
    chunks: &[u32],
    codec: Option<&std::sync::Arc<crate::tiff_codecs::ChunkCodec>>,
    limit: usize,
    err: std::sync::Arc<dyn Fn(tiff::TiffError) -> crate::Error + Send + Sync>,
    cancel: Option<&crate::cancel::Cancellation>,
    _on_workers: Option<PlaceBatch>,
    _decode_here: &mut dyn FnMut(u32) -> crate::Result<DecodedChunk>,
    place: &mut impl FnMut(DecodedChunk) -> crate::Result<()>,
) -> crate::Result<usize> {
    let workers = crate::par::threads().min(chunks.len());
    if workers <= 1 {
        return Ok(0);
    }
    let open = || -> crate::Result<tiff::decoder::Decoder<D>> {
        let mut d = reopen()?;
        if ifd != 0 {
            d.seek_to_image(ifd).map_err(&*err)?;
        }
        Ok(d)
    };
    let codec_ref = codec.map(std::sync::Arc::as_ref);
    // A batch at a time: decoding never runs far ahead of placing.
    for batch in chunks.chunks(workers * 4) {
        if let Some(c) = cancel {
            c.check()?;
        }
        let decoded = crate::par::map_init(batch, open, |d, &idx| -> crate::Result<DecodedChunk> {
            if let Some(c) = cancel {
                c.check()?;
            }
            let d = d.as_mut().map_err(|e| match e {
                crate::Error::DecodedLimitExceeded { resource, limit } => crate::Error::DecodedLimitExceeded { resource, limit: *limit },
                crate::Error::Io(io) if io.kind() == std::io::ErrorKind::OutOfMemory => {
                    crate::Error::Io(std::io::Error::new(io.kind(), io.to_string()))
                }
                crate::Error::Io(io) if io.get_ref().is_some_and(|e| e.is::<crate::sparse::NotFetched>()) => {
                    let missing = io.get_ref().and_then(|e| e.downcast_ref::<crate::sparse::NotFetched>()).unwrap();
                    crate::Error::Io(std::io::Error::new(io.kind(), crate::sparse::NotFetched { offset: missing.offset }))
                }
                e if e.is_resource_refusal() => crate::Error::ResourceLimit(e.to_string()),
                e => crate::Error::InvalidData(e.to_string()),
            })?;
            decode_chunk(d, codec_ref, idx, limit, &*err)
        });
        for c in decoded {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            place(c?)?;
        }
    }
    Ok(chunks.len())
}

/// Reads a GeoTIFF (or BigTIFF, or COG) into memory: the full-resolution image of the first IFD.
pub(crate) fn read_geotiff(path: &std::path::Path) -> crate::Result<crate::RasterDataset> {
    read_geotiff_with_limits(path, crate::TiffReadLimits::from_config()?)
}

pub(crate) fn read_geotiff_with_limits(path: &std::path::Path, limits: crate::cog::TiffReadLimits) -> crate::Result<crate::RasterDataset> {
    use crate::Error;
    use crate::cog::{ChunkGeom, Window, place};
    use crate::raster::RasterData;
    use tiff::decoder::DecodingResult;
    use tiff::tags::Tag;

    let path_str = path.display().to_string();
    let err_arc: std::sync::Arc<dyn Fn(tiff::TiffError) -> Error + Send + Sync> = std::sync::Arc::new(move |e: tiff::TiffError| match e {
        tiff::TiffError::LimitsExceeded => limits.error()(e),
        tiff::TiffError::IoError(e) if e.kind() == std::io::ErrorKind::OutOfMemory => Error::Io(e),
        e => Error::InvalidData(format!("{path_str}: {e}")),
    });
    let tiff_err = |e| err_arc(e);
    let mut file = FileCursor::new(std::fs::File::open(path)?);
    let mut tags = read_geo_tags_from(crate::vfs::NearSeek::new(&mut file)).unwrap_or_default();
    tags.check_structure()?;
    tags.apply_sidecar_crs(path);
    tags.warn_unreadable(&path.display().to_string());
    // The decoder rejects palette images; read their indices as grayscale instead.
    let mut dec = file_decoder(file, &tags, limits, path)?;
    let (w, h) = dec.dimensions().map_err(tiff_err)?;
    check_open(&mut dec, tiff_err)?;
    let stored_bits =
        dec.find_tag_unsigned_vec::<u16>(Tag::BitsPerSample).map_err(tiff_err)?.and_then(|bits| bits.first().copied()).unwrap_or(1);
    let (w, h) = (w as usize, h as usize);
    let samples = dec.find_tag_unsigned::<u16>(Tag::SamplesPerPixel).map_err(tiff_err)?.unwrap_or(1).max(1) as usize;
    let planar = dec.find_tag_unsigned::<u16>(Tag::PlanarConfiguration).map_err(tiff_err)? == Some(2);
    // Complex samples are two bands each, their real then their imaginary parts, which a chunk
    // holds as two samples (see `RasterDataset::complex`).
    let (data_type, complex) = crate::cog::sample_type(&mut dec)?;
    let parts = if complex { 2 } else { 1 };
    let (cw, ch) = dec.chunk_dimensions();
    let (cw, ch) = (cw as usize, ch as usize);
    let across = w.div_ceil(cw);
    let down = h.div_ceil(ch);
    let per_plane = across * down;
    let plane_count = if planar { samples } else { 1 };
    let raster_len = crate::dataset::fallible::len(&[w, h, samples, parts], "the raster")?;
    let chunk_count = crate::dataset::fallible::len(&[plane_count, per_plane], "the TIFF chunk list")?;
    if chunk_count > u32::MAX as usize {
        return Err(Error::InvalidData(format!("{}: {chunk_count} chunks", path.display())));
    }
    // What the header declares, then the buffer it asks for, refused before any chunk is decoded:
    // a file of a few hundred kilobytes can declare gigabytes (every chunk pointing to the same
    // compressed block), and a buffer allocated beyond the usable memory kills the process as its
    // pages are written.
    crate::declared::check(w, h, samples * parts, data_type, complex)?;
    crate::dataset::fallible::check_raster_buffer("the raster", w, h, samples * parts, data_type)?;
    let spp = if planar { parts } else { samples * parts };
    let window = Window::full(w, h);
    // Each sample of a chunk (each part of a complex one) goes to its band.
    let maps: Vec<Vec<(usize, usize)>> = if planar {
        (0..samples).map(|p| (0..parts).map(|i| (i, p * parts + i)).collect()).collect()
    } else {
        vec![(0..samples * parts).map(|s| (s, s)).collect()]
    };
    let mut chunks: Vec<u32> = Vec::new();
    crate::dataset::fallible::reserve(&mut chunks, chunk_count, "the TIFF chunk list")?;
    // Compressed chunks whose stored bytes run past the end of the file: refused, as GDAL does.
    let compression = dec.find_tag_unsigned::<u16>(Tag::Compression).map_err(tiff_err)?.unwrap_or(1);
    // The chunk tables. `Decoder::new` read them when it opened the file, under
    // `Limits::default()`, and they are read a second time here: a compressed image's codec below
    // keeps them rather than decoding the tags again, and an uncompressed image needs them only to
    // find its chunks left out. An uncompressed image's are read under the same limits as at
    // open, not under the chunk limit, which bounds the chunks decoded, not the tables, so this
    // read cannot fail for a file that opened. Were it to fail, the file is refused: decoding
    // every chunk instead would read the chunks left out from offset 0.
    let chunk_tables = if compression == 1 {
        let len = dec.inner().get_ref().get_ref().len()?;
        dec = dec.with_limits(tiff::decoder::Limits::default());
        let read = ChunkTables::read(&mut dec);
        dec = dec.with_limits(limits.tiff_within(len));
        read
    } else {
        ChunkTables::read(&mut dec)
    }
    .map_err(tiff_err)?;
    // Chunks without bytes (left out of a sparse file) are not decoded: see `data` below.
    chunks.extend((0..chunk_count).filter(|i| chunk_tables.counts.get(*i).is_none_or(|n| *n > 0)).map(|i| i as u32));
    let codec_tables = if compression != 1 {
        let stored = chunk_tables.offsets.iter().copied().zip(chunk_tables.counts.iter().copied());
        check_stored_chunks(compression, stored, dec.inner().get_ref().get_ref().len()?)?;
        Some(std::sync::Arc::new(chunk_tables))
    } else {
        None
    };

    // Band-major output, typed after the first chunk decoded; with chunks left out, first filled
    // with nodata (each band's), or 0, which their pixels read as, as by window.
    let mut data: Option<RasterData> = None;
    if chunks.len() < chunk_count {
        let bands: Vec<_> = (1..=samples * parts).collect();
        data = Some(crate::cog::nodata_filled(&tags, data_type, &bands, parts, w * h, raster_len)?);
    }
    let file = dec.inner().get_ref().get_ref().clone();
    let tags = std::sync::Arc::new(tags);
    let path_owned = path.to_path_buf();
    let reopen: Reopen<PatchedReader<crate::vfs::NearSeek<FileCursor>>> = {
        let tags = tags.clone();
        std::sync::Arc::new(move || file_decoder(file.clone(), &tags, limits, &path_owned))
    };
    // The compressions the `tiff` crate does not decode (alone), with the same limit.
    let codec = crate::tiff_codecs::ChunkCodec::new(&mut dec, limits.chunk_bytes, codec_tables).map_err(tiff_err)?.map(std::sync::Arc::new);
    decode_chunks(
        &mut dec,
        Some(reopen),
        None,
        0,
        0,
        &chunks,
        codec.as_ref(),
        limits.chunk_bytes,
        err_arc.clone(),
        None,
        None,
        |(idx, chunk, (dw, dh))| {
            let idx = idx as usize;
            let (plane, rest) = (idx / per_plane, idx % per_plane);
            let geom = ChunkGeom { x0: (rest % across) * cw, y0: (rest / across) * ch, dw, dh, spp };
            let map = &maps[if planar { plane } else { 0 }];
            macro_rules! place {
            ($($out:ident <- $res:ident),*) => {
                match chunk {
                    $(DecodingResult::$res(v) => {
                        let out = match &mut data {
                            Some(out) => out,
                            None => data.insert(RasterData::$out(crate::dataset::fallible::filled(raster_len, Default::default(), "the raster")?)),
                        };
                        let RasterData::$out(out) = out else {
                            return Err(Error::InvalidData("TIFF chunks differ in sample type".into()));
                        };
                        place(out, &v, &geom, window, map);
                    })*
                    DecodingResult::F16(v) => {
                        let out = match &mut data {
                            Some(out) => out,
                            None => data.insert(RasterData::F32(crate::dataset::fallible::filled(raster_len, 0.0, "the raster")?)),
                        };
                        let RasterData::F32(out) = out else {
                            return Err(Error::InvalidData("TIFF chunks differ in sample type".into()));
                        };
                        let mut f = Vec::new();
                        crate::dataset::fallible::reserve(&mut f, v.len(), "a TIFF chunk")?;
                        f.extend(v.iter().map(|x| x.to_f32()));
                        let v = f;
                        place(out, &v, &geom, window, map);
                    }
                }
            };
        }
            place!(U8 <- U8, U16 <- U16, U32 <- U32, U64 <- U64, I8 <- I8, I16 <- I16, I32 <- I32, I64 <- I64, F32 <- F32, F64 <- F64);
            Ok(())
        },
    )?;
    let data = data.ok_or_else(|| Error::InvalidData(format!("{}: no image data", path.display())))?;
    // CMYK as GDAL reads it, as RGBA (as the lazy reader does).
    // Its bands' colour interpretations are the tags' (`GeoTags::band_properties`), which apply
    // the same rule.
    let (data, samples) = match data {
        RasterData::U8(v) if crate::cog::reads_cmyk_as_rgba(&mut dec, samples, crate::raster::DataType::U8)? => {
            (crate::cog::cmyk_to_rgba(&v[..4 * w * h], w * h, &[1, 2, 3, 4])?, 4)
        }
        data => (data, samples * parts),
    };
    let cfg = crate::raster::RasterConfig {
        cols: w,
        rows: h,
        bands: samples,
        nodata: tags.nodata.unwrap_or(-9999.0),
        data_type: data.data_type(),
        crs: tags.crs_info(),
        metadata: tags.metadata.clone(),
        ..Default::default()
    };
    let raster = crate::pixel::raster_from_data(cfg, data)?;
    let has_nodata = tags.nodata.is_some();
    let mut ds = crate::RasterDataset::with_driver(raster, crate::formats::RasterDriver::GTiff, has_nodata);
    ds.complex = complex;
    ds.set_sample_bits(stored_bits);
    ds.band_metadata = tags.band_properties.clone();
    // After the stored width's `IMAGE_STRUCTURE` domain (`set_sample_bits`).
    ds.metadata_domains.extend(tags.metadata_domains.iter().cloned());
    ds.color_table = tags.color_table.clone();
    ds.gcps = tags.gcps.clone();
    if !tags.band_nodata.is_empty() {
        // Each band of the raster, both parts of a complex band with that band's value.
        ds.band_nodata = (0..samples)
            .map(|r| {
                let b = r / parts + 1;
                tags.band_nodata.iter().find(|(i, _)| *i == b).map(|(_, v)| *v).or(tags.nodata)
            })
            .collect();
        ds.has_nodata = ds.band_nodata[0].is_some();
        ds.raster.nodata = ds.band_nodata[0].unwrap_or(-9999.);
    }
    ds.geotransform_present = Some(tags.geo_transform.is_some());
    match tags.corner_geo_transform() {
        Some(gt) => ds.set_geo_transform(gt),
        None => {
            let r = &mut ds.raster;
            r.cell_size_x = 1.0;
            r.cell_size_y = 1.0;
            r.x_min = 0.0;
            r.y_min = 0.0;
        }
    }
    Ok(ds)
}

/// A reader that replaces two bytes at some file offsets.
pub(crate) struct PatchedReader<R> {
    inner: R,
    pos: u64,
    patches: Vec<(u64, [u8; 2])>,
}

impl<R> PatchedReader<R> {
    /// Wraps a reader positioned at the start of a TIFF, so that its palette images read as
    /// grayscale (the decoder rejects palette images).
    pub(crate) fn new(inner: R, tags: &GeoTags) -> Self {
        let gray = if tags.little_endian { [1u8, 0] } else { [0u8, 1] };
        Self { inner, pos: 0, patches: tags.palette_photometric_offsets.iter().map(|off| (*off, gray)).collect() }
    }

    /// The wrapped reader.
    pub(crate) fn get_ref(&self) -> &R {
        &self.inner
    }
}

impl<R: Read> Read for PatchedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        for (off, bytes) in &self.patches {
            for (i, b) in bytes.iter().enumerate() {
                let at = off + i as u64;
                if at >= self.pos && at < self.pos + n as u64 {
                    buf[(at - self.pos) as usize] = *b;
                }
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Seek> Seek for PatchedReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.pos = self.inner.seek(pos)?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn workers_claim_large_chunks_one_at_a_time() {
        // Strips of 4 KiB in runs, tiles of 256 x 256 bytes a few at a time.
        assert_eq!(super::claim_of(32, 4 << 10), 32);
        assert_eq!(super::claim_of(32, 64 << 10), 8);
        // Tiles of 512 x 512 RGB pixels.
        assert_eq!(super::claim_of(4, 3 * 512 * 512), 1);
        assert_eq!(super::claim_of(4, 0), 4);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_first_claim_counts_the_bytes_of_the_samples() {
        fn first_claim<C: tiff::encoder::colortype::ColorType>(pixels: &[C::Inner]) -> usize
        where
            [C::Inner]: tiff::encoder::TiffValue,
        {
            let mut file = std::io::Cursor::new(Vec::new());
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).unwrap();
            let mut image = encoder.new_image::<C>(256, 512).unwrap();
            image.rows_per_strip(256).unwrap();
            image.write_data(pixels).unwrap();
            let file = std::io::Cursor::new(file.into_inner());
            super::first_claim(&mut tiff::decoder::Decoder::new(file).unwrap(), None, 0, 32)
        }
        use tiff::encoder::colortype::{Gray8, Gray32Float, RGB8};
        // Strips of 256 x 256 pixels: 64, 192 and 256 KiB.
        assert_eq!(first_claim::<Gray8>(&[0; 256 * 512]), 8);
        assert_eq!(first_claim::<RGB8>(&[0; 3 * 256 * 512]), 2);
        assert_eq!(first_claim::<Gray32Float>(&[0.0; 256 * 512]), 2);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn decode_channel_capacity_scales_with_batch_size() {
        assert_eq!(super::decode_channel_capacity(1, 1), 2);
        assert_eq!(super::decode_channel_capacity(4, 1), 8);
        assert_eq!(super::decode_channel_capacity(16, 1), 32);
        assert_eq!(super::decode_channel_capacity(16, 8), 4);
        assert_eq!(super::decode_channel_capacity(16, 32), 2);
    }

    /// Reference: GDAL 3.13.3 reads this GDAL-authored CFloat16 fixture through the optional
    /// backend. Both native entry points must preserve Unsupported rather than guess its type.
    #[test]
    fn unsupported_tiff_sample_errors_are_preserved_for_eager_and_lazy_reads() {
        let path = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/translate_complex_half.tif"));
        let limits = crate::TiffReadLimits::unlimited();
        let eager = super::read_geotiff_with_limits(path, limits).map(|_| ()).unwrap_err();
        let lazy = crate::LazyRaster::open_tiff_with_limits(path.to_str().unwrap(), limits).map(|_| ()).unwrap_err();
        assert!(matches!(&eager, crate::Error::Unsupported(_)), "{eager:?}");
        assert!(matches!(&lazy, crate::Error::Unsupported(_)), "{lazy:?}");
        assert_eq!(eager.to_string(), lazy.to_string());
    }

    /// A COG's `OVERVIEW_RESAMPLING` item is read when asked for (a copy of its overviews), not
    /// parsed from the `GDAL_METADATA` tag by every open.
    #[test]
    fn a_cogs_overview_resampling_is_read_when_asked_for() {
        let cfg = crate::RasterConfig { cols: 200, rows: 200, data_type: crate::DataType::U8, ..Default::default() };
        let ds =
            crate::RasterDataset::new(crate::Raster::from_data(cfg, (0..200 * 200).map(|i| (i % 251) as f64).collect()).unwrap(), false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cog.tif");
        let options = crate::RasterWriteOptions {
            driver: Some(crate::formats::RasterDriver::Cog),
            creation_options: vec![("BLOCKSIZE".into(), "64".into())],
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
        assert!(super::read_geo_tags(&path).unwrap().overview_resampling.is_none());
        let mut lazy = crate::LazyRaster::open_tiff(path.to_str().unwrap()).unwrap().unwrap();
        assert_eq!(lazy.copied_overview_resampling().as_deref(), Some("CUBIC"));
    }

    #[test]
    fn metadata_follows_large_ifd_chains_after_the_decoded_prefix() {
        fn number(out: &mut Vec<u8>, value: u64, width: usize, little_endian: bool) {
            if little_endian {
                out.extend_from_slice(&value.to_le_bytes()[..width]);
            } else {
                out.extend_from_slice(&value.to_be_bytes()[8 - width..]);
            }
        }
        for big in [false, true] {
            for le in [false, true] {
                let (header_len, count_len, entry_len, pointer_len, value_offset) = if big { (16, 8, 20, 8, 12) } else { (8, 2, 12, 4, 8) };
                let count = 5000;
                let second = header_len + count_len + count * entry_len + pointer_len;
                let mut bytes = Vec::new();
                bytes.extend_from_slice(if le { b"II" } else { b"MM" });
                number(&mut bytes, if big { 43 } else { 42 }, 2, le);
                if big {
                    number(&mut bytes, 8, 2, le);
                    number(&mut bytes, 0, 2, le);
                }
                number(&mut bytes, header_len as u64, pointer_len, le);
                for next in [second, 0] {
                    number(&mut bytes, count as u64, count_len, le);
                    for entry in 0..count {
                        let palette = entry == 0;
                        number(&mut bytes, if palette { u64::from(PHOTOMETRIC) } else { 50000 }, 2, le);
                        number(&mut bytes, if palette { 3 } else { 4 }, 2, le);
                        number(&mut bytes, 1, if big { 8 } else { 4 }, le);
                        // A SHORT is left-aligned in the inline field even in big-endian TIFFs.
                        if palette {
                            number(&mut bytes, 3, 2, le);
                            bytes.resize(bytes.len() + pointer_len - 2, 0);
                        } else {
                            number(&mut bytes, 0, pointer_len, le);
                        }
                    }
                    number(&mut bytes, next as u64, pointer_len, le);
                }
                let tags = try_read_geo_tags_from(std::io::Cursor::new(bytes)).unwrap().unwrap();
                assert_eq!(
                    tags.palette_photometric_offsets,
                    [(header_len + count_len + value_offset) as u64, (second + count_len + value_offset) as u64],
                    "big={big}, le={le}",
                );
            }
        }
        // A forged BigTIFF count cannot wrap the seek to an earlier file position.
        let mut bytes = b"II\x2b\0\x08\0\0\0\x10\0\0\0\0\0\0\0".to_vec();
        bytes.extend_from_slice(&u64::MAX.to_le_bytes());
        bytes.resize(bytes.len() + 4096 * 20, 0);
        let error = try_read_geo_tags_from(std::io::Cursor::new(bytes)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("directory offset overflow"));
    }

    #[test]
    fn metadata_read_keeps_read_and_seek_errors() {
        struct FailingReader {
            bytes: std::io::Cursor<Vec<u8>>,
            fail_at: u64,
            fail_seek: bool,
            read_bytes: usize,
        }
        impl Read for FailingReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.bytes.position() >= self.fail_at {
                    return Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "directory request failed"));
                }
                let n = buffer.len().min((self.fail_at - self.bytes.position()) as usize);
                let read = self.bytes.read(&mut buffer[..n])?;
                self.read_bytes += read;
                Ok(read)
            }
        }
        impl Seek for FailingReader {
            fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
                if self.fail_seek {
                    return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "seek refused"));
                }
                self.bytes.seek(position)
            }
        }
        // A classic TIFF with one out-of-line ModelPixelScale tag and a second IFD.
        let mut bytes = b"II\x2a\0\x08\0\0\0".to_vec();
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&MODEL_PIXEL_SCALE.to_le_bytes());
        bytes.extend_from_slice(&12u16.to_le_bytes());
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&26u32.to_le_bytes());
        bytes.extend_from_slice(&50u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 24]);
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        let mut first = FailingReader { bytes: std::io::Cursor::new(bytes.clone()), fail_at: 50, fail_seek: false, read_bytes: 0 };
        assert!(read_first_geo_tags_from(&mut first).unwrap().is_some());
        assert_eq!(first.read_bytes, 46, "first-image metadata does not read chain pointers or later directories");
        let mut full = FailingReader { bytes: std::io::Cursor::new(bytes.clone()), fail_at: u64::MAX, fail_seek: false, read_bytes: 0 };
        assert!(try_read_geo_tags_from(&mut full).unwrap().is_some());
        assert_eq!(full.read_bytes, 56);
        for fail_at in [0, 8, 10, 26, 50, 52] {
            let source = FailingReader { bytes: std::io::Cursor::new(bytes.clone()), fail_at, fail_seek: false, read_bytes: 0 };
            let error = try_read_geo_tags_from(source).expect_err("read failure must propagate");
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
            assert_eq!(error.to_string(), "directory request failed");
            let source = FailingReader { bytes: std::io::Cursor::new(bytes.clone()), fail_at, fail_seek: false, read_bytes: 0 };
            assert_eq!(read_geo_tags_from(source).is_some(), fail_at >= 50, "best-effort first-image tags at {fail_at}");
        }
        let source = FailingReader { bytes: std::io::Cursor::new(bytes.clone()), fail_at: u64::MAX, fail_seek: true, read_bytes: 0 };
        assert_eq!(try_read_geo_tags_from(source).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert!(try_read_geo_tags_from(std::io::Cursor::new(bytes)).unwrap().is_some());
        assert!(try_read_geo_tags_from(std::io::Cursor::new(b"not tiff")).unwrap().is_none());
    }

    #[test]
    #[cfg(fs)]
    fn eager_reads_retain_first_image_metadata_after_directory_failures() {
        use std::io::Cursor;
        use tiff::tags::Tag;

        let directory = tempfile::tempdir().unwrap();
        for affine in [false, true] {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut encoder = tiff::encoder::TiffEncoder::new(&mut cursor).unwrap();
                let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(2, 2).unwrap();
                image.encoder().write_tag(Tag::GeoKeyDirectoryTag, &[1u16, 1, 0, 2, 1024, 0, 1, 2, 2048, 0, 1, 4326][..]).unwrap();
                if affine {
                    image.encoder().write_tag(Tag::ModelPixelScaleTag, &[2.0, 2.0, 0.0][..]).unwrap();
                }
                let tiepoints = [0.0, 0.0, 0.0, 10.0, 20.0, 0.0, 2.0, 0.0, 0.0, 14.0, 20.0, 0.0, 0.0, 2.0, 0.0, 10.0, 16.0, 0.0];
                image.encoder().write_tag(Tag::ModelTiepointTag, &tiepoints[..if affine { 6 } else { 18 }]).unwrap();
                image.write_data(&[1, 2, 3, 4]).unwrap();
            }
            let original = cursor.into_inner();
            let path = directory.path().join(format!("base-{affine}.tif"));
            std::fs::write(&path, &original).unwrap();
            let expected = read_geotiff(&path).unwrap();
            #[cfg(feature = "gdal")]
            let gdal_expected = crate::gdal_backend::open_raster(path.to_str().unwrap()).unwrap();
            assert_eq!(expected.raster.crs.epsg, Some(4326));
            assert_eq!(expected.gcps.len(), if affine { 0 } else { 3 });
            if affine {
                assert_eq!(expected.geo_transform(), [10.0, 2.0, 0.0, 20.0, 0.0, -2.0]);
            }
            let first = u32::from_le_bytes(original[4..8].try_into().unwrap()) as usize;
            let count = u16::from_le_bytes(original[first..first + 2].try_into().unwrap()) as usize;
            let pointer = first + 2 + count * 12;
            for missing_pointer in [false, true] {
                let mut damaged = original.clone();
                if missing_pointer {
                    damaged.truncate(pointer);
                } else {
                    damaged[pointer..pointer + 4].copy_from_slice(&(original.len() as u32 + 4096).to_le_bytes());
                }
                std::fs::write(&path, &damaged).unwrap();
                let path_str = path.to_str().unwrap();
                assert!(crate::LazyRaster::open_tiff(path_str).is_err());
                assert_eq!(crate::read_gcps(path_str).unwrap(), expected.gcps);
                let eager = read_geotiff(&path);
                let translated =
                    crate::ops::translate::translate_path(path_str, &Default::default(), crate::ops::overview::OverviewSelection::Auto);
                let recovered = if missing_pointer {
                    // Metadata inspection recovers the first image, but the pixel decoder
                    // requires its final pointer. The optional GDAL fallback can recover it.
                    assert!(eager.is_err());
                    #[cfg(not(feature = "gdal"))]
                    {
                        assert!(translated.is_err());
                        continue;
                    }
                    #[cfg(feature = "gdal")]
                    {
                        // GDAL's fallback data model is compared with the same backend's
                        // valid-file baseline, including its existing GCP limitations.
                        vec![(translated.unwrap(), &gdal_expected)]
                    }
                } else {
                    vec![(eager.unwrap(), &expected), (translated.unwrap(), &expected)]
                };
                for (read, expected) in recovered {
                    assert_eq!(read.raster.crs.epsg, expected.raster.crs.epsg);
                    assert_eq!(read.geo_transform(), expected.geo_transform());
                    assert_eq!(read.gcps, expected.gcps);
                    assert_eq!(read.raster.data.to_f64_vec(), [1.0, 2.0, 3.0, 4.0]);
                }
            }
        }
    }

    #[test]
    fn metadata_refuses_unrepresentable_tag_lengths() {
        let mut bytes = b"II\x2b\0\x08\0\0\0\x10\0\0\0\0\0\0\0".to_vec();
        bytes.extend_from_slice(&1u64.to_le_bytes());
        bytes.extend_from_slice(&MODEL_PIXEL_SCALE.to_le_bytes());
        bytes.extend_from_slice(&12u16.to_le_bytes());
        bytes.extend_from_slice(&u64::MAX.to_le_bytes());
        bytes.extend_from_slice(&52u64.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        let error = try_read_geo_tags_from(std::io::Cursor::new(bytes)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("tag length overflow"));
    }

    /// Reservations start with free capacity, stop at the cap, and release capacity on drop.
    /// A local counter keeps this deterministic even when other tests decode concurrently.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn decode_reservations_respect_the_limit_and_release_capacity() {
        use super::DecodeWorkers;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let total = AtomicUsize::new(0);
        assert!(DecodeWorkers::reserve_from(&total, 1, 4, 2).is_none());
        let first = DecodeWorkers::reserve_from(&total, 3, 4, 2).unwrap();
        assert_eq!(first.count, 3);
        assert_eq!(total.load(Ordering::Relaxed), 3);
        assert!(DecodeWorkers::reserve_from(&total, 2, 4, 2).is_none());
        assert_eq!(total.load(Ordering::Relaxed), 3);
        drop(first);
        assert_eq!(total.load(Ordering::Relaxed), 0);
        let all = DecodeWorkers::reserve_from(&total, 8, 4, 2).unwrap();
        assert_eq!(all.count, 4);
        assert!(DecodeWorkers::reserve_from(&total, 2, 4, 2).is_none());
        drop(all);
        assert_eq!(total.load(Ordering::Relaxed), 0);
        let again = DecodeWorkers::reserve_from(&total, 2, 4, 2).unwrap();
        assert_eq!(again.count, 2);
        drop(again);
        assert_eq!(total.load(Ordering::Relaxed), 0);
    }
    use super::*;

    /// A little-endian classic TIFF of one 4 x 2 Byte strip whose ImageWidth entry has type
    /// `width_type` and count `width_count`.
    fn tiff_with_width_entry(width_type: u16, width_count: u32) -> Vec<u8> {
        let tags: [(u16, u16, u32, u32); 8] = [
            (256, width_type, width_count, 4),
            (257, 3, 1, 2),
            (258, 3, 1, 8),
            (259, 3, 1, 1),
            (262, 3, 1, 1),
            (273, 4, 1, 0),
            (278, 3, 1, 2),
            (279, 4, 1, 8),
        ];
        let data_offset = 8 + 2 + tags.len() as u32 * 12 + 4;
        let mut b = b"II*\0".to_vec();
        b.extend(8u32.to_le_bytes());
        b.extend((tags.len() as u16).to_le_bytes());
        for (tag, typ, count, value) in tags {
            b.extend(tag.to_le_bytes());
            b.extend(typ.to_le_bytes());
            b.extend(count.to_le_bytes());
            b.extend((if tag == 273 { data_offset } else { value }).to_le_bytes());
        }
        b.extend(0u32.to_le_bytes());
        b.extend([1u8, 2, 3, 4, 5, 6, 7, 8]);
        b
    }

    /// The colour interpretations GDAL gives an RGBA GeoTIFF's bands are kept by the whole-file
    /// reader, and a GeoTIFF or COG written from it is RGB with an alpha band, as GDAL's
    /// `CreateCopy` writes it (`terrio.convert`); a gray file gets none.
    #[test]
    fn rgba_colour_interpretations_go_from_the_reader_to_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("rgba.tif").to_str().unwrap().to_string();
        let cfg =
            crate::raster::RasterConfig { cols: 40, rows: 30, bands: 4, data_type: crate::raster::DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8((0..4800).map(|i| (i % 251) as u8).collect()))
            .unwrap();
        let rgba = |o: &[(&str, &str)]| crate::RasterWriteOptions {
            driver: Some(crate::formats::RasterDriver::GTiff),
            creation_options: o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            ..Default::default()
        };
        let ds = crate::RasterDataset::with_driver(r, crate::formats::RasterDriver::GTiff, false);
        crate::write_raster_dataset(&ds, &src, &rgba(&[("PHOTOMETRIC", "RGB"), ("ALPHA", "YES")])).unwrap();
        let read = read_geotiff(std::path::Path::new(&src)).unwrap();
        let names: Vec<Option<&str>> = read.band_metadata.iter().map(|b| b.color_interp.as_deref()).collect();
        assert_eq!(names, [Some("Red"), Some("Green"), Some("Blue"), Some("Alpha")]);
        let photometric_and_extra = |path: &str| {
            let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(path).unwrap()).unwrap();
            let p = dec.find_tag_unsigned::<u16>(tiff::tags::Tag::PhotometricInterpretation).unwrap();
            (p, dec.find_tag_unsigned_vec::<u16>(tiff::tags::Tag::ExtraSamples).unwrap())
        };
        for driver in [crate::formats::RasterDriver::GTiff, crate::formats::RasterDriver::Cog] {
            let out = dir.path().join(format!("{driver:?}.tif")).to_str().unwrap().to_string();
            crate::write_raster_dataset(&read, &out, &crate::RasterWriteOptions { driver: Some(driver), ..Default::default() }).unwrap();
            assert_eq!(photometric_and_extra(&out), (Some(2), Some(vec![2])), "{driver:?}");
        }
        // Each option is derived unless given, as GDAL does: the alpha with the photometric given.
        for (photometric, expected) in [("RGB", (Some(2), Some(vec![2]))), ("MINISBLACK", (Some(1), Some(vec![0, 0, 2])))] {
            let out = dir.path().join(format!("{photometric}.tif")).to_str().unwrap().to_string();
            crate::write_raster_dataset(&read, &out, &rgba(&[("PHOTOMETRIC", photometric)])).unwrap();
            assert_eq!(photometric_and_extra(&out), expected, "{photometric}");
        }
        // An alpha third Byte band: three Byte bands are RGB, so GDAL writes no alpha; nor is the
        // file refused for want of an extra sample.
        let gga = dir.path().join("gga.tif").to_str().unwrap().to_string();
        let cfg = crate::raster::RasterConfig { cols: 4, rows: 3, bands: 3, data_type: crate::raster::DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(vec![1; 36])).unwrap();
        let ds = crate::RasterDataset::with_driver(r, crate::formats::RasterDriver::GTiff, false);
        crate::write_raster_dataset(&ds, &gga, &rgba(&[("PHOTOMETRIC", "MINISBLACK"), ("ALPHA", "YES")])).unwrap();
        let read = read_geotiff(std::path::Path::new(&gga)).unwrap();
        assert_eq!(read.band_metadata.last().and_then(|b| b.color_interp.as_deref()), Some("Alpha"));
        let out = dir.path().join("gga-copy.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&read, &out, &rgba(&[])).unwrap();
        assert_eq!(photometric_and_extra(&out), (Some(2), None));
        // A gray file: gray, as GDAL reads it, and written as it was: GDAL writes no colour
        // interpretation its photometric implies (GDAL 3.12.1 copies a gray file without
        // GDAL_METADATA).
        let gray = dir.path().join("gray.tif").to_str().unwrap().to_string();
        let cfg = crate::raster::RasterConfig { cols: 4, rows: 3, bands: 1, data_type: crate::raster::DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(vec![1; 12])).unwrap();
        crate::write_raster_dataset(&crate::RasterDataset::with_driver(r, crate::formats::RasterDriver::GTiff, false), &gray, &rgba(&[]))
            .unwrap();
        let read = read_geotiff(std::path::Path::new(&gray)).unwrap();
        assert_eq!(read.band_metadata.iter().map(|b| b.color_interp.as_deref()).collect::<Vec<_>>(), [Some("Gray")]);
        let gdal_metadata = |path: &str| {
            let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(path).unwrap()).unwrap();
            dec.find_tag(tiff::tags::Tag::Unknown(42112)).unwrap().is_some()
        };
        for (name, source) in [("gray-copy.tif", &read), ("rgba-copy.tif", &read_geotiff(std::path::Path::new(&src)).unwrap())] {
            let out = dir.path().join(name).to_str().unwrap().to_string();
            crate::write_raster_dataset(source, &out, &rgba(&[])).unwrap();
            assert!(!gdal_metadata(&out), "{name}");
        }
        // Three gray Byte bands are written as RGB (as GDAL writes them), so their colour
        // interpretations are kept in GDAL_METADATA, as GDAL keeps them.
        let gray3 = dir.path().join("gray3.tif").to_str().unwrap().to_string();
        let cfg = crate::raster::RasterConfig { cols: 4, rows: 3, bands: 3, data_type: crate::raster::DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(vec![1; 36])).unwrap();
        let ds = crate::RasterDataset::with_driver(r, crate::formats::RasterDriver::GTiff, false);
        crate::write_raster_dataset(&ds, &gray3, &rgba(&[("PHOTOMETRIC", "MINISBLACK")])).unwrap();
        let read = read_geotiff(std::path::Path::new(&gray3)).unwrap();
        let out = dir.path().join("gray3-copy.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&read, &out, &rgba(&[])).unwrap();
        assert_eq!(photometric_and_extra(&out), (Some(2), None));
        assert!(gdal_metadata(&out));
        let names: Vec<String> =
            (1..=3).map(|b| read_geotiff(std::path::Path::new(&out)).unwrap().band_color_interp(b).to_string()).collect();
        assert_eq!(names, ["Gray", "Undefined", "Undefined"]);
    }

    /// A COG of three JPEG Byte bands, red, green and blue, is YCbCr unless PHOTOMETRIC says
    /// otherwise, as GDAL 3.13.3's COG driver writes it: its bands read as red, green and blue,
    /// close to the source, from a smaller file than RGB's. A GeoTIFF copy stays RGB, and one JPEG
    /// band gray.
    #[test]
    fn a_cog_of_three_jpeg_bands_is_ycbcr_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let raster = |bands: usize| {
            let cfg =
                crate::raster::RasterConfig { cols: 64, rows: 64, bands, data_type: crate::raster::DataType::U8, ..Default::default() };
            let data = (0..bands * 64 * 64).map(|i| ((i % 64) * 2 + (i / 64 % 64) + i / 4096 * 40) as u8).collect();
            crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(data)).unwrap()
        };
        let write = |bands: usize, driver: crate::formats::RasterDriver, photometric: Option<&str>| {
            let r = raster(bands);
            let out = dir.path().join(format!("{bands}-{driver:?}-{}.tif", photometric.unwrap_or("default")));
            let mut creation_options = vec![("COMPRESS".to_string(), "JPEG".to_string())];
            creation_options.extend(photometric.map(|p| ("PHOTOMETRIC".to_string(), p.to_string())));
            let options = crate::RasterWriteOptions { driver: Some(driver), creation_options, ..Default::default() };
            // Three bands are red, green and blue, which a GeoTIFF copy writes PHOTOMETRIC=RGB and
            // GDAL's COG driver YCbCr.
            let mut ds = crate::RasterDataset::new(r.clone(), false);
            if bands == 3 {
                ds.band_metadata =
                    ["Red", "Green", "Blue"].map(|c| crate::BandMetadata { color_interp: Some(c.into()), ..Default::default() }).to_vec();
            }
            crate::write_raster_dataset(&ds, out.to_str().unwrap(), &options).unwrap();
            let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(&out).unwrap()).unwrap();
            let tag = dec.find_tag_unsigned::<u16>(tiff::tags::Tag::PhotometricInterpretation).unwrap();
            let read = read_geotiff(&out).unwrap();
            let error = read.raster.data.to_f64_vec().iter().zip(r.data.to_f64_vec()).map(|(a, b)| (a - b).abs()).sum::<f64>()
                / (bands * 64 * 64) as f64;
            let names: Vec<String> = (1..=bands).map(|b| read.band_color_interp(b).to_string()).collect();
            (tag, names, error, std::fs::metadata(&out).unwrap().len())
        };
        use crate::formats::RasterDriver::{Cog, GTiff};
        let (tag, names, error, ycbcr_size) = write(3, Cog, None);
        assert_eq!((tag, names), (Some(6), vec!["Red".to_string(), "Green".into(), "Blue".into()]));
        assert!(error < 4.0, "mean error {error}");
        let (tag, _, _, rgb_size) = write(3, Cog, Some("RGB"));
        assert_eq!(tag, Some(2));
        assert!(ycbcr_size < rgb_size, "YCbCr {ycbcr_size} bytes, RGB {rgb_size}");
        assert_eq!(write(3, GTiff, None).0, Some(2));
        assert_eq!(write(1, Cog, None).0, Some(1));
    }

    /// A repeated COMPRESS is read as the writer reads it, the last one winning: LZW then JPEG
    /// writes the YCbCr COG of JPEG's default.
    #[test]
    fn a_cog_takes_the_last_compress_for_its_photometric() {
        let dir = tempfile::tempdir().unwrap();
        let cfg =
            crate::raster::RasterConfig { cols: 64, rows: 64, bands: 3, data_type: crate::raster::DataType::U8, ..Default::default() };
        let data = (0..3 * 64 * 64).map(|i| (i % 251) as u8).collect();
        let mut ds =
            crate::RasterDataset::new(crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(data)).unwrap(), false);
        ds.band_metadata =
            ["Red", "Green", "Blue"].map(|c| crate::BandMetadata { color_interp: Some(c.into()), ..Default::default() }).to_vec();
        let out = dir.path().join("lzw-then-jpeg.tif");
        let creation_options = vec![("COMPRESS".to_string(), "LZW".to_string()), ("COMPRESS".to_string(), "JPEG".to_string())];
        let options = crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::Cog), creation_options, ..Default::default() };
        crate::write_raster_dataset(&ds, out.to_str().unwrap(), &options).unwrap();
        let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(&out).unwrap()).unwrap();
        assert_eq!(dec.find_tag_unsigned::<u16>(tiff::tags::Tag::Compression).unwrap(), Some(7));
        assert_eq!(dec.find_tag_unsigned::<u16>(tiff::tags::Tag::PhotometricInterpretation).unwrap(), Some(6));
    }

    /// Under PHOTOMETRIC=RGB the third band is blue whatever its source interpretation, so its
    /// overviews are averaged as a colour band, not weighted as an alpha band, with nodata in
    /// effect: a source Alpha third band gives the overviews of a source Blue one.
    #[test]
    fn rgb_photometric_overviews_average_a_source_alpha_third_band_as_blue() {
        let dir = tempfile::tempdir().unwrap();
        let overview = |third: &str| {
            let cfg = crate::raster::RasterConfig {
                cols: 64,
                rows: 64,
                bands: 3,
                data_type: crate::raster::DataType::U8,
                nodata: 255.0,
                ..Default::default()
            };
            // Zeros in the third band, which an alpha weighting drops, and some nodata.
            let data = (0..3 * 64 * 64)
                .map(|i| {
                    if i % 7 == 0 {
                        0
                    } else if i % 97 == 0 {
                        255
                    } else {
                        (i % 200) as u8
                    }
                })
                .collect();
            let mut ds =
                crate::RasterDataset::new(crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(data)).unwrap(), true);
            ds.band_metadata =
                ["Red", "Green", third].map(|c| crate::BandMetadata { color_interp: Some(c.into()), ..Default::default() }).to_vec();
            let out = dir.path().join(format!("{third}.tif"));
            let creation_options = [("COMPRESS", "DEFLATE"), ("PHOTOMETRIC", "RGB"), ("BLOCKSIZE", "16")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .to_vec();
            let options =
                crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::Cog), creation_options, ..Default::default() };
            crate::write_raster_dataset(&ds, out.to_str().unwrap(), &options).unwrap();
            let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(&out).unwrap()).unwrap();
            dec.next_image().unwrap();
            match dec.read_image().unwrap() {
                tiff::decoder::DecodingResult::U8(v) => v,
                _ => unreachable!("Byte overview"),
            }
        };
        assert_eq!(overview("Alpha"), overview("Blue"));
    }

    /// Three Byte bands of Undefined colour interpretation written with PHOTOMETRIC=RGB or YCBCR
    /// read as red, green and blue, as GDAL 3.13.3 writes them: the photometric given overrides the
    /// source's colour interpretations, which are left out of GDAL_METADATA.
    #[test]
    fn rgb_and_ycbcr_photometrics_override_undefined_colour_interpretations() {
        let dir = tempfile::tempdir().unwrap();
        let cfg =
            crate::raster::RasterConfig { cols: 40, rows: 30, bands: 3, data_type: crate::raster::DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8((0..3600).map(|i| (i % 251) as u8).collect()))
            .unwrap();
        let mut ds = crate::RasterDataset::with_driver(r, crate::formats::RasterDriver::GTiff, false);
        ds.band_metadata = vec![crate::BandMetadata { color_interp: Some("Undefined".into()), ..Default::default() }; 3];
        for driver in [crate::formats::RasterDriver::GTiff, crate::formats::RasterDriver::Cog] {
            for (compress, photometric) in [("JPEG", "RGB"), ("JPEG", "YCBCR"), ("DEFLATE", "RGB")] {
                let out = dir.path().join(format!("{driver:?}-{compress}-{photometric}.tif")).to_str().unwrap().to_string();
                let options = crate::RasterWriteOptions {
                    driver: Some(driver),
                    creation_options: vec![("COMPRESS".into(), compress.into()), ("PHOTOMETRIC".into(), photometric.into())],
                    ..Default::default()
                };
                crate::write_raster_dataset(&ds, &out, &options).unwrap();
                let read = read_geotiff(std::path::Path::new(&out)).unwrap();
                let names: Vec<&str> = (1..=3).map(|b| read.band_color_interp(b)).collect();
                assert_eq!(names, ["Red", "Green", "Blue"], "{driver:?} {compress} {photometric}");
            }
        }
    }

    /// In YCbCr, given or a COG's JPEG default, the first three bands' colour interpretations
    /// other than Undefined are kept, as GDAL 3.13.3 copies them; PHOTOMETRIC=RGB given overrides
    /// them all.
    #[test]
    fn ycbcr_keeps_colour_interpretations_other_than_undefined() {
        let dir = tempfile::tempdir().unwrap();
        let cfg =
            crate::raster::RasterConfig { cols: 40, rows: 30, bands: 3, data_type: crate::raster::DataType::U8, ..Default::default() };
        let r = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8((0..3600).map(|i| (i % 251) as u8).collect()))
            .unwrap();
        use crate::formats::RasterDriver::{Cog, GTiff};
        for (case, (source, driver, photometric, expected)) in [
            (["Gray", "Undefined", "Undefined"], GTiff, Some("YCBCR"), ["Gray", "Green", "Blue"]),
            (["Gray", "Undefined", "Undefined"], Cog, None, ["Gray", "Green", "Blue"]),
            (["Blue", "Green", "Red"], GTiff, Some("YCBCR"), ["Blue", "Green", "Red"]),
            (["Blue", "Green", "Red"], Cog, None, ["Blue", "Green", "Red"]),
            (["Gray", "Undefined", "Undefined"], GTiff, Some("RGB"), ["Red", "Green", "Blue"]),
        ]
        .into_iter()
        .enumerate()
        {
            let mut ds = crate::RasterDataset::with_driver(r.clone(), GTiff, false);
            ds.band_metadata = source.map(|c| crate::BandMetadata { color_interp: Some(c.into()), ..Default::default() }).to_vec();
            // A plain name: Windows refuses the quotes of a debug-formatted one.
            let out = dir.path().join(format!("{case}.tif")).to_str().unwrap().to_string();
            let mut creation_options = vec![("COMPRESS".to_string(), "JPEG".to_string())];
            creation_options.extend(photometric.map(|p| ("PHOTOMETRIC".to_string(), p.to_string())));
            let options = crate::RasterWriteOptions { driver: Some(driver), creation_options, ..Default::default() };
            crate::write_raster_dataset(&ds, &out, &options).unwrap();
            let read = read_geotiff(std::path::Path::new(&out)).unwrap();
            let names: Vec<&str> = (1..=3).map(|b| read.band_color_interp(b)).collect();
            assert_eq!(names, expected, "{source:?} {driver:?} {photometric:?}");
        }
    }

    /// A structural tag libtiff cannot read (in a fuzzed file, ImageWidth retyped
    /// UNDEFINED) makes GDAL refuse the file at open: terrio refuses it there too, rather than
    /// spending minutes decoding what the crate made of it. Integer types are read.
    #[test]
    fn a_directory_libtiff_cannot_read_is_refused_at_open() {
        for (typ, count, refused) in
            [(3u16, 1u32, false), (4, 1, false), (1, 1, false), (7, 1, true), (2, 1, true), (11, 1, true), (3, 2, true)]
        {
            let bytes = tiff_with_width_entry(typ, count);
            let tags = read_geo_tags_from(std::io::Cursor::new(&bytes)).unwrap();
            assert_eq!(tags.check_structure().is_err(), refused, "ImageWidth of type {typ}, count {count}");
            let opened = crate::cog::LazyRaster::from_tiff_bytes(bytes);
            assert_eq!(opened.is_err(), refused, "ImageWidth of type {typ}, count {count}");
        }
        // Not structural: a tag of any type is left to the reader.
        assert_eq!(structural_tag_problem(305, 7, 3), None);
        // ExtraSamples is an array.
        assert_eq!(structural_tag_problem(338, 3, 2), None);
        assert!(structural_tag_problem(338, 7, 2).is_some());
    }

    /// Found by the `tiff` fuzz target: a citation GeoKey whose offset falls inside a multi-byte
    /// character of the ASCII parameters panicked (`PanicException` in Python).
    #[test]
    fn a_citation_inside_a_multibyte_character_is_read() {
        let mut out = GeoTags::default();
        let keys = [1, 1, 0, 2, 1024, 0, 1, 1, 1026, GEO_ASCII_PARAMS, 3, 1];
        apply_geokeys::<true>(&mut out, &keys, None, Some("\u{fffd}abc|".as_bytes()));
    }

    #[test]
    fn metadata_xml_handles_quotes_entities_and_validated_color_roles() {
        use crate::drivers::gtiff_write::{gdal_metadata_items, parse_gdal_band_metadata, parse_gdal_metadata};
        let xml = "<GDALMetadata><Item name='COLORINTERP' sample='0' role='colorinterp'>Gr&#97;y</Item><Item name='title'>a&amp;lt;b &amp;amp;lt;literal</Item><Item name='note' sample='1'>c&amp;amp;d &amp;amp;amp;literal</Item></GDALMetadata>";
        let items = gdal_metadata_items(xml);
        assert_eq!(items[0].attr("role"), Some("colorinterp"));
        assert_eq!(color_interpretation(&items[0].text), "Gray");
        assert_eq!(color_interpretation("not a color &amp; role"), "Undefined");
        assert_eq!(parse_gdal_metadata(xml), [("title".into(), "a<b &lt;literal".into())]);
        assert_eq!(parse_gdal_band_metadata(xml), [(1, "note".into(), "c&d &amp;literal".into())]);
    }

    #[test]
    fn vertical_geokeys_make_a_compound_crs() {
        // The GeoKeys GDAL 3.13 writes for EPSG:4326+5773: geographic, PixelIsArea, 4326, 5773.
        let keys = [1, 1, 0, 4, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326, 4096, 0, 1, 5773];
        let crs = crate::crs::SpatialRef::from_raster_crs(&crs_from_geokeys(&keys, None, None));
        assert!(crs.to_wkt().unwrap().starts_with("COMPD_CS[\"WGS 84 + EGM96 height\","), "{crs:?}");
        // The registry's compound CRS of the two codes, as GDAL finds it (its WKT declares
        // EPSG:9707), not its horizontal CRS, which would drop the vertical CRS again.
        assert_eq!(crs.epsg, Some(9707));
        assert!(crs.to_wkt().unwrap().ends_with(",AUTHORITY[\"EPSG\",\"9707\"]]"));
        assert_eq!(crs.compound_parts(), Some((4326, 5773)));
        assert!(crs.same_as(&crate::crs::SpatialRef::parse("EPSG:4326+5773").unwrap()));
        // Heights are EGM96 heights: WGS 84 ellipsoidal heights differ by the geoid undulation.
        let t = crate::crs::Transformer::new(&crs, &crate::crs::SpatialRef::from_epsg(4979).unwrap()).unwrap();
        let direct = crate::crs::Transformer::new(
            &crate::crs::SpatialRef::parse("EPSG:4326+5773").unwrap(),
            &crate::crs::SpatialRef::from_epsg(4979).unwrap(),
        )
        .unwrap();
        assert_eq!(t.transform_3d(153.0, -27.0, 0.0).ok(), direct.transform_3d(153.0, -27.0, 0.0).ok());
        // Without the vertical key, or with an unknown or user-defined one: the horizontal CRS.
        for v in [None, Some(32767), Some(1)] {
            let mut keys = keys[..16].to_vec();
            keys[3] = 3;
            if let Some(v) = v {
                keys.extend([4096, 0, 1, v]);
                keys[3] = 4;
            }
            assert_eq!(crs_from_geokeys(&keys, None, None).epsg, Some(4326), "{v:?}");
        }
    }

    #[test]
    fn reads_integers_as_c_strtoll_and_strtoull_do() {
        // GDAL's text for 2^63 given as a double, and its negation: their leading integers.
        assert_eq!((c_strtoull("9.2233720368547758e+18"), c_strtoll("-9.2233720368547758e+18")), (9, -9));
        assert_eq!((c_strtoull("9223372036854775808"), c_strtoll("-9223372036854775808")), (1 << 63, i64::MIN));
        // Overflows give the bounds; a negative unsigned value wraps.
        assert_eq!((c_strtoull("18446744073709551616"), c_strtoull("-1")), (u64::MAX, u64::MAX));
        assert_eq!((c_strtoll("9223372036854775808"), c_strtoll("-9223372036854775809")), (i64::MAX, i64::MIN));
        // White space and a sign before the digits; no digits read as 0.
        assert_eq!((c_strtoll(" \t+12abc"), c_strtoll("nan"), c_strtoull("-")), (12, 0, 0));
    }

    /// The GeoKeys GDAL 3.12 writes for a WGS 84 CRS with no EPSG code and the projection method
    /// `method`, with `params` (key, value) as GeoDoubleParams.
    fn gdal_keys(method: u16, params: &[(u16, f64)]) -> (Vec<u16>, Vec<f64>) {
        let mut keys = vec![1, 1, 0, 0, 1024, 0, 1, 1, 1025, 0, 1, 1, 2048, 0, 1, 32767, 2050, 0, 1, 6326, 2054, 0, 1, 9102];
        keys.extend([2057, GEO_DOUBLE_PARAMS, 1, 0, 2059, GEO_DOUBLE_PARAMS, 1, 1]);
        keys.extend([3072, 0, 1, 32767, 3074, 0, 1, 32767, 3075, 0, 1, method, 3076, 0, 1, 9001]);
        let mut doubles = vec![6378137.0, 298.257223563];
        for (id, v) in params {
            keys.extend([*id, GEO_DOUBLE_PARAMS, 1, doubles.len() as u16]);
            doubles.push(*v);
        }
        keys[3] = (keys.len() / 4 - 1) as u16;
        (keys, doubles)
    }

    #[test]
    fn reads_standard_parallels_of_mercator_and_polar_stereographic() {
        // (method, parameters as GDAL writes them, point, PROJ's coordinates for it)
        type Case = (u16, &'static [(u16, f64)], (f64, f64), (f64, f64));
        let cases: [Case; 5] = [
            // +proj=merc +lat_ts=30
            (7, &[(3078, 30.0), (3080, 0.0), (3081, 0.0), (3082, 0.0), (3083, 0.0)], (5.0, 60.0), (482431.4012544825, 7248377.351122094)),
            // +proj=merc +k=0.997 +lon_0=10
            (
                7,
                &[(3080, 10.0), (3081, 0.0), (3082, 0.0), (3083, 0.0), (3092, 0.997)],
                (5.0, 60.0),
                (-554927.6616044687, 8337610.452855245),
            ),
            // +proj=stere +lat_0=90 +lat_ts=70 +lon_0=-45 (variant B)
            (
                15,
                &[(3081, 70.0), (3082, 0.0), (3083, 0.0), (3092, 1.0), (3095, -45.0)],
                (5.0, 75.0),
                (1251624.3097635235, -1050237.4966950903),
            ),
            // +proj=stere +lat_0=-90 +lat_ts=-71 +lon_0=0 (variant B, south)
            (
                15,
                &[(3081, -71.0), (3082, 0.0), (3083, 0.0), (3092, 1.0), (3095, 0.0)],
                (5.0, -75.0),
                (142829.37034579527, 1632547.17342291),
            ),
            // +proj=stere +lat_0=90 +k=0.994 +lon_0=0 (variant A)
            (
                15,
                &[(3081, 90.0), (3082, 0.0), (3083, 0.0), (3092, 0.994), (3095, 0.0)],
                (5.0, 75.0),
                (145946.66590136578, -1668178.0246662465),
            ),
        ];
        let wgs84 = crate::crs::SpatialRef::parse("EPSG:4326").unwrap();
        for (method, params, (lon, lat), (x, y)) in cases {
            let (keys, doubles) = gdal_keys(method, params);
            let info = crs_from_geokeys(&keys, Some(&doubles), None);
            assert_eq!(info.epsg, None, "{info:?}");
            let crs = crate::crs::SpatialRef::from_raster_crs(&info);
            // The CRS, and its WKT (as terrio reports it) read back.
            let wkt = crate::crs::SpatialRef::parse(&crs.to_wkt().unwrap()).unwrap();
            for c in [&crs, &wkt] {
                let (tx, ty) = crate::crs::Transformer::new(&wgs84, c).unwrap().transform(lon, lat).unwrap();
                assert!((tx - x).abs() < 1e-3 && (ty - y).abs() < 1e-3, "{c:?}: ({tx}, {ty}) vs ({x}, {y})");
            }
        }
    }

    /// The GeoKeys of PDAL's `autzen_trim.las`: a user-defined geographic CRS on NAD83(HARN)
    /// (GeogGeodeticDatumGeoKey 6152) under a user-defined Lambert conformal conic in feet.
    fn autzen_keys() -> (Vec<u16>, Vec<f64>, &'static str) {
        let keys = vec![
            1, 1, 0, 21, 1024, 0, 1, 1, 1025, 0, 1, 1, 1026, 34737, 38, 0, 2048, 0, 1, 32767, 2049, 34737, 60, 38, 2050, 0, 1, 6152, 2054,
            0, 1, 9102, 2057, 34736, 1, 7, 2059, 34736, 1, 6, 2061, 34736, 1, 8, 3059, 0, 1, 1, 3072, 0, 1, 32767, 3074, 0, 1, 32767, 3075,
            0, 1, 8, 3076, 0, 1, 9002, 3078, 34736, 1, 2, 3079, 34736, 1, 3, 3084, 34736, 1, 1, 3085, 34736, 1, 0, 3086, 34736, 1, 4, 3087,
            34736, 1, 5,
        ];
        let doubles = vec![41.75, -120.5, 43.0, 45.5, 1312335.958005249, 0.0, 298.257222101, 6378137.0, 0.0];
        (keys, doubles, "NAD_1983_HARN_Lambert_Conformal_Conic|GCS Name = GCS_North_American_1983_HARN|Primem = Greenwich||")
    }

    #[test]
    fn keeps_the_datum_of_a_user_defined_geographic_crs() {
        // autzen_trim.las: NAD83(HARN) / Oregon GIC Lambert (ft), as GDAL and PDAL read it, not
        // the same projection on plain NAD83 (#209).
        let (keys, doubles, ascii) = autzen_keys();
        let crs = crate::crs::SpatialRef::from_raster_crs(&crs_from_geokeys(&keys, Some(&doubles), Some(ascii.as_bytes())));
        assert_eq!(crs.epsg, Some(2994), "{crs:?}");
        let harn = crate::crs::SpatialRef::parse("EPSG:2994").unwrap();
        let (x, y) = crate::crs::Transformer::new(&crs, &harn).unwrap().transform(636001.76, 848935.2).unwrap();
        assert!((x - 636001.76).abs() < 1e-6 && (y - 848935.2).abs() < 1e-6, "({x}, {y})");

        // The same datum under a geographic CRS: NAD83(HARN), EPSG:4152.
        let geographic = [1, 1, 0, 5, 1024, 0, 1, 2, 2048, 0, 1, 32767, 2050, 0, 1, 6152, 2057, 34736, 1, 0, 2059, 34736, 1, 1];
        let info = crs_from_geokeys(&geographic, Some(&[6378137.0, 298.257222101]), None);
        assert_eq!(crate::crs::SpatialRef::from_raster_crs(&info).epsg, Some(4152), "{info:?}");
        // Not with another ellipsoid than the datum's.
        assert_eq!(terrio_crs::geographic_on_datum(6152, "+ellps=clrk66"), None);

        // A UTM zone on it, by its ProjectionGeoKey alone as GDAL writes it: NAD83(HARN) / UTM
        // zone 10N (EPSG:3740), not WGS 84 / UTM zone 10N.
        let utm = [
            1, 1, 0, 8, 1024, 0, 1, 1, 2048, 0, 1, 32767, 2050, 0, 1, 6152, 2057, 34736, 1, 0, 2059, 34736, 1, 1, 3072, 0, 1, 32767, 3074,
            0, 1, 16010, 3076, 0, 1, 9001,
        ];
        let info = crs_from_geokeys(&utm, Some(&[6378137.0, 298.257222101]), None);
        assert_eq!(crate::crs::SpatialRef::from_raster_crs(&info).epsg, Some(3740), "{info:?}");
        // And by the geographic CRS's code, whatever the citation says.
        let mut on_4152 = utm;
        on_4152[8..16].copy_from_slice(&[2048, 0, 1, 4152, 3073, 34737, 21, 0]);
        let info = crs_from_geokeys(&on_4152, Some(&[6378137.0, 298.257222101]), Some(b"NAD83 / UTM zone 10N|"));
        assert_eq!(crate::crs::SpatialRef::from_raster_crs(&info).epsg, Some(3740), "{info:?}");
    }

    /// GeoAsciiParamsTag's offsets count bytes, also after bytes that aren't UTF-8: a citation at
    /// byte 2 after `0xFF |` is `NAD27 / UTM zone 13N`, as GDAL 3.12.1 names the CRS of these keys.
    #[test]
    fn citations_after_bytes_that_are_not_utf8_are_read_at_their_offsets() {
        let keys = [1, 1, 0, 4, 1024, 0, 1, 1, 3072, 0, 1, 32767, 3073, GEO_ASCII_PARAMS, 21, 2, 3074, 0, 1, 16013];
        let info = crs_from_geokeys(&keys, None, Some(b"\xff|NAD27 / UTM zone 13N|"));
        assert_eq!(crate::crs::SpatialRef::from_raster_crs(&info).name().as_deref(), Some("NAD27 / UTM zone 13N"), "{info:?}");
    }

    /// A UTM zone as GDAL 3.12.1 writes it for a CRS without EPSG code (ProjectionGeoKey 16033
    /// and ProjLinearUnitsGeoKey `unit`), on a user-defined geographic CRS: on the WGS 84 datum
    /// (GeogGeodeticDatumGeoKey 6326), else on a datum of its own based on GRS 1980.
    fn utm_keys(unit: u16, wgs84: bool) -> (Vec<u16>, Vec<f64>) {
        let mut keys = vec![1, 1, 0, 0, 1024, 0, 1, 1, 1025, 0, 1, 1, 2048, 0, 1, 32767, 2054, 0, 1, 9102];
        let rf = match wgs84 {
            true => {
                keys.extend([2050, 0, 1, 6326]);
                298.257223563
            }
            false => {
                keys.extend([2050, 0, 1, 32767, 2056, 0, 1, 7019]);
                298.257222101
            }
        };
        keys.extend([2057, GEO_DOUBLE_PARAMS, 1, 0, 2059, GEO_DOUBLE_PARAMS, 1, 1, 3072, 0, 1, 32767, 3074, 0, 1, 16033, 3076, 0, 1, unit]);
        keys[3] = (keys.len() / 4 - 1) as u16;
        (keys, vec![6378137.0, rf])
    }

    /// The coordinates of (16°E, 48°N) in the CRS read from GeoKeys.
    fn utm_point(keys: &[u16], doubles: &[f64], ascii: Option<&str>) -> (crate::crs::SpatialRef, (f64, f64)) {
        let crs = crate::crs::SpatialRef::from_raster_crs(&crs_from_geokeys(keys, Some(doubles), ascii.map(str::as_bytes)));
        let wgs84 = crate::crs::SpatialRef::from_epsg(4326).unwrap();
        let xy = crate::crs::Transformer::new(&wgs84, &crs).unwrap().transform(16.0, 48.0).unwrap();
        (crs, xy)
    }

    #[test]
    fn a_utm_zone_in_feet_is_in_feet() {
        // GDAL reads a transverse Mercator in US survey feet without EPSG code, the zone's false
        // easting (500000 m) in feet: not EPSG:32633 in metres. Coordinates are PROJ's for the
        // CRS GDAL reads (rasterio 1.5.0).
        let (mut keys, doubles) = utm_keys(9003, true);
        let (crs, (x, y)) = utm_point(&keys, &doubles, None);
        let wkt = crs.to_wkt().unwrap();
        assert_eq!(crs.epsg, None, "{wkt}");
        assert!(wkt.contains("PARAMETER[\"false_easting\",1640416.66666667]") && wkt.contains("UNIT[\"US survey foot\""), "{wkt}");
        assert!((x - 1885150.7982145923).abs() < 1e-6 && (y - 17443482.20363316).abs() < 1e-6, "({x}, {y})");
        // Nor by a citation naming the zone in metres.
        keys.extend([1026, GEO_ASCII_PARAMS, 22, 0]);
        keys[3] += 1;
        let (crs, (x2, _)) = utm_point(&keys, &doubles, Some("WGS 84 / UTM zone 33N|"));
        assert_eq!((crs.epsg, x2), (None, x));
        // In metres it is the zone.
        let (keys, doubles) = utm_keys(9001, true);
        assert_eq!(utm_point(&keys, &doubles, None).0.epsg, Some(32633));
    }

    #[test]
    fn a_utm_zone_on_a_datum_of_its_own_is_not_wgs_84s() {
        // GRS 1980 under a user-defined datum, in international feet, then in Clarke's feet (an
        // EPSG unit PROJ strings have no name for, which GDAL names from the registry).
        let (keys, doubles) = utm_keys(9001, false);
        assert_eq!(utm_point(&keys, &doubles, None).0.epsg, None);
        let (keys, doubles) = utm_keys(9002, false);
        let (crs, (x, y)) = utm_point(&keys, &doubles, None);
        assert_eq!(crs.epsg, None);
        assert!((x - 1885154.5685259511).abs() < 1e-6 && (y - 17443517.090266943).abs() < 1e-6, "({x}, {y})");
        let (keys, doubles) = utm_keys(9005, false);
        let (crs, (x, y)) = utm_point(&keys, &doubles, None);
        let wkt = crs.to_wkt().unwrap();
        assert!(wkt.contains("UNIT[\"Clarke's foot\",0.3047972654,AUTHORITY[\"EPSG\",\"9005\"]]"), "{wkt}");
        assert!((x - 1885171.4818787542).abs() < 1e-6 && (y - 17443673.59115212).abs() < 1e-6, "({x}, {y})");
        // A user-defined unit, named by the citation GDAL writes for it.
        let (mut keys, mut doubles) = utm_keys(32767, false);
        keys.extend([3073, GEO_ASCII_PARAMS, 20, 0, 3077, GEO_DOUBLE_PARAMS, 1, 2]);
        keys[3] += 2;
        doubles.push(0.5);
        let (crs, (x, _)) = utm_point(&keys, &doubles, Some("LUnits = half metre|"));
        assert!(crs.to_wkt().unwrap().contains("UNIT[\"half metre\",0.5]"), "{:?}", crs.to_wkt());
        assert!((x - 1885154.5685259511 * 0.3048 / 0.5).abs() < 1e-3, "{x}");
    }

    #[test]
    fn a_geographic_crs_in_grads_is_in_grads() {
        // As GDAL writes WGS 84 in grads (GeogAngularUnitsGeoKey 9105): coordinates in grads, no
        // EPSG code.
        let keys = [
            1, 1, 0, 7, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 32767, 2049, 34737, 72, 0, 2050, 0, 1, 6326, 2054, 0, 1, 9105, 2057,
            34736, 1, 0, 2059, 34736, 1, 1,
        ];
        let ascii = "GCS Name = unknown|Ellipsoid = WGS 84|Primem = Greenwich|AUnits = grad||";
        let info = crs_from_geokeys(&keys, Some(&[6378137.0, 298.257223563]), Some(ascii.as_bytes()));
        let crs = crate::crs::SpatialRef::from_raster_crs(&info);
        assert_eq!(crs.epsg, None, "{info:?}");
        assert!(info.wkt.as_deref().unwrap().contains("UNIT[\"grad\",0.015707963267949"), "{info:?}");
        let wgs84 = crate::crs::SpatialRef::from_epsg(4326).unwrap();
        let (x, y) = crate::crs::Transformer::new(&wgs84, &crs).unwrap().transform(2.0, 46.0).unwrap();
        assert!((x - 2.2222222222222223).abs() < 1e-9 && (y - 51.11111111111111).abs() < 1e-9, "({x}, {y})");

        // A Lambert conic on it, its angles in grads, as GDAL (3.9.1 and later) writes them.
        let keys = [
            1, 1, 0, 14, 1024, 0, 1, 1, 1025, 0, 1, 1, 2048, 0, 1, 32767, 2050, 0, 1, 32767, 2054, 0, 1, 9105, 2056, 0, 1, 32767, 2057,
            34736, 1, 0, 2059, 34736, 1, 1, 3072, 0, 1, 32767, 3074, 0, 1, 32767, 3075, 0, 1, 9, 3076, 0, 1, 9001, 3080, 34736, 1, 2, 3081,
            34736, 1, 3, 3082, 34736, 1, 4, 3083, 34736, 1, 5, 3092, 34736, 1, 6,
        ];
        let doubles = [6378249.2, 293.466021293627, 2.5969212999999995, 51.99999999999999, 600000.0, 2200000.0, 0.99987742];
        let crs = crate::crs::SpatialRef::from_raster_crs(&crs_from_geokeys(&keys, Some(&doubles), None));
        let (x, y) = crate::crs::Transformer::new(&wgs84, &crs).unwrap().transform(2.5, 46.5).unwrap();
        assert!((x - 612493.9205394582).abs() < 1e-6 && (y - 2166667.8499515457).abs() < 1e-6, "({x}, {y})");
    }

    #[test]
    fn reads_the_inverse_flattening_and_esri_crs_as_gdal() {
        // A custom LAEA on GRS 1980 as GDAL writes it: GDAL names the ellipsoid by its code and
        // computes the inverse flattening from the axes (298.257222101004).
        let keys = [
            1, 1, 0, 15, 1024, 0, 1, 1, 1025, 0, 1, 1, 1026, 34737, 8, 0, 2048, 0, 1, 32767, 2049, 34737, 83, 8, 2050, 0, 1, 32767, 2054,
            0, 1, 9102, 2056, 0, 1, 7019, 2057, 34736, 1, 0, 2059, 34736, 1, 1, 3072, 0, 1, 32767, 3075, 0, 1, 10, 3082, 34736, 1, 2, 3083,
            34736, 1, 3, 3088, 34736, 1, 4, 3089, 34736, 1, 5,
        ];
        let ascii = "unknown|GCS Name = unknown|Datum = Unknown based on GRS 1980 ellipsoid|Primem = Greenwich||";
        let doubles = [6378137.0, 298.257222101, 4321000.0, 3210000.0, 10.0, 50.0];
        let wkt = crs_from_geokeys(&keys, Some(&doubles), Some(ascii.as_bytes())).wkt.unwrap();
        assert!(wkt.contains("SPHEROID[\"GRS 1980\",6378137,298.257222101004,"), "{wkt}");
        // The citation names an ESRI CRS the keys define: GDAL takes ESRI:102003.
        let keys = [
            1, 1, 0, 13, 1024, 0, 1, 1, 1025, 0, 1, 1, 1026, 34737, 39, 0, 2048, 0, 1, 4269, 2054, 0, 1, 9102, 3072, 0, 1, 32767, 3074, 0,
            1, 32767, 3075, 0, 1, 11, 3076, 0, 1, 9001, 3078, 34736, 1, 0, 3079, 34736, 1, 1, 3080, 34736, 1, 2, 3081, 34736, 1, 3, 3082,
            34736, 1, 4, 3083, 34736, 1, 5,
        ];
        let doubles = [29.5, 45.5, -96.0, 37.5, 0.0, 0.0];
        let info = crs_from_geokeys(&keys, Some(&doubles), Some(b"USA_Contiguous_Albers_Equal_Area_Conic|"));
        let crs = crate::crs::SpatialRef::from_raster_crs(&info);
        assert_eq!((crs.esri, crs.name().as_deref()), (Some(102003), Some("USA_Contiguous_Albers_Equal_Area_Conic")), "{info:?}");
    }

    #[test]
    fn warns_of_a_projection_method_it_cannot_read() {
        // A WGS 84 CRS projected with method 5 (oblique Mercator, Rosenmund), which terrio does
        // not map (nor GDAL).
        let keys = [1, 1, 0, 4, 1024, 0, 1, 1, 2048, 0, 1, 4326, 3072, 0, 1, 32767, 3075, 0, 1, 5];
        let _ = crate::warnings::take();
        assert!(crs_from_geokeys(&keys, None, None).wkt.is_none());
        let w = crate::warnings::take();
        assert!(w.len() == 1 && w[0].contains("projection method 5"), "{w:?}");
    }

    /// A chunk's buffer is allocated fallibly: a size no allocator gives, past what a `Vec` holds
    /// or past the address space, is an error for that file, where `vec![0; n]` would panic
    /// ("capacity overflow") or end the process ("memory allocation of ... failed"). The limits
    /// (`TiffReadLimits`) refuse such chunks first, unless a caller lifts them.
    #[test]
    fn a_chunk_buffer_no_allocator_gives_is_an_error() {
        use tiff::decoder::DecodingSampleType as S;
        for (t, bytes) in [(S::U16, usize::MAX), (S::F64, usize::MAX - 7), (S::U8, 1 << 50), (S::F32, 1 << 52)] {
            let e = chunk_buffer(Some(t), bytes).map(|_| ()).unwrap_err().to_string();
            assert!(e.contains("cannot allocate") && e.contains("for a TIFF chunk"), "{t:?} {bytes}: {e}");
        }
        assert!(matches!(chunk_buffer(Some(S::U16), 64).unwrap(), tiff::decoder::DecodingResult::U16(v) if v.len() == 32));
    }

    /// No stand-in closed.
    const NONE: [u32; 0] = [];

    /// Keeps a stand-in for a decoder, the number `tag`, and returns the tags of those not kept.
    fn keep_tagged(spares: &SpareDecoders, pool: u64, ifd: usize, cost: u64, tag: u32) -> Vec<u32> {
        let closed = spares.keep(pool, ifd, cost, 4, Box::new(tag));
        closed.into_iter().map(|d| *d.downcast::<u32>().unwrap()).collect()
    }

    /// The tag and the image of the stand-in that `take` returns.
    fn take_tagged(spares: &SpareDecoders, pool: u64, ifd: usize) -> Option<(u32, usize)> {
        spares.take(pool, ifd).map(|(at, d)| (*d.downcast::<u32>().unwrap(), at))
    }

    /// The pools keep their spare decoders within one budget of bytes: a decoder kept past it
    /// closes the least recently used ones of the other pools, and a pool that is closed gives up
    /// its share.
    #[test]
    fn spare_decoders_of_all_pools_share_one_budget() {
        let spares = SpareDecoders::new(100);
        assert_eq!(keep_tagged(&spares, 1, 0, 30, 10), NONE);
        assert_eq!(keep_tagged(&spares, 2, 0, 30, 20), NONE);
        assert_eq!(keep_tagged(&spares, 1, 0, 40, 11), NONE);
        assert_eq!(spares.bytes(), 100);
        // Past the budget: the least recently used decoder goes, as many as it takes.
        assert_eq!(keep_tagged(&spares, 3, 0, 30, 30), [10]);
        assert_eq!(spares.bytes(), 100);
        assert_eq!(keep_tagged(&spares, 3, 0, 60, 31), [20, 11]);
        assert_eq!(spares.bytes(), 90);
        // A decoder that is used again is the most recently used: pool 3's are now older than it.
        assert_eq!(keep_tagged(&spares, 1, 0, 10, 12), NONE);
        assert_eq!(take_tagged(&spares, 3, 0), Some((31, 0)));
        assert_eq!(take_tagged(&spares, 3, 0), Some((30, 0)));
        assert_eq!(keep_tagged(&spares, 3, 0, 30, 30), NONE);
        assert_eq!(keep_tagged(&spares, 3, 0, 60, 31), NONE);
        assert_eq!(keep_tagged(&spares, 2, 0, 30, 21), [12, 30]);
        assert_eq!(spares.bytes(), 90);
        // A pool that is closed takes its decoders out of the count and out of the order of use.
        assert_eq!(spares.remove_pool(3).len(), 1);
        assert_eq!(spares.bytes(), 30);
        assert_eq!(spares.remove_pool(3).len(), 0);
        assert_eq!(keep_tagged(&spares, 4, 0, 80, 40), [21]);
        assert_eq!(spares.remove_pool(4).len(), 1);
        assert_eq!(spares.bytes(), 0);
    }

    /// A pool keeps its own decoders past the budget, so that a raster whose decoders alone take
    /// more does not open them again on every read; those of the other pools go first, and a pool
    /// keeps no more than the most it is allowed.
    #[test]
    fn a_pool_keeps_its_own_spare_decoders_past_the_budget() {
        let spares = SpareDecoders::new(100);
        assert_eq!(keep_tagged(&spares, 1, 0, 20, 10), NONE);
        for tag in 20..23 {
            assert_eq!(keep_tagged(&spares, 2, 0, 60, tag), if tag == 21 { vec![10] } else { vec![] });
        }
        assert_eq!(spares.bytes(), 180);
        // The other pool's decoder is kept, as the only one of its pool, and closes pool 2's.
        assert_eq!(keep_tagged(&spares, 1, 0, 20, 11), [20, 21]);
        assert_eq!(spares.bytes(), 80);
        // No more than the most a pool keeps (4 here): the fifth is not kept.
        for tag in 12..15 {
            assert_eq!(keep_tagged(&spares, 1, 0, 1, tag), NONE);
        }
        assert_eq!(keep_tagged(&spares, 1, 0, 1, 15), [15]);
        assert_eq!(spares.bytes(), 83);
    }

    #[test]
    fn a_zero_spare_budget_disables_retention() {
        let spares = SpareDecoders::new(0);
        assert_eq!(keep_tagged(&spares, 1, 0, 30, 10), [10]);
        assert_eq!(take_tagged(&spares, 1, 0), None);
        assert_eq!(spares.bytes(), 0);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn spare_decoder_budget_reads_the_process_environment() {
        const CHILD: &str = "TERRIO_TEST_SPARE_BUDGET_EXPECTED";
        if let Ok(expected) = std::env::var(CHILD) {
            let expected: u64 = expected.parse().unwrap();
            assert_eq!(SPARE_DECODERS.budget(), expected);
            assert_eq!(SPARE_DECODERS.budget(), expected);
            return;
        }
        for (value, expected) in [("512M", 512 << 20), ("2G", 2 << 30), ("0", 0), ("invalid", SPARE_DECODER_BYTES)] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "geotiff::tests::spare_decoder_budget_reads_the_process_environment", "--nocapture"])
                .env("TERRIO_TIFF_SPARE_CACHEMAX", value)
                .env(CHILD, expected.to_string())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{value}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// A pool keeps the decoders it is given: each counts for the fixed part and the tables of
    /// its image, 16 bytes a tile or strip, comes back with the image it was on, to its own pool
    /// only, and leaves the count when its pool is dropped.
    #[test]
    fn a_spare_decoder_counts_for_the_chunk_tables_of_its_image() {
        type Bytes = std::io::Cursor<Vec<u8>>;
        // 25 rows in 7 strips of 4 rows.
        let mut stripped = Bytes::default();
        {
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut stripped).unwrap();
            let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(10, 25).unwrap();
            image.rows_per_strip(4).unwrap();
            image.write_data(&[7u8; 250]).unwrap();
        }
        // 6 x 6 tiles of 16 pixels.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        let cfg =
            crate::raster::RasterConfig { cols: 96, rows: 96, bands: 1, data_type: crate::raster::DataType::U8, ..Default::default() };
        let raster = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(vec![3; 96 * 96])).unwrap();
        let options =
            crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::GTiff), tile_size: Some(16), ..Default::default() };
        let dataset = crate::RasterDataset::with_driver(raster, crate::formats::RasterDriver::GTiff, false);
        crate::write_raster_dataset(&dataset, path.to_str().unwrap(), &options).unwrap();
        let tiled = Bytes::new(std::fs::read(&path).unwrap());
        let decoder = |bytes: &Bytes| tiff::decoder::Decoder::new(Bytes::new(bytes.get_ref().clone())).unwrap();

        let spares: &'static SpareDecoders = Box::leak(Box::new(SpareDecoders::new(1 << 20)));
        let pool = DecoderPool::<Bytes>::sharing(spares);
        pool.give_back(0, decoder(&stripped));
        assert_eq!(spares.bytes(), SPARE_DECODER_OVERHEAD + 16 * 7);
        let (at, mut taken) = pool.take(0).unwrap();
        assert_eq!((at, taken.dimensions().unwrap(), spares.bytes()), (0, (10, 25), 0));
        // One decoder a pool at a time: a pool keeps no more than one per thread.
        pool.give_back(1, decoder(&tiled));
        assert_eq!(spares.bytes(), SPARE_DECODER_OVERHEAD + 16 * 36);
        let other = DecoderPool::<Bytes>::sharing(spares);
        assert!(other.take(1).is_none());
        other.give_back(0, taken);
        assert_eq!((pool.len(), other.len()), (1, 1));
        assert_eq!(spares.bytes(), 2 * SPARE_DECODER_OVERHEAD + 16 * (36 + 7));
        drop(other);
        assert_eq!(spares.bytes(), SPARE_DECODER_OVERHEAD + 16 * 36);
        let (at, mut taken) = pool.take(0).unwrap();
        assert_eq!((at, taken.dimensions().unwrap()), (1, (96, 96)));
        // The decoder of a job that waits is spare, unless none is kept: the job then holds it.
        assert!(pool.leave_while_waiting(1, taken, 0).is_none());
        assert_eq!(pool.len(), 1);
        drop(pool);
        assert_eq!(spares.bytes(), 0);
        let none = DecoderPool::<Bytes>::sharing(Box::leak(Box::new(SpareDecoders::new(0))));
        assert!(none.leave_while_waiting(0, decoder(&stripped), 0).is_some());
    }

    #[cfg(not(target_family = "wasm"))]
    fn check_full_band_under_thread_limit(threads: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        crate::set_max_threads(threads).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("strips.tif");
        let (cols, rows) = (256u32, 128u32);
        let expected: Vec<u8> = (0..cols * rows).map(|i| (i % 251) as u8).collect();
        let mut encoder = tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
        let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(cols, rows).unwrap();
        image.rows_per_strip(8).unwrap();
        image.write_data(&expected).unwrap();
        let path = path.to_str().unwrap();
        let check = || {
            use crate::raster::RasterData;
            PEAK_WORKERS.store(0, Relaxed);
            assert_eq!(crate::par::threads(), threads);
            let raster = crate::open_raster(path).unwrap();
            assert!(matches!(raster.raster.data, RasterData::U8(samples) if samples == expected));
            assert_eq!(PEAK_WORKERS.load(Relaxed), threads - 1);
            assert_eq!(LIVE_WORKERS.load(Relaxed), 0);

            PEAK_WORKERS.store(0, Relaxed);
            let mut reader = crate::open_raster_lazy(path).unwrap();
            let raster = reader.read_window(crate::Window::full(cols as usize, rows as usize), &Default::default()).unwrap();
            assert!(matches!(raster.raster.data, RasterData::U8(samples) if samples == expected));
            assert_eq!(PEAK_WORKERS.load(Relaxed), threads - 1);
            assert_eq!(LIVE_WORKERS.load(Relaxed), 0);
            true
        };
        assert!(check());
        #[cfg(target_os = "linux")]
        if threads > 1 {
            assert_eq!(crate::par::in_child(15, check), Some(0));
        }
        true
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn one_thread_limit_decodes_a_full_band_on_the_caller() {
        crate::par::alone(30, || check_full_band_under_thread_limit(1));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn two_thread_limit_decodes_a_full_band_with_one_worker_and_one_caller() {
        crate::par::alone(30, || check_full_band_under_thread_limit(2));
    }

    /// Reads the strips of an image of `chunks` with workers that start late, checks that each is placed
    /// once, and returns how many the calling thread decoded: some, if it decodes at all.
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn late_read(waits: bool, chunks: u32) -> usize {
        let mut file = std::io::Cursor::new(Vec::new());
        let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).unwrap();
        let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(16, 8 * chunks).unwrap();
        image.rows_per_strip(8).unwrap();
        image.write_data(&(0..128 * chunks).map(|i| (i / 128) as u8).collect::<Vec<u8>>()).unwrap();
        let bytes = file.into_inner();
        let err: std::sync::Arc<dyn Fn(tiff::TiffError) -> crate::Error + Send + Sync> =
            std::sync::Arc::new(|e: tiff::TiffError| crate::Error::InvalidData(e.to_string()));
        let open = {
            let bytes = bytes.clone();
            move || tiff::decoder::Decoder::new(std::io::Cursor::new(bytes.clone())).map_err(|e| crate::Error::InvalidData(e.to_string()))
        };
        // The workers start late: a reader that decodes takes the first chunk.
        let late = open.clone();
        let reopen: Reopen<std::io::Cursor<Vec<u8>>> = std::sync::Arc::new(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            late()
        });
        let mut dec = open().unwrap();
        let (mut here, mut placed) = (0, Vec::new());
        let mut decode_here = |idx| {
            here += 1;
            decode_chunk(&mut dec, None, idx, usize::MAX, &*err)
        };
        let mut place = |(idx, samples, _): DecodedChunk| {
            assert!(matches!(samples, tiff::decoder::DecodingResult::U8(v) if v == vec![idx as u8; 128]));
            placed.push(idx);
            Ok(())
        };
        let chunks: Vec<u32> = (0..chunks).collect();
        let done =
            decode_in_threads(waits, reopen, None, 0, 0, &chunks, None, usize::MAX, err.clone(), None, None, &mut decode_here, &mut place)
                .unwrap();
        assert!(done == 0 || done == chunks.len(), "partial decode: {done} of {}", chunks.len());
        // Mirror `decode_chunks` when `decode_in_threads` falls back serially (e.g. 2 active readers on 2-3 cores),
        // without counting that fallback in `here`.
        for &idx in &chunks[done..] {
            place(decode_chunk(&mut dec, None, idx, usize::MAX, &*err).unwrap()).unwrap();
        }
        placed.sort_unstable();
        assert_eq!(placed, chunks);
        here
    }

    /// With other reads in progress, a reader decodes while its workers are busy; alone, it only
    /// places what they decode. Either way each chunk is placed once.
    #[cfg(all(threads, not(target_family = "wasm")))]
    #[test]
    fn a_reader_decodes_too_while_others_read() {
        crate::par::alone(30, || {
            // Three workers at most: one a reader, of two.
            crate::set_max_threads(4).unwrap();
            assert_eq!(late_read(true, 8), 0);
            let _readers = (ActiveDecodeReader::enter(), ActiveDecodeReader::enter());
            assert!(late_read(true, 8) > 0);
            true
        });
    }

    /// The calling thread of the only read decodes one of its tiles when it has as many as there are cores.
    #[cfg(all(threads, not(target_family = "wasm")))]
    #[test]
    fn a_lone_reader_decodes_a_tile_when_there_is_one_for_each_core() {
        crate::par::alone(30, || {
            let cores = u32::try_from(cores()).unwrap();
            if (2..=200).contains(&cores) && crate::par::pool_threads() == cores as usize {
                assert!(late_read(true, cores) > 0);
                assert_eq!(late_read(true, cores + 1), 0);
                // Nor when threads read in turn or at once, until one reads again alone.
                let twice = || (late_read(true, cores) > 0, late_read(true, cores) > 0);
                assert_eq!(std::thread::scope(|s| s.spawn(twice).join().unwrap()), (false, true));
                assert_eq!(twice(), (false, true));
                let overlapped = || {
                    let _readers = (ActiveDecodeReader::enter(), ActiveDecodeReader::enter());
                    late_read(true, cores)
                };
                assert_eq!((overlapped(), twice()), (0, (false, true)));
            } else {
                eprintln!("skipped: {cores} cores, {} threads", crate::par::pool_threads());
            }
            true
        });
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn scoped_thread_limit_bounds_geotiff_reads_without_capping_process_pool() {
        crate::par::alone(30, || {
            use crate::raster::RasterData;
            use std::sync::atomic::Ordering::Relaxed;

            let dir = tempfile::tempdir().unwrap();
            // A single-chunk read under a scoped limit above 1 must not start the process pool,
            // so `set_max_threads` still succeeds afterwards.
            let single_path = dir.path().join("single_strip.tif");
            let single_data: Vec<u8> = (0..16 * 16).map(|i| i as u8).collect();
            let mut single_enc = tiff::encoder::TiffEncoder::new(std::fs::File::create(&single_path).unwrap()).unwrap();
            let mut single_img = single_enc.new_image::<tiff::encoder::colortype::Gray8>(16, 16).unwrap();
            single_img.rows_per_strip(16).unwrap();
            single_img.write_data(&single_data).unwrap();
            crate::with_thread_limit(2, || {
                let raster = crate::open_raster(single_path.to_str().unwrap()).unwrap();
                assert!(matches!(raster.raster.data, RasterData::U8(samples) if samples == single_data));
            });

            crate::set_max_threads(4).unwrap();
            let path = dir.path().join("scoped_strips.tif");
            let (cols, rows) = (256u32, 128u32);
            let expected: Vec<u8> = (0..cols * rows).map(|i| (i % 251) as u8).collect();
            let mut encoder = tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
            let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(cols, rows).unwrap();
            image.rows_per_strip(8).unwrap();
            image.write_data(&expected).unwrap();
            let path = path.to_str().unwrap();

            // Scoped limit 1: zero decode workers spawned.
            PEAK_WORKERS.store(0, Relaxed);
            crate::with_thread_limit(1, || {
                let raster = crate::open_raster(path).unwrap();
                assert!(matches!(raster.raster.data, RasterData::U8(samples) if samples == expected));
                let mut reader = crate::open_raster_lazy(path).unwrap();
                let win = reader.read_window(crate::Window::full(cols as usize, rows as usize), &Default::default()).unwrap();
                assert!(matches!(win.raster.data, RasterData::U8(samples) if samples == expected));
            });
            assert_eq!(PEAK_WORKERS.load(Relaxed), 0);
            assert_eq!(LIVE_WORKERS.load(Relaxed), 0);

            // Scoped limit 2: at most 1 decode worker (+ calling thread = 2).
            PEAK_WORKERS.store(0, Relaxed);
            crate::with_thread_limit(2, || {
                let raster = crate::open_raster(path).unwrap();
                assert!(matches!(raster.raster.data, RasterData::U8(samples) if samples == expected));
                let mut reader = crate::open_raster_lazy(path).unwrap();
                let win = reader.read_window(crate::Window::full(cols as usize, rows as usize), &Default::default()).unwrap();
                assert!(matches!(win.raster.data, RasterData::U8(samples) if samples == expected));
            });
            assert_eq!(PEAK_WORKERS.load(Relaxed), 1);
            assert_eq!(LIVE_WORKERS.load(Relaxed), 0);

            // Outside the scope, the process-wide pool of 4 threads (3 workers) is intact.
            assert_eq!(crate::par::threads(), 4);
            assert_eq!(decode_workers_free(), 3);
            true
        });
    }

    /// Reads the 8 strips of 16 x 8 pixels of a small TIFF through [`decode_in_threads`], with the
    /// decoders of `pool`, checks them, and returns how many the calling thread decoded.
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn read_strips(bytes: &std::sync::Arc<Vec<u8>>, pool: Option<&std::sync::Arc<DecoderPool<std::io::Cursor<Vec<u8>>>>>) -> usize {
        type Source = std::io::Cursor<Vec<u8>>;
        let open = {
            let bytes = bytes.clone();
            move || tiff::decoder::Decoder::new(Source::new(bytes.to_vec())).map_err(|e| crate::Error::InvalidData(e.to_string()))
        };
        let err: std::sync::Arc<dyn Fn(tiff::TiffError) -> crate::Error + Send + Sync> =
            std::sync::Arc::new(|e: tiff::TiffError| crate::Error::InvalidData(e.to_string()));
        let _reader = ActiveDecodeReader::enter();
        let mut dec = open().unwrap();
        let (mut here, mut placed) = (0, Vec::new());
        let mut decode_here = |idx| {
            here += 1;
            decode_chunk(&mut dec, None, idx, usize::MAX, &*err)
        };
        let mut place = |(idx, samples, _): DecodedChunk| {
            assert!(matches!(samples, tiff::decoder::DecodingResult::U8(v) if v == vec![idx as u8; 128]));
            placed.push(idx);
            Ok(())
        };
        let (chunks, reopen): (Vec<u32>, Reopen<Source>) = ((0..8).collect(), std::sync::Arc::new(open.clone()));
        let done =
            decode_in_threads(true, reopen, pool, 0, 0, &chunks, None, usize::MAX, err.clone(), None, None, &mut decode_here, &mut place)
                .unwrap();
        if done > 0 {
            placed.sort_unstable();
            assert_eq!((done, placed), (8, chunks));
        }
        here
    }

    /// Reads of compressed tiles wait for workers; those of strips and of raw tiles do not.
    #[cfg(threads)]
    #[test]
    fn only_reads_of_compressed_tiles_wait_for_workers() {
        let dir = tempfile::tempdir().unwrap();
        for (compression, tile_size, waits) in [("DEFLATE", Some(16), true), ("NONE", Some(16), false), ("DEFLATE", None, false)] {
            let cfg = crate::RasterConfig { rows: 64, cols: 64, data_type: crate::DataType::U8, ..Default::default() };
            let raster = crate::Raster::from_data_native(cfg, crate::raster::RasterData::U8(vec![7; 64 * 64])).unwrap();
            let dataset = crate::RasterDataset::with_driver(raster, crate::formats::RasterDriver::GTiff, false);
            let options = crate::RasterWriteOptions { compression: Some(compression.into()), tile_size, ..Default::default() };
            let path = dir.path().join("a.tif");
            crate::write_raster_dataset(&dataset, path.to_str().unwrap(), &options).unwrap();
            let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(&path).unwrap()).unwrap();
            assert_eq!(waits_for_workers(&mut dec), waits, "{compression} {tile_size:?}");
        }
    }

    /// Without a thread limit, a read whose jobs get no worker decodes on its own thread and leaves no
    /// job behind, and readers at once hand the workers on to each other within the budget.
    #[cfg(all(threads, not(target_family = "wasm")))]
    #[test]
    fn readers_share_the_decode_workers_through_the_waiting_jobs() {
        use std::sync::atomic::Ordering;
        crate::par::alone(60, || {
            let mut file = std::io::Cursor::new(Vec::new());
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).unwrap();
            let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(16, 64).unwrap();
            image.rows_per_strip(8).unwrap();
            image.write_data(&(0..16 * 64).map(|i| (i / 128) as u8).collect::<Vec<u8>>()).unwrap();
            let bytes = std::sync::Arc::new(file.into_inner());
            let limit = decode_worker_limit(crate::par::pool_threads());
            // Workers that never pass on to a waiting job.
            let held = DecodeWorkers::reserve_from(&DECODE_WORKERS, limit, limit, limit).unwrap();
            assert_eq!(read_strips(&bytes, None), if crate::par::pool_threads() > 1 { 8 } else { 0 });
            assert!(DECODE_POOL.lock().waiting.is_empty());
            // Too many readers for the workers: the read is left to its own thread at once.
            let others: Vec<_> = (0..limit).map(|_| ActiveDecodeReader::enter()).collect();
            assert_eq!(read_strips(&bytes, None), 0);
            drop((others, held));
            // Not the store of the process, whose budget the environment sets.
            let spares: &'static SpareDecoders = Box::leak(Box::new(SpareDecoders::new(1 << 20)));
            std::thread::scope(|s| {
                for _ in 0..2 {
                    s.spawn(|| {
                        let pool = std::sync::Arc::new(DecoderPool::sharing(spares));
                        (0..500).for_each(|_| _ = read_strips(&bytes, Some(&pool)));
                        // A job that waits again leaves its decoder to the others.
                        let opened = pool.opened.load(Ordering::Relaxed);
                        assert!(opened <= crate::par::pool_threads(), "{opened} decoders");
                    });
                }
            });
            assert!(PEAK_WORKERS.load(Ordering::SeqCst) <= limit);
            assert!(DECODE_POOL.lock().waiting.is_empty());
            while active_decode_workers() > 0 {
                std::thread::yield_now();
            }
            true
        });
    }

    /// A job of read `read` for [`DecodeThreadPool::submit_shared`], `running` counting the read's.
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn decode_job(
        read: usize,
        running: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
        run: impl FnOnce() -> Option<DecodeJob> + Send + 'static,
    ) -> DecodeJob {
        DecodeJob {
            read,
            running: running.clone(),
            run: Box::new(move |counted| {
                let other = run();
                drop(counted);
                other
            }),
        }
    }

    /// A job that finds the budget full waits, and runs on the worker that ends its job next. A job
    /// withdrawn does not run.
    #[cfg(all(threads, not(target_family = "wasm")))]
    #[test]
    fn a_waiting_decode_job_takes_the_worker_of_one_that_ends() {
        use std::sync::atomic::Ordering;
        use std::sync::mpsc::channel;
        crate::par::alone(30, || {
            let count = || std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (first, second, third) = (count(), count(), count());
            let (go, wait) = channel::<()>();
            let (tell, told) = channel();
            let tell_second = tell.clone();
            let job = decode_job(1, &first, move || {
                wait.recv().unwrap();
                tell.send((1, std::thread::current().id())).unwrap();
                None
            });
            DECODE_POOL.submit_shared(vec![job], 1);
            let job = decode_job(2, &second, move || {
                tell_second.send((2, std::thread::current().id())).unwrap();
                None
            });
            DECODE_POOL.submit_shared(vec![job], 1);
            DECODE_POOL.submit_shared(vec![decode_job(3, &third, || panic!("withdrawn"))], 1);
            assert_eq!([&first, &second, &third].map(|c| c.load(Ordering::SeqCst)), [1, 0, 0]);
            DECODE_POOL.withdraw(3);
            go.send(()).unwrap();
            let (one, two) = (told.recv().unwrap(), told.recv().unwrap());
            assert_eq!((one.0, two.0), (1, 2));
            assert_eq!(one.1, two.1, "on the same thread");
            while active_decode_workers() > 0 {
                std::thread::yield_now();
            }
            assert_eq!([&first, &second, &third].map(|c| c.load(Ordering::SeqCst)), [0, 0, 0]);
            true
        });
    }

    /// A reader that decodes on its own thread takes a worker from the budget; the job that waits
    /// starts when it ends.
    #[cfg(all(threads, not(target_family = "wasm")))]
    #[test]
    fn a_reader_on_its_own_thread_counts_in_the_shared_budget() {
        crate::par::alone(30, || {
            // Alone, it leaves the number of threads to be set.
            drop(SerialDecodeReader::enter());
            crate::set_max_threads(3).unwrap();
            let limit = decode_worker_limit(crate::par::pool_threads());
            let running = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (tell, told) = std::sync::mpsc::channel();
            let readers: Vec<_> = (0..limit).map(|_| SerialDecodeReader::enter()).collect();
            let job = decode_job(1, &running, move || {
                tell.send(()).unwrap();
                None
            });
            DECODE_POOL.submit_shared(vec![job], limit);
            assert!(DECODE_POOL.others_wait(0), "every core has a reader");
            assert_eq!(active_decode_workers(), 0);
            drop(readers);
            told.recv().unwrap();
            assert!(!DECODE_POOL.others_wait(0));
            true
        });
    }

    /// A job gives its worker to one of another read only, and only while its own read has chunks
    /// left: none of its jobs waits after that.
    #[cfg(all(threads, not(target_family = "wasm")))]
    #[test]
    fn a_decode_job_makes_room_for_another_read_only() {
        crate::par::alone(30, || {
            let running = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let job = |read| decode_job(read, &running, || None);
            let Err(mine) = DECODE_POOL.exchange(job(1), || true) else { panic!("none waits") };
            // No worker in this budget: both wait.
            DECODE_POOL.submit_shared(vec![job(1), job(2)], 0);
            assert!(DECODE_POOL.others_wait(1) && DECODE_POOL.others_wait(2));
            let Err(mine) = DECODE_POOL.exchange(mine, || false) else { panic!("no chunk is left") };
            let Ok(other) = DECODE_POOL.exchange(mine, || true) else { panic!("the second read waits") };
            assert_eq!(other.read, 2);
            assert!(!DECODE_POOL.others_wait(1));
            DECODE_POOL.withdraw(1);
            assert!(DECODE_POOL.lock().waiting.is_empty());
            // A read keeps its share of the workers.
            let (mut one, mut two) = (other.assign(), other.assign());
            assert!(one.make_room(1));
            assert!(!two.make_room(1));
            true
        });
    }

    /// Opening a GeoTIFF reads its header once, into the buffer that the first decoder then uses.
    #[test]
    fn opening_a_file_reads_its_header_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tif");
        let mut enc = tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
        enc.write_image::<tiff::encoder::colortype::Gray8>(16, 16, &[7; 256]).unwrap();
        let before = READS_FROM_START.with(std::cell::Cell::get);
        assert!(crate::cog::LazyRaster::open_tiff(path.to_str().unwrap()).unwrap().is_some());
        assert_eq!(READS_FROM_START.with(std::cell::Cell::get) - before, 1);
    }

    /// A continuation job is not queued once its read has been stopped, cancelled, exhausted, or
    /// has no other counted worker left running.
    #[cfg(all(threads, not(target_family = "wasm")))]
    #[test]
    fn shared_read_refuses_continuation_when_stopped_or_uncounted() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let cancel = crate::cancel::CancelToken::new();
        let read = SharedRead::<std::io::Cursor<Vec<u8>>> {
            id: 1,
            next: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            running: Arc::new(AtomicUsize::new(1)),
            shared: Some(4),
            chunks: Box::from([0u32, 1]),
            batch: 1,
            reopen: Arc::new(|| Err(crate::Error::InvalidData("unused".into()))),
            pool: None,
            extra_overhead: 0,
            ifd: 0,
            codec: None,
            limit: usize::MAX,
            err: Arc::new(|e| crate::Error::InvalidData(e.to_string())),
            cancel: Some(crate::cancel::Cancellation::from_token(cancel.clone())),
            place: None,
            #[cfg(remote)]
            cancellation: None,
            context: crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current()),
        };
        assert!(read.can_queue_continuation());
        // Last other worker exited after `make_room`.
        read.running.store(0, Ordering::Release);
        assert!(!read.can_queue_continuation());
        read.running.store(1, Ordering::Release);
        // Cleanup stopped the read.
        read.stop.store(true, Ordering::Release);
        assert!(!read.can_queue_continuation());
        read.stop.store(false, Ordering::Release);
        // Cancellation requested.
        cancel.cancel();
        assert!(!read.can_queue_continuation());
        // All chunks already claimed.
        let read_done = SharedRead::<std::io::Cursor<Vec<u8>>> { next: AtomicUsize::new(2), cancel: None, ..read };
        assert!(!read_done.can_queue_continuation());
    }

    /// A forked child's `SerialDecodeReader::drop` (`start_waiting`) renews the pool generation
    /// instead of starting waiting jobs inherited from the parent.
    #[cfg(all(unix, threads, not(target_family = "wasm")))]
    #[test]
    fn start_waiting_forgets_parent_waiting_jobs_after_fork() {
        crate::par::alone(60, || {
            crate::par::fork_safe();
            let exit = crate::par::in_child(30, || {
                let running = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                DECODE_POOL.submit_shared(vec![decode_job(42, &running, || panic!("parent waiting job ran in child"))], 0);
                let child_exit = crate::par::in_child(30, || {
                    drop(SerialDecodeReader::enter());
                    DECODE_POOL.lock().waiting.is_empty() && active_decode_workers() == 0
                });
                DECODE_POOL.withdraw(42);
                child_exit == Some(0) && DECODE_POOL.lock().waiting.is_empty()
            });
            exit == Some(0)
        });
    }

    /// Decode workers open their decoders under the options the calling thread set for itself
    /// (a credentialed STAC asset's consent read over HTTP among them), as `par::map_waiting`'s
    /// threads do.
    #[cfg(threads)]
    #[test]
    fn decode_workers_open_under_the_callers_thread_options() {
        let run = || {
            use std::sync::Mutex;
            let key = "TERRIO_TEST_DECODE_WORKER_OPTION";
            let seen: std::sync::Arc<Mutex<Vec<Option<String>>>> = std::sync::Arc::new(Mutex::new(Vec::new()));
            // Records the option as a worker sees it, then opens nothing: the chunks are left to
            // the caller.
            let seen_clone = seen.clone();
            let reopen: Reopen<std::io::Cursor<Vec<u8>>> =
                std::sync::Arc::new(move || -> crate::Result<tiff::decoder::Decoder<std::io::Cursor<Vec<u8>>>> {
                    seen_clone.lock().unwrap().push(crate::config::get(key));
                    Err(crate::Error::InvalidData("not opened".into()))
                });
            let err: std::sync::Arc<dyn Fn(tiff::TiffError) -> crate::Error + Send + Sync> =
                std::sync::Arc::new(|e: tiff::TiffError| crate::Error::InvalidData(e.to_string()));
            // Up to 10 s: a loaded runner's tests can hold the budget for a while.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            // Not one for each core, of which the caller decodes some.
            #[cfg(not(target_family = "wasm"))]
            let count = u32::try_from((cores() + 1).max(4)).unwrap();
            #[cfg(target_family = "wasm")]
            let count = 4u32;
            let chunks: Vec<u32> = (0..count).collect();
            loop {
                let decoded = crate::config::with_options(&[(key, "YES")], || {
                    let mut here = |_| panic!("the caller decodes for a lone reader");
                    decode_in_threads(
                        true,
                        reopen.clone(),
                        None,
                        0,
                        0,
                        &chunks,
                        None,
                        usize::MAX,
                        err.clone(),
                        None,
                        None,
                        &mut here,
                        &mut |_| Ok(()),
                    )
                    .unwrap()
                });
                assert_eq!(decoded, 0, "no worker opened a decoder");
                if !seen.lock().unwrap().is_empty() || crate::par::threads() < 2 || std::time::Instant::now() > deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let seen = seen.lock().unwrap().clone();
            if crate::par::threads() > 1 {
                assert!(!seen.is_empty(), "no read got decode workers");
            }
            assert!(seen.iter().all(|v| v.as_deref() == Some("YES")), "a worker lost the caller's options: {seen:?}");
        };
        // Isolate from concurrent tests that increment `ACTIVE_DECODE_READERS`.
        #[cfg(not(target_family = "wasm"))]
        crate::par::alone(30, || {
            run();
            true
        });
        #[cfg(target_family = "wasm")]
        run();
    }

    #[test]
    fn decode_chunks_stops_between_tiles_when_cancelled() {
        use crate::cancel::{CancelToken, Cancellation};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiled.tif");
        let cfg =
            crate::raster::RasterConfig { cols: 64, rows: 64, bands: 1, data_type: crate::raster::DataType::U8, ..Default::default() };
        let ds = crate::RasterDataset::new(
            crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(vec![7u8; 64 * 64])).unwrap(),
            false,
        );
        let mut opts = crate::RasterWriteOptions::default();
        opts.creation_options.push(("TILED".into(), "YES".into()));
        opts.creation_options.push(("BLOCKXSIZE".into(), "16".into()));
        opts.creation_options.push(("BLOCKYSIZE".into(), "16".into()));
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &opts).unwrap();

        let chunks: Vec<u32> = (0..16).collect();
        let err: std::sync::Arc<dyn Fn(tiff::TiffError) -> crate::Error + Send + Sync> =
            std::sync::Arc::new(|e: tiff::TiffError| crate::Error::InvalidData(e.to_string()));

        // Serial path: cancelling after the first tile stops immediately without decoding the rest.
        let file = std::fs::File::open(&path).unwrap();
        let mut dec = tiff::decoder::Decoder::new(file).unwrap();
        let token = CancelToken::new();
        let cancel = Cancellation::from_token(token.clone());
        let mut placed = 0usize;
        let res = decode_chunks::<_, std::fs::File>(
            &mut dec,
            None,
            None,
            0,
            0,
            &chunks,
            None,
            usize::MAX,
            err.clone(),
            Some(&cancel),
            None,
            |_| {
                placed += 1;
                token.cancel();
                Ok(())
            },
        );
        assert!(matches!(res, Err(crate::Error::Cancelled)), "expected Cancelled, got: {res:?}");
        assert_eq!(placed, 1, "serial decode_chunks must stop after the cancelled tile");

        // Threaded path: cancelling on placement stops remaining tiles and returns Cancelled.
        let file = std::fs::File::open(&path).unwrap();
        let mut dec = tiff::decoder::Decoder::new(file).unwrap();
        let path_reopen = path.clone();
        let reopen: Reopen<std::fs::File> = std::sync::Arc::new(move || {
            let f = std::fs::File::open(&path_reopen)?;
            tiff::decoder::Decoder::new(f).map_err(|e| crate::Error::InvalidData(e.to_string()))
        });
        let token = CancelToken::new();
        let cancel = Cancellation::from_token(token.clone());
        let mut placed = 0usize;
        let res = decode_chunks(&mut dec, Some(reopen), None, 0, 0, &chunks, None, usize::MAX, err, Some(&cancel), None, |_| {
            placed += 1;
            token.cancel();
            Ok(())
        });
        assert!(matches!(res, Err(crate::Error::Cancelled)), "expected Cancelled, got: {res:?}");
        assert!(placed < chunks.len(), "threaded decode_chunks must stop early (placed {placed} of {})", chunks.len());
    }

    /// A decoder whose strip count overflows must not retain unaccounted chunk tables.
    /// This malformed geometry is accepted by tiff's directory reader; GDAL 3.13.3 is
    /// the reference version for the surrounding TIFF conformance tests.
    #[test]
    fn a_spare_decoder_with_an_unknown_chunk_count_is_dropped() {
        let chunks = u32::MAX.div_ceil(4096);
        let table_at = 8 + 2 + 10 * 12 + 4;
        let entries = [
            (256u16, 4u16, 1, 1),
            (257, 4, 1, u32::MAX),
            (258, 3, 1, 8),
            (259, 3, 1, 1),
            (262, 3, 1, 1),
            (273, 4, chunks, table_at),
            (277, 3, 1, 1),
            (278, 4, 1, 4096),
            (279, 4, chunks, table_at + 4 * chunks),
            (284, 3, 1, 1),
        ];
        let mut bytes = b"II*\0\x08\0\0\0".to_vec();
        bytes.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in entries {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&count.to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.resize((table_at + 8 * chunks) as usize, 0);
        let mut decoder = tiff::decoder::Decoder::new(std::io::Cursor::new(bytes)).unwrap();
        assert!(decoder.strip_count().is_err());
        let spares = Box::leak(Box::new(SpareDecoders::new(1 << 20)));
        let pool = DecoderPool::sharing(spares);
        pool.give_back(0, decoder);
        assert_eq!(pool.len(), 0);
        assert_eq!(spares.bytes(), 0);
    }

    /// JPEG comments form a large, valid tables stream; pixels remain constant gray.
    /// GDAL 3.13.3 is the independent JPEG reference used by the conformance tests.
    #[test]
    fn spare_decoder_cost_includes_retained_jpeg_tables_without_rereading() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };
        use tiff::tags::Tag;
        struct Observed {
            bytes: std::io::Cursor<Vec<u8>>,
            read: Arc<AtomicUsize>,
        }
        impl Read for Observed {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                let n = self.bytes.read(bytes)?;
                self.read.fetch_add(n, Relaxed);
                Ok(n)
            }
        }
        impl Seek for Observed {
            fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
                self.bytes.seek(from)
            }
        }
        let mut tables = vec![0xff, 0xd8];
        for _ in 0..4 {
            tables.extend_from_slice(&[0xff, 0xfe, 0x80, 0x02]);
            tables.extend_from_slice(&[b'x'; 32768]);
        }
        tables.extend_from_slice(&[0xff, 0xd9]);
        let spares = Box::leak(Box::new(SpareDecoders::new(64 << 10)));
        let mut pools = Vec::new();
        for compression in [1u16, 7] {
            let mut payload = vec![7u8; 16 * 16];
            if compression == 7 {
                payload.clear();
                jpeg_encoder::Encoder::new(&mut payload, 90).encode(&[7; 16 * 16], 16, 16, jpeg_encoder::ColorType::Luma).unwrap();
            }
            let mut bytes = std::io::Cursor::new(Vec::new());
            {
                let mut encoder = tiff::encoder::TiffEncoder::new(&mut bytes).unwrap();
                let mut directory = encoder.image_directory().unwrap();
                let offset = directory.write_data(payload.as_slice()).unwrap();
                for (tag, value) in [
                    (Tag::ImageWidth, 16u32),
                    (Tag::ImageLength, 16),
                    (Tag::RowsPerStrip, 16),
                    (Tag::StripOffsets, offset as u32),
                    (Tag::StripByteCounts, payload.len() as u32),
                ] {
                    directory.write_tag(tag, value).unwrap();
                }
                for (tag, value) in [
                    (Tag::BitsPerSample, 8u16),
                    (Tag::SamplesPerPixel, 1),
                    (Tag::PhotometricInterpretation, 1),
                    (Tag::Compression, compression),
                ] {
                    directory.write_tag(tag, value).unwrap();
                }
                directory.write_tag(Tag::JPEGTables, tables.as_slice()).unwrap();
                directory.finish().unwrap();
            }
            let data = bytes.into_inner();
            let dataset = crate::memory::open_raster_bytes(data.clone(), "gray.tif").unwrap();
            assert_eq!(dataset.raster.data.to_f64_vec(), vec![7.0; 16 * 16]);
            let read = Arc::new(AtomicUsize::new(0));
            let decoder = tiff::decoder::Decoder::new(Observed { bytes: std::io::Cursor::new(data), read: read.clone() }).unwrap();
            let before = read.load(Relaxed);
            let pool = DecoderPool::sharing(spares);
            pool.give_back(0, decoder);
            assert_eq!(read.load(Relaxed), before, "accounting must not reread the JPEG tables");
            pools.push(pool);
            let retained_tables = if compression == 7 { tables.len() as u64 } else { 0 };
            assert_eq!(spares.bytes(), SPARE_DECODER_OVERHEAD + 16 + retained_tables);
        }
        assert_eq!((pools[0].len(), pools[1].len()), (0, 1));
    }

    /// A worker takes the most recently used spare decoder on its image, and one on another image
    /// only when there is none; never one of another pool.
    #[test]
    fn a_spare_decoder_on_the_image_is_taken_first() {
        let spares = SpareDecoders::new(1000);
        for (ifd, tag) in [(0, 10), (1, 11), (0, 12), (1, 13)] {
            assert_eq!(keep_tagged(&spares, 1, ifd, 1, tag), NONE);
        }
        assert_eq!(keep_tagged(&spares, 2, 0, 1, 20), NONE);
        assert_eq!(take_tagged(&spares, 1, 0), Some((12, 0)));
        assert_eq!(take_tagged(&spares, 1, 0), Some((10, 0)));
        assert_eq!(take_tagged(&spares, 1, 0), Some((13, 1)));
        assert_eq!(take_tagged(&spares, 1, 2), Some((11, 1)));
        assert_eq!(take_tagged(&spares, 1, 0), None);
        assert_eq!(spares.bytes(), 1);
        assert_eq!(take_tagged(&spares, 2, 0), Some((20, 0)));
        assert_eq!(spares.bytes(), 0);
    }

    /// A child forked while decode workers are reserved sees a reset budget and does not underflow
    /// `DECODE_WORKERS` when an inherited reservation guard drops. Runs in a process of its own
    /// (`par::alone`) so the fork handler never cancels unrelated tests' active `map_waiting` batches.
    #[test]
    #[cfg(unix)]
    fn decode_workers_budget_resets_across_fork_without_underflow() {
        use std::sync::atomic::Ordering;
        crate::par::alone(60, || {
            // Register atfork handlers before reserving.
            crate::par::fork_safe();
            let exit = crate::par::in_child(30, || {
                let limit = decode_worker_limit(crate::par::threads()).max(2);
                let parent_guard = DecodeWorkers::reserve_from(&DECODE_WORKERS, limit, limit, 1).expect("reserve full budget");
                let before = DECODE_WORKERS.load(Ordering::SeqCst);
                let child_exit = crate::par::in_child(30, move || {
                    // `child()` cleared the parent's count; the child gets the full budget.
                    if DECODE_WORKERS.load(Ordering::SeqCst) != 0 {
                        return false;
                    }
                    let child_guard = DecodeWorkers::reserve_from(&DECODE_WORKERS, limit, limit, 1);
                    let reserved = child_guard.is_some();
                    // Dropping the inherited parent guard must not touch the child's counter.
                    drop(parent_guard);
                    let still_reserved = DECODE_WORKERS.load(Ordering::SeqCst) == limit;
                    drop(child_guard);
                    let clean = DECODE_WORKERS.load(Ordering::SeqCst) == 0;
                    reserved && still_reserved && clean
                });
                before == limit && child_exit == Some(0) && DECODE_WORKERS.load(Ordering::SeqCst) == 0
            });
            exit == Some(0)
        });
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn decode_budget_rereads_explicit_limit_after_pool_startup_and_skips_startup_on_serial_paths() {
        use std::cell::Cell;

        // Single-chunk reads and scoped limit 1 return before starting the pool.
        let started = Cell::new(false);
        assert_eq!(
            resolve_decode_budget(
                1,
                false,
                None,
                || None,
                || {
                    started.set(true);
                    4
                }
            ),
            None
        );
        assert!(!started.get());

        assert_eq!(
            resolve_decode_budget(
                4,
                false,
                Some(1),
                || None,
                || {
                    started.set(true);
                    4
                }
            ),
            None
        );
        assert!(!started.get());

        assert_eq!(
            resolve_decode_budget(
                4,
                true,
                Some(4),
                || None,
                || {
                    started.set(true);
                    4
                }
            ),
            None
        );
        assert!(!started.get());

        // Concurrent set_max_threads(2) between initial check and pool startup applies the capped rules.
        let explicit = Cell::new(None);
        let budget = resolve_decode_budget(
            4,
            false,
            None,
            || explicit.get(),
            || {
                explicit.set(Some(2));
                2
            },
        );
        assert_eq!(budget, Some((1, 1, 1)));

        // Concurrent set_max_threads(1) or CPU-pool codec with concurrent cap falls back to serial.
        let explicit = Cell::new(None);
        assert_eq!(
            resolve_decode_budget(
                4,
                false,
                None,
                || explicit.get(),
                || {
                    explicit.set(Some(1));
                    1
                }
            ),
            None
        );
        let explicit = Cell::new(None);
        assert_eq!(
            resolve_decode_budget(
                4,
                true,
                None,
                || explicit.get(),
                || {
                    explicit.set(Some(2));
                    2
                }
            ),
            None
        );

        // Concurrent set_max_threads(2) with a larger scoped cap takes the stricter explicit cap.
        let explicit = Cell::new(None);
        let budget = resolve_decode_budget(
            4,
            false,
            Some(4),
            || explicit.get(),
            || {
                explicit.set(Some(2));
                2
            },
        );
        assert_eq!(budget, Some((1, 1, 1)));

        // Uncapped path uses pool_threads() and decode_worker_limit().
        let budget = resolve_decode_budget(4, false, None, || None, || 4);
        assert_eq!(budget, Some((4, 2, decode_worker_limit(4))));
    }

    /// Keeps idle decode workers parked, whatever the time, until it is dropped.
    #[cfg(not(target_family = "wasm"))]
    struct HoldIdle;

    #[cfg(not(target_family = "wasm"))]
    impl HoldIdle {
        fn enter() -> Self {
            DECODE_POOL.lock().hold_idle = true;
            Self
        }
    }

    #[cfg(not(target_family = "wasm"))]
    impl Drop for HoldIdle {
        fn drop(&mut self) {
            let mut state = DECODE_POOL.lock();
            state.hold_idle = false;
            state.idle.iter().for_each(|worker| worker.notify_one());
        }
    }

    /// Tasks go to the decode workers that parked last, whose caches are warm, so the others expire.
    #[cfg(all(threads, not(target_family = "wasm")))]
    #[test]
    fn decode_tasks_wake_the_workers_that_parked_last() {
        use std::sync::{Arc, Barrier, mpsc};
        crate::par::alone(30, || {
            let _hold = HoldIdle::enter();
            let parked = |n: usize| {
                let state = DECODE_POOL.lock();
                let state = DECODE_POOL.parked.wait_while(state, |s| s.parked_ids.len() < n).unwrap();
                state.parked_ids.clone()
            };
            let run = |n: usize| {
                let (tx, rx) = mpsc::channel();
                let together = Arc::new(Barrier::new(n));
                let task = |_| -> Box<dyn FnOnce() + Send> {
                    let (tx, together) = (tx.clone(), together.clone());
                    Box::new(move || {
                        together.wait();
                        tx.send(std::thread::current().id()).unwrap();
                    })
                };
                DECODE_POOL.submit((0..n).map(task).collect());
                rx.iter().take(n).collect::<std::collections::HashSet<_>>()
            };
            let already = DECODE_POOL.lock().parked_ids.len();
            run(already + 4);
            for n in [1, 1, 2, 1, 3, 2] {
                let last: std::collections::HashSet<_> = parked(already + 4).into_iter().rev().take(n).collect();
                assert_eq!(run(n), last);
            }
            true
        });
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn concurrent_single_row_strip_reads_reuse_decode_workers_cleanly() {
        let run = || {
            use crate::raster::{DataType, Raster, RasterConfig, RasterData};
            use crate::{Window, WindowOptions};
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("strip1_planar.tif");
            let (cols, rows, bands) = (128usize, 512usize, 3usize);
            let mut data = vec![0u8; cols * rows * bands];
            for b in 0..bands {
                for y in 0..rows {
                    for x in 0..cols {
                        data[b * rows * cols + y * cols + x] = ((b * 53 + y * 7 + x) & 0xff) as u8;
                    }
                }
            }
            let cfg = RasterConfig { cols, rows, bands, data_type: DataType::U8, ..Default::default() };
            let raster = Raster::from_data_native(cfg, RasterData::U8(data.clone())).unwrap();
            let dataset = crate::RasterDataset::with_driver(raster, crate::formats::RasterDriver::GTiff, false);
            let write_opts = crate::RasterWriteOptions {
                driver: Some(crate::formats::RasterDriver::GTiff),
                compression: Some("LZW".into()),
                creation_options: vec![
                    ("INTERLEAVE".into(), "BAND".into()),
                    ("TILED".into(), "NO".into()),
                    ("BLOCKYSIZE".into(), "1".into()),
                ],
                ..Default::default()
            };
            crate::write_raster_dataset(&dataset, path.to_str().unwrap(), &write_opts).unwrap();
            let path_str = path.to_str().unwrap().to_string();

            #[cfg(not(target_family = "wasm"))]
            {
                let mut reader = crate::open_raster_lazy(&path_str).unwrap();
                let read_and_record = |reader: &mut crate::LazyRaster, y0: usize| -> std::collections::HashSet<std::thread::ThreadId> {
                    *RECORDED_DECODE_WORKERS.lock().unwrap() = Some(Vec::new());
                    let w = Window::new(0, y0, cols, 64);
                    let ds = reader.read_window(w, &WindowOptions { bands: vec![1, 2, 3], overview: None }).unwrap();
                    let got = ds.raster.data.as_u8_slice().unwrap();
                    for b in 0..bands {
                        for dy in 0..64 {
                            let src_off = b * rows * cols + (y0 + dy) * cols;
                            let dst_off = b * 64 * cols + dy * cols;
                            assert_eq!(&got[dst_off..dst_off + cols], &data[src_off..src_off + cols]);
                        }
                    }
                    RECORDED_DECODE_WORKERS.lock().unwrap().take().unwrap().into_iter().collect()
                };
                if crate::par::threads() > 1 {
                    // Controlled same-worker reuse check: hold idle workers in `DECODE_POOL` so
                    // the 100 ms idle timeout cannot fire between windows, and run both disjoint
                    // uncached windows with a 1-worker budget (`with_thread_limit(2)`).
                    {
                        let _hold = HoldIdle::enter();
                        let first = crate::with_thread_limit(2, || read_and_record(&mut reader, 0));
                        assert_eq!(first.len(), 1, "expected 1 decode worker under thread limit 2, got {first:?}");
                        let state = DECODE_POOL.lock();
                        let _state = DECODE_POOL
                            .parked
                            .wait_while(state, |s| !s.parked_ids.iter().any(|id| first.contains(id)))
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        drop(_state);
                        let second = crate::with_thread_limit(2, || read_and_record(&mut reader, 64));
                        assert_eq!(
                            second, first,
                            "expected parked decode worker ({first:?}) to be reused for second disjoint window ({second:?})"
                        );
                    }
                    // Multi-worker coverage with normal idle-timeout behavior restored.
                    let multi = read_and_record(&mut reader, 128);
                    assert!(!multi.is_empty(), "expected parallel strip decode workers on multi-worker window");
                }
                crate::block_cache::clear();
            }

            std::thread::scope(|scope| {
                for t in 0..4usize {
                    let path_str = &path_str;
                    let data = &data;
                    scope.spawn(move || {
                        let mut reader = crate::open_raster_lazy(path_str).unwrap();
                        // Step across disjoint y ranges so every successive window touches uncached
                        // 1-row strips and submits fresh decode work rather than hitting cached rows.
                        for row_tile in 0..4usize {
                            let y0 = (t * 4 + row_tile) * 32;
                            let w = Window::new(0, y0, cols, 32);
                            let ds = reader.read_window(w, &WindowOptions { bands: vec![1, 2, 3], overview: None }).unwrap();
                            let got = ds.raster.data.as_u8_slice().unwrap();
                            for b in 0..bands {
                                for dy in 0..32 {
                                    let src_off = b * rows * cols + (y0 + dy) * cols;
                                    let dst_off = b * 32 * cols + dy * cols;
                                    assert_eq!(&got[dst_off..dst_off + cols], &data[src_off..src_off + cols]);
                                }
                            }
                        }
                    });
                }
            });
            true
        };
        // Run in an isolated process so unrelated parallel tests cannot exhaust `DECODE_WORKERS`
        // (which would fall back to serial decoding) or steal our parked pool workers.
        #[cfg(not(target_family = "wasm"))]
        crate::par::alone(30, run);
        #[cfg(target_family = "wasm")]
        assert!(run());
    }

    #[cfg(all(unix, not(target_family = "wasm")))]
    #[test]
    fn decode_pool_hold_for_fork_joins_timed_out_workers() {
        // Isolate in its own process so no concurrent test submits to `DECODE_POOL` and reaps
        // `exiting` before we verify `hold_for_fork` joins the timed-out worker.
        crate::par::alone(30, || {
            let barrier = TaskBarrier::new(1);
            let guard = TaskBarrierGuard(barrier.clone());
            DECODE_POOL.submit(vec![Box::new(move || {
                let _done = guard;
            })]);
            barrier.wait_all();
            // Poll with a bounded deadline until the worker times out (100 ms) and queues its
            // JoinHandle in `exiting`.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while DECODE_POOL.lock().exiting.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(!DECODE_POOL.lock().exiting.is_empty(), "expected timed-out decode worker in exiting list before hold_for_fork");
            let held = DECODE_POOL.hold_for_fork();
            assert!(held.exiting.is_empty());
            drop(held);
            true
        });
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn fair_decode_want_splits_budget_across_concurrent_readers() {
        // Default 12-core budget (`worker_limit = 12`, `minimum = 2`):
        // a lone reader keeps full parallelism; concurrent readers divide remaining cores evenly
        // so `active_readers * (1 + per_reader) <= worker_limit`. Readers decode serially when the
        // budget does not hold `minimum` workers for each.
        assert_eq!(fair_decode_want(12, 12, 2, 1, false), Some(12));
        assert_eq!(fair_decode_want(12, 12, 2, 2, false), Some(5));
        assert_eq!(fair_decode_want(12, 12, 2, 3, false), Some(3));
        assert_eq!(fair_decode_want(12, 12, 2, 4, false), Some(2));
        assert_eq!(fair_decode_want(12, 12, 2, 8, false), None);
        // Cores left idle when one is kept for each caller: every reader still gets the minimum.
        assert_eq!(fair_decode_want(12, 12, 2, 5, false), Some(2));
        assert_eq!(fair_decode_want(4, 4, 2, 2, false), Some(2));
        assert_eq!(fair_decode_want(4, 4, 2, 3, false), None);
        // Explicit cap (`set_max_threads(4)` => `worker_limit = 3`, `want = 3`, `minimum = 1`).
        assert_eq!(fair_decode_want(3, 3, 1, 1, true), Some(3));
        assert_eq!(fair_decode_want(3, 3, 1, 2, true), Some(1));
        assert_eq!(fair_decode_want(3, 3, 1, 3, true), None);
    }

    /// GDAL 3.12+ reads `TIFFTAG_COLORMAP` (tag 320) regardless of `PhotometricInterpretation`
    /// (e.g. GeoTIFFs where `write_colormap`/`SetColorTable` ran after writing pixels keep
    /// `PhotometricInterpretation = 1` alongside `ColorMap`), supports unscaled 8-bit tables,
    /// honors `GDAL_METADATA` `COLORINTERP` overrides, and ignores malformed table lengths.
    #[test]
    fn reads_colormap_tag_when_photometric_is_minisblack() {
        fn build_tiff(photometric: u16, spp: u16, cm_scale: u16, cm_entries: usize, extra_alpha: bool, gdal_md: Option<&str>) -> Vec<u8> {
            let pixels: Vec<u8> = (0..16 * spp as usize).map(|i| (i % 8) as u8).collect();
            let mut tags: Vec<(u16, u16, u32, Vec<u8>)> = vec![
                (256, 3, 1, 4u16.to_le_bytes().to_vec()),
                (257, 3, 1, 4u16.to_le_bytes().to_vec()),
                (258, 3, u32::from(spp), (0..spp).flat_map(|_| 8u16.to_le_bytes()).collect()),
                (259, 3, 1, 1u16.to_le_bytes().to_vec()),
                (262, 3, 1, photometric.to_le_bytes().to_vec()),
                (273, 4, 1, 8u32.to_le_bytes().to_vec()),
                (277, 3, 1, spp.to_le_bytes().to_vec()),
                (278, 3, 1, 4u16.to_le_bytes().to_vec()),
                (279, 4, 1, (pixels.len() as u32).to_le_bytes().to_vec()),
                (284, 3, 1, 1u16.to_le_bytes().to_vec()),
                (339, 3, u32::from(spp), (0..spp).flat_map(|_| 1u16.to_le_bytes()).collect()),
            ];
            if cm_entries > 0 {
                let mut cm = vec![0u16; 3 * cm_entries];
                for i in 0..8.min(cm_entries) {
                    cm[i] = (30 * i as u16) * cm_scale;
                    cm[cm_entries + i] = (255 - 30 * i as u16) * cm_scale;
                    cm[2 * cm_entries + i] = 7 * cm_scale;
                }
                let raw: Vec<u8> = cm.into_iter().flat_map(u16::to_le_bytes).collect();
                tags.push((320, 3, (3 * cm_entries) as u32, raw));
            }
            if extra_alpha {
                tags.push((338, 3, 1, 2u16.to_le_bytes().to_vec()));
            }
            if let Some(xml) = gdal_md {
                let mut raw = xml.as_bytes().to_vec();
                raw.push(0);
                tags.push((42112, 2, raw.len() as u32, raw));
            }
            tags.sort_by_key(|(t, _, _, _)| *t);

            let mut buf = b"II\x2a\x00\x00\x00\x00\x00".to_vec();
            buf.extend_from_slice(&pixels);
            if !buf.len().is_multiple_of(2) {
                buf.push(0);
            }
            let ifd_off = buf.len() as u32;
            buf[4..8].copy_from_slice(&ifd_off.to_le_bytes());
            buf.extend_from_slice(&(tags.len() as u16).to_le_bytes());
            let ext_start = buf.len() + tags.len() * 12 + 4;
            let mut ext = Vec::new();
            for (tag, typ, cnt, data) in tags {
                buf.extend_from_slice(&tag.to_le_bytes());
                buf.extend_from_slice(&typ.to_le_bytes());
                buf.extend_from_slice(&cnt.to_le_bytes());
                if data.len() <= 4 {
                    let mut inline = [0u8; 4];
                    inline[..data.len()].copy_from_slice(&data);
                    buf.extend_from_slice(&inline);
                } else {
                    let off = (ext_start + ext.len()) as u32;
                    buf.extend_from_slice(&off.to_le_bytes());
                    ext.extend_from_slice(&data);
                    if !ext.len().is_multiple_of(2) {
                        ext.push(0);
                    }
                }
            }
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&ext);
            buf
        }

        // Photometric=1 + ColorMap + GDAL_METADATA COLORINTERP=Palette (rasterio write_colormap after write).
        let bytes = build_tiff(
            1,
            1,
            257,
            256,
            false,
            Some(r#"<GDALMetadata><Item name="COLORINTERP" sample="0" role="colorinterp">Palette</Item></GDALMetadata>"#),
        );
        let tags = read_geo_tags_from(std::io::Cursor::new(&bytes)).unwrap();
        assert_eq!(tags.color_table.len(), 256);
        assert_eq!(tags.color_table[3], [90, 165, 7, 255]);
        assert_eq!(tags.band_properties[0].color_interp.as_deref(), Some("Palette"));

        // Photometric=1 + ColorMap without GDAL_METADATA still sets band 1 to Palette.
        let bytes_no_md = build_tiff(1, 1, 257, 256, false, None);
        let tags_no_md = read_geo_tags_from(std::io::Cursor::new(&bytes_no_md)).unwrap();
        assert_eq!(tags_no_md.color_table[3], [90, 165, 7, 255]);
        assert_eq!(tags_no_md.band_properties[0].color_interp.as_deref(), Some("Palette"));

        // Photometric=1 + ColorMap + Alpha (2 bands).
        let bytes_pa = build_tiff(1, 2, 257, 256, true, None);
        let tags_pa = read_geo_tags_from(std::io::Cursor::new(&bytes_pa)).unwrap();
        assert_eq!(tags_pa.color_table[3], [90, 165, 7, 255]);
        assert_eq!(tags_pa.band_properties[0].color_interp.as_deref(), Some("Palette"));
        assert_eq!(tags_pa.band_properties[1].color_interp.as_deref(), Some("Alpha"));

        // Unscaled 8-bit ColorMap entries (<= 255) and <<8-scaled entries both decode accurately.
        let tags_8bit = read_geo_tags_from(std::io::Cursor::new(build_tiff(1, 1, 1, 256, false, None))).unwrap();
        assert_eq!(tags_8bit.color_table[3], [90, 165, 7, 255]);
        let tags_256 = read_geo_tags_from(std::io::Cursor::new(build_tiff(1, 1, 256, 256, false, None))).unwrap();
        assert_eq!(tags_256.color_table[3], [90, 165, 7, 255]);

        // Explicit GDAL_METADATA COLORINTERP=Gray overrides default Palette interpretation while keeping table.
        let bytes_gray = build_tiff(
            1,
            1,
            257,
            256,
            false,
            Some(r#"<GDALMetadata><Item name="COLORINTERP" sample="0" role="colorinterp">Gray</Item></GDALMetadata>"#),
        );
        let tags_gray = read_geo_tags_from(std::io::Cursor::new(&bytes_gray)).unwrap();
        assert_eq!(tags_gray.color_table[3], [90, 165, 7, 255]);
        assert_eq!(tags_gray.band_properties[0].color_interp.as_deref(), Some("Gray"));

        // Incorrect ColorMap entry count (8 instead of 256 for 8-bit) is ignored on grayscale, matching libtiff/GDAL.
        let tags_bad = read_geo_tags_from(std::io::Cursor::new(build_tiff(1, 1, 257, 8, false, None))).unwrap();
        assert!(tags_bad.color_table.is_empty());
        assert_eq!(tags_bad.band_properties[0].color_interp.as_deref(), Some("Gray"));

        // Explicit Photometric=3 (Palette) retains lenient acceptance for non-standard/padded table lengths.
        let tags_padded = read_geo_tags_from(std::io::Cursor::new(build_tiff(3, 1, 257, 300, false, None))).unwrap();
        assert_eq!(tags_padded.color_table.len(), 300);
        assert_eq!(tags_padded.color_table[3], [90, 165, 7, 255]);
        assert_eq!(tags_padded.band_properties[0].color_interp.as_deref(), Some("Palette"));

        // Stray ColorMap on an RGB image (Photometric=2) is ignored so band 1 stays Red.
        let tags_rgb = read_geo_tags_from(std::io::Cursor::new(build_tiff(2, 3, 257, 256, false, None))).unwrap();
        assert!(tags_rgb.color_table.is_empty());
        assert_eq!(tags_rgb.band_properties[0].color_interp.as_deref(), Some("Red"));
        assert_eq!(tags_rgb.band_properties[1].color_interp.as_deref(), Some("Green"));
        assert_eq!(tags_rgb.band_properties[2].color_interp.as_deref(), Some("Blue"));
    }
}
