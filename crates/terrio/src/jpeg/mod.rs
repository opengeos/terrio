//! A baseline and progressive JPEG decoder that reproduces libjpeg's output, as GDAL decodes JPEG
//! with libjpeg(-turbo): the same integer IDCT (`jidctint.c`, the default "islow" method),
//! DCT-scaled 1/2, 1/4 and 1/8 IDCTs (`jidctred.c`, `jdmaster.c`), progressive block smoothing
//! (`jdcoefct.c`), "fancy" chroma upsampling (`jdsample.c`), and YCbCr to RGB conversion
//! (`jdcolor.c`), bit for bit.
//!
//! It reads 8-bit Huffman-coded sequential (baseline and extended) and progressive JPEG streams,
//! both whole and lazily by MCU row (with bounded O(width) working memory); arithmetic-coded,
//! lossless and 12-bit streams are left to other decoders.
//!
//! The submodules hold the stages, each naming the libjpeg-turbo sources it derives from:
//! [`markers`] (segments shared by every parser), [`eager`] (the whole-image sequential decoder),
//! [`header`] (the lazy reader's header and scan index), [`source`], [`entropy`], [`idct`],
//! [`color`] (upsampling and colour conversion), [`smooth`] (progressive block smoothing),
//! [`stream`] (the row-streaming decoder), and [`encode`] / [`encode_simd`] (the baseline 8-bit
//! SIMD encoder).

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

mod color;
mod decode_simd;
mod eager;
pub(crate) mod encode;
mod encode_simd;
mod entropy;
mod header;
mod idct;
mod markers;
#[cfg(test)]
mod resource_tests;
mod smooth;
mod source;
mod stream;
#[cfg(test)]
mod tests;

use color::*;
use eager::*;
use entropy::*;
use header::*;
use idct::*;
use markers::*;
use smooth::*;
use source::*;
use stream::*;

pub(crate) use header::JpegHeader;
pub(crate) use source::JpegSource;
pub(crate) use stream::LazyJpegState;

/// Maximum number of `SOS` scans accepted in multi-scan JPEG streams (progressive and
/// non-interleaved sequential) and in the eager sequential decoder (`decode_frame`), bounding
/// scan-index metadata, active entropy buffers and decode work against adversarial scan floods.
///
/// The lazy single-scan sequential fast path in [`JpegHeader::index_scans`] stops at the first
/// `SOS` once it covers all frame components without scanning past its entropy body for trailing
/// markers.
const MAX_SCANS: usize = 256;

/// A decoded image: `components` samples per pixel, interleaved, row after row.
#[derive(Debug)]
pub(crate) struct Image {
    pub width: usize,
    pub height: usize,
    pub components: usize,
    pub data: Vec<u8>,
}

/// How the components of a multi-component image are delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Color {
    /// As coded (libjpeg's `JCS_UNKNOWN` output, as libtiff asks for RGB TIFFs).
    Raw,
    /// Converted from YCbCr to RGB.
    Rgb,
    /// Converted from Adobe YCCK to CMYK.
    Cmyk,
    /// RGB (from YCbCr) for 3-component streams or CMYK (from YCCK) for 4-component streams when
    /// the stream's markers and component identifiers say so, as libjpeg decides (`jdapimin.c`:
    /// a JFIF marker, an Adobe marker's transform, identifiers 1, 2, 3).
    Auto,
}

#[derive(Debug)]
pub(crate) enum DecodeError {
    Resource(String),
    InvalidData(String),
    Unsupported(String),
    /// A read failure of the underlying file (not a truncated or corrupt stream).
    Io(std::io::Error),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resource(message) | Self::InvalidData(message) | Self::Unsupported(message) => f.write_str(message),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<String> for DecodeError {
    fn from(message: String) -> Self {
        Self::InvalidData(message)
    }
}

impl From<&str> for DecodeError {
    fn from(message: &str) -> Self {
        Self::InvalidData(message.into())
    }
}

impl From<std::io::Error> for DecodeError {
    /// Running out of input is a truncated stream, so invalid data; any other read failure (EIO,
    /// a failed remote read) stays an I/O error rather than being reported as a corrupt file.
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::UnexpectedEof { Self::InvalidData(error.to_string()) } else { Self::Io(error) }
    }
}

type Result<T> = std::result::Result<T, DecodeError>;

/// Typed resource failures, preserved by the codec's format wrappers.
pub(crate) fn is_resource_refusal(error: &DecodeError) -> bool {
    matches!(error, DecodeError::Resource(_))
}

/// Streams this decoder intentionally leaves to another decoder (lossless, arithmetic, 12-bit).
#[cfg(test)]
pub(crate) fn is_unsupported(error: &DecodeError) -> bool {
    matches!(error, DecodeError::Unsupported(_))
}

/// A zeroed buffer of the product of `dims` bytes, allocated fallibly: the sizes come from the
/// frame header.
fn zeroed(dims: &[usize], what: &str) -> Result<Vec<u8>> {
    use crate::dataset::fallible;
    fallible::len(dims, what).and_then(|n| fallible::filled(n, 0u8, what)).map_err(|e| DecodeError::Resource(e.to_string()))
}

/// The zigzag order: the natural index of each coefficient.
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56,
    57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Reads baseline frame dimensions without allocating component planes.
/// Unlike a color decoder, this also accepts raw two-component frames.
pub(crate) fn frame_dimensions(data: &[u8]) -> Result<(usize, usize, usize)> {
    frame_header(data, |marker| matches!(marker, 0xc0 | 0xc1))
}

/// Reads the dimensions any frame header declares (baseline, extended, progressive, lossless or
/// arithmetic-coded: every SOF marker), without decoding its scans: what a file declares before
/// [`decode_file`] allocates for it, including the progressive frames `jpeg-decoder` reads.
pub(crate) fn declared_frame_dimensions(data: &[u8]) -> Result<(usize, usize, usize)> {
    frame_header(data, |marker| matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf))
}

/// The `(width, height, components)` of the first frame header whose marker `is_frame` accepts.
fn frame_header(data: &[u8], is_frame: impl Fn(u8) -> bool) -> Result<(usize, usize, usize)> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return Err("not a JPEG stream".into());
    }
    let mut pos = 2;
    while pos < data.len() {
        while pos < data.len() && data[pos] != 0xff {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xff {
            pos += 1;
        }
        let Some(&marker) = data.get(pos) else { break };
        pos += 1;
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        if (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            continue;
        }
        let len = u16::from_be_bytes([*data.get(pos).ok_or("truncated JPEG")?, *data.get(pos + 1).ok_or("truncated JPEG")?]) as usize;
        if len < 2 {
            return Err("invalid JPEG segment length".into());
        }
        let segment = data.get(pos + 2..pos + len).ok_or("truncated JPEG segment")?;
        pos += len;
        if is_frame(marker) {
            if segment.len() < 6 {
                return Err("truncated JPEG frame header".into());
            }
            let height = u16::from_be_bytes([segment[1], segment[2]]) as usize;
            let width = u16::from_be_bytes([segment[3], segment[4]]) as usize;
            return Ok((width, height, segment[5] as usize));
        }
    }
    Err("no JPEG frame header".into())
}

/// Decodes a JPEG stream.
pub(crate) fn decode(data: &[u8], color: Color) -> Result<Image> {
    decode_into(data, color, |_| None)
}

/// [`decode`] into the buffer that `spare` has for an image of a number of bytes, if any. A large image of one
/// scan, as most are, is made a few rows at a time.
pub(crate) fn decode_into(data: &[u8], color: Color, spare: impl FnOnce(usize) -> Option<Vec<u8>>) -> Result<Image> {
    decode_with(data, color, spare, BY_ROWS_BYTES)
}

/// [`decode_into`], by rows when the image's planes take `least` bytes or more.
fn decode_with(data: &[u8], color: Color, spare: impl FnOnce(usize) -> Option<Vec<u8>>, least: usize) -> Result<Image> {
    let mut spare = Some(spare);
    let mut take = |len| spare.take().and_then(|spare| spare(len));
    match decode_frame(data, color, Some((least, &mut take)))? {
        Decoded::Image(image) => Ok(image),
        Decoded::Planes(width, height, comps, color) => {
            let len = width.saturating_mul(height).saturating_mul(comps.len());
            output(width, height, &comps, color, take(len).unwrap_or_default())
        }
    }
}

/// Decodes a JPEG file as libjpeg does by default, into `(width, height, components, samples)`:
/// with this decoder (baseline, extended sequential and progressive 8-bit Huffman streams), or
/// `jpeg-decoder` for the streams it does not read (arithmetic-coded, lossless, etc.).
pub(crate) fn decode_file(b: &[u8]) -> Result<Image> {
    decode(b, Color::Auto).or_else(|e| {
        if is_resource_refusal(&e) {
            return Err(e);
        }
        // Try our streaming progressive / multi-scan decoder before falling back to `jpeg-decoder`.
        let streaming = match decode_streaming_bytes(b, Color::Auto) {
            Ok(img) => return Ok(img),
            Err(err) if is_resource_refusal(&err) => return Err(err),
            Err(err) => err,
        };
        // When `jpeg-decoder` fails too, report both decoders' errors: the streaming decoder's is
        // usually the more specific one for corrupt progressive streams.
        decode_with_jpeg_decoder(b).map_err(|e| match e {
            DecodeError::InvalidData(m) => DecodeError::InvalidData(format!("{m} (streaming decoder: {streaming})")),
            other => other,
        })
    })
}

/// Decodes `b` with `jpeg-decoder`, for the streams this decoder does not read.
fn decode_with_jpeg_decoder(b: &[u8]) -> Result<Image> {
    let mut d = jpeg_decoder::Decoder::new(std::io::Cursor::new(b));
    d.read_info().map_err(|e| e.to_string())?;
    // `jpeg-decoder` allocates infallibly, about four bytes a sample (coefficients, planes,
    // the image): within this decoder's limit, and only once that much could be reserved.
    let info = d.info().ok_or("no JPEG header")?;
    let samples =
        crate::dataset::fallible::len(&[info.width as usize, info.height as usize, info.pixel_format.pixel_bytes()], "a JPEG image")
            .map_err(|e| DecodeError::Resource(e.to_string()))?;
    if samples > 1 << 31 {
        return Err(DecodeError::Resource(format!("JPEG image too large ({} x {})", info.width, info.height)));
    }
    drop(zeroed(&[samples, 4], "a JPEG image")?);
    // On terrio's thread pool: `jpeg-decoder` decodes large images with rayon (see `par`).
    let data = crate::par::install(|| d.decode()).map_err(|e| e.to_string())?;
    let info = d.info().ok_or("no JPEG header")?;
    let (width, height) = (info.width as usize, info.height as usize);
    let components = (data.len() / (width * height).max(1)).clamp(1, 4);
    Ok(Image { width, height, components, data })
}

/// GDAL 3.13.3's internal DCT-scaled JPEG overviews (`JPGDatasetCommon::InitInternalOverviews`):
/// `(scale_denom, overview_width, overview_height)` for `denom` in `[2, 4, 8]` while
/// `width / denom >= 128 || height / denom >= 128`.
///
/// EXIF thumbnail overview selection is out of scope: only DCT-scaled overviews are exposed,
/// matching GDAL 3.13.3 for JPEGs without a qualifying EXIF thumbnail.
pub(crate) fn gdal_overviews(width: usize, height: usize) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::with_capacity(3);
    for denom in [2usize, 4, 8] {
        if width / denom >= 128 || height / denom >= 128 {
            out.push((denom, width.div_ceil(denom), height.div_ceil(denom)));
        }
    }
    out
}
