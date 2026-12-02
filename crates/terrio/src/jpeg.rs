// SPDX-FileCopyrightText: Copyright (C) 1991-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Modification developed 2002-2018 by Guido Vollbeding.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, 2022, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2022, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 1991-1996, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1994-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1995-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB
// SPDX-FileCopyrightText: Copyright (C) 2010, 2015-2016, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2010, 2015-2016, 2019-2020, 2022-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015-2016, 2018-2022, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, Google, Inc.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, Google, Inc.
// SPDX-FileCopyrightText: Copyright (C) 2019-2020, Arm Limited.
// SPDX-FileCopyrightText: Copyright (C) 1991-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Modified 2002-2009 by Guido Vollbeding.
// SPDX-FileCopyrightText: Modified 2011 by Guido Vollbeding.
// SPDX-FileCopyrightText: Copyright (C) 2009-2011, 2016, 2019, 2022-2024, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2009, 2011-2012, 2014-2015, 2022, 2024-2025, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2013, Linaro Limited.
// SPDX-FileCopyrightText: Copyright (C) 1994-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1999, Ken Murchison.
// SPDX-FileCopyrightText: Copyright (C) 2016, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jidctint.c
//     src/jidctred.c
//     src/jdmaster.c
//     src/jdcoefct.c
//     src/jdphuff.c
//     src/jdsample.c
//     src/jdcolor.c
//     src/jdapimin.c

//! A baseline and progressive JPEG decoder that reproduces libjpeg's output, as GDAL decodes JPEG
//! with libjpeg(-turbo): the same integer IDCT (`jidctint.c`, the default "islow" method),
//! DCT-scaled 1/2, 1/4 and 1/8 IDCTs (`jidctred.c`, `jdmaster.c`), progressive block smoothing
//! (`jdcoefct.c`), "fancy" chroma upsampling (`jdsample.c`), and YCbCr to RGB conversion
//! (`jdcolor.c`), bit for bit.
//!
//! It reads 8-bit Huffman-coded sequential (baseline and extended) and progressive JPEG streams,
//! both whole and lazily by MCU row (with bounded O(width) working memory); arithmetic-coded,
//! lossless and 12-bit streams are left to other decoders.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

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

/// How the components of a three-component image are delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Color {
    /// As coded (libjpeg's `JCS_UNKNOWN` output, as libtiff asks for RGB TIFFs).
    Raw,
    /// Converted from YCbCr to RGB.
    Rgb,
    /// RGB, from YCbCr when the stream's markers and component identifiers say so, as libjpeg
    /// decides (`jdapimin.c`: a JFIF marker, an Adobe marker's transform, identifiers 1, 2, 3).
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

/// A frame component.
#[derive(Debug, Clone)]
struct Component {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
    /// Blocks across and down in the component's plane (whole MCUs).
    bw: usize,
    bh: usize,
    /// Samples across and down in the image (libjpeg's `downsampled_width`/`height`).
    w: usize,
    hgt: usize,
    /// Dequantized coefficients are not kept: blocks are transformed as they are decoded into
    /// this plane, `bw * 8` samples wide.
    plane: Vec<u8>,
}

/// A Huffman table, decoded with code length limits as in the JPEG specification (F.2.2.3).
#[derive(Debug, Clone)]
struct Huffman {
    /// The largest code of each length (index 1..=16), -1 when none.
    maxcode: [i32; 18],
    /// The index in `values` of each length's first code, minus that code.
    valptr: [i32; 17],
    values: Vec<u8>,
    /// Lookup of codes up to 8 bits: (length, value), length 0 when longer.
    fast: Vec<(u8, u8)>,
}

impl Huffman {
    fn new(counts: &[u8; 16], values: Vec<u8>) -> Result<Self> {
        let mut maxcode = [-1i32; 18];
        let mut valptr = [0i32; 17];
        let mut fast = vec![(0u8, 0u8); 256];
        let (mut code, mut k) = (0i32, 0usize);
        for len in 1..=16 {
            let n = counts[len - 1] as usize;
            valptr[len] = k as i32 - code;
            for _ in 0..n {
                // Each code must fit in `len` bits; more codes than that is a corrupt table.
                if code >= 1 << len {
                    return Err("invalid Huffman table".into());
                }
                if len <= 8 {
                    let shift = 8 - len;
                    let start = (code as usize) << shift;
                    for e in &mut fast[start..start + (1 << shift)] {
                        *e = (len as u8, *values.get(k).ok_or("Huffman table too short")?);
                    }
                }
                code += 1;
                k += 1;
            }
            if n > 0 {
                maxcode[len] = code - 1;
            }
            if code > 1 << len {
                return Err("invalid Huffman table".into());
            }
            code <<= 1;
        }
        maxcode[17] = i32::MAX;
        if k > values.len() {
            return Err("Huffman table too short".into());
        }
        Ok(Self { maxcode, valptr, values, fast })
    }
}

/// Reads entropy-coded bits, skipping stuffed zero bytes and stopping at markers.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u64,
    count: u32,
    /// A marker was reached: zero bits follow, as libjpeg supplies.
    marker: bool,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos, acc: 0, count: 0, marker: false }
    }

    fn fill(&mut self) {
        while self.count <= 56 {
            let mut byte = 0u8;
            if !self.marker {
                match self.data.get(self.pos) {
                    Some(0xff) => match self.data.get(self.pos + 1) {
                        Some(0x00) => {
                            byte = 0xff;
                            self.pos += 2;
                        }
                        _ => self.marker = true,
                    },
                    Some(&b) => {
                        byte = b;
                        self.pos += 1;
                    }
                    None => self.marker = true,
                }
            }
            self.acc |= (byte as u64) << (56 - self.count);
            self.count += 8;
        }
    }

    fn peek(&mut self, n: u32) -> u32 {
        if self.count < n {
            self.fill();
        }
        (self.acc >> (64 - n)) as u32
    }

    fn skip(&mut self, n: u32) {
        self.acc <<= n;
        self.count -= n;
    }

    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let v = self.peek(n);
        self.skip(n);
        v
    }

    fn decode(&mut self, t: &Huffman) -> Result<u8> {
        let (len, value) = t.fast[self.peek(8) as usize];
        if len > 0 {
            self.skip(len as u32);
            return Ok(value);
        }
        let code = self.peek(16) as i32;
        for len in 9..=16 {
            let c = code >> (16 - len);
            if c <= t.maxcode[len] {
                self.skip(len as u32);
                return t.values.get((t.valptr[len] + c) as usize).copied().ok_or_else(|| "invalid Huffman code".into());
            }
        }
        Err("invalid Huffman code".into())
    }

    /// A coefficient of `s` bits, sign-extended (F.2.2.1).
    fn receive_extend(&mut self, s: u8) -> i32 {
        if s == 0 {
            return 0;
        }
        let v = self.bits(s as u32) as i32;
        if v < 1 << (s - 1) { v - (1 << s) + 1 } else { v }
    }

    /// Moves past a restart marker, discarding the remaining bits.
    fn restart(&mut self) {
        self.acc = 0;
        self.count = 0;
        self.marker = false;
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xff && (0xd0..=0xd7).contains(&self.data[self.pos + 1]) {
                self.pos += 2;
                return;
            }
            self.pos += 1;
        }
    }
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
    let (width, height, comps, color) = decode_frame(data, color)?;
    output(width, height, &comps, color)
}

/// Decodes a JPEG stream's components, each in its plane, and how they are to be delivered.
fn decode_frame(data: &[u8], color: Color) -> Result<(usize, usize, Vec<Component>, Color)> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return Err("not a JPEG stream".into());
    }
    let mut pos = 2;
    let mut qt = [[0u16; 64]; 4];
    let mut qt_defined = [false; 4];
    let mut dc: [Option<Huffman>; 4] = Default::default();
    let mut ac: [Option<Huffman>; 4] = Default::default();
    let mut restart_interval = 0usize;
    let mut scan_count = 0usize;
    let mut frame: Option<(usize, usize, Vec<Component>)> = None;
    let (mut jfif, mut adobe) = (false, None::<u8>);
    loop {
        // The next marker.
        while pos < data.len() && data[pos] != 0xff {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xff {
            pos += 1;
        }
        let Some(&marker) = data.get(pos) else { break };
        pos += 1;
        if marker == 0xd9 {
            break;
        }
        if (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            continue;
        }
        let len = u16::from_be_bytes([*data.get(pos).ok_or("truncated JPEG")?, *data.get(pos + 1).ok_or("truncated JPEG")?]) as usize;
        let seg = data.get(pos + 2..pos + len).ok_or("truncated JPEG segment")?;
        pos += len;
        match marker {
            0xdb => {
                let mut s = seg;
                while !s.is_empty() {
                    let (pq, tq) = ((s[0] >> 4) as usize, (s[0] & 15) as usize);
                    let size = if pq == 0 { 64 } else { 128 };
                    let body = s.get(1..1 + size).ok_or("truncated quantization table")?;
                    let t = qt.get_mut(tq).ok_or("invalid quantization table")?;
                    for (k, z) in ZIGZAG.iter().enumerate() {
                        t[*z] = if pq == 0 { body[k] as u16 } else { u16::from_be_bytes([body[2 * k], body[2 * k + 1]]) };
                    }
                    qt_defined[tq] = true;
                    s = &s[1 + size..];
                }
            }
            0xc4 => {
                let mut s = seg;
                while s.len() >= 17 {
                    let (class, th) = (s[0] >> 4, (s[0] & 15) as usize);
                    let counts: [u8; 16] = s[1..17].try_into().unwrap_or_default();
                    let n: usize = counts.iter().map(|c| *c as usize).sum();
                    let values = s.get(17..17 + n).ok_or("truncated Huffman table")?.to_vec();
                    let t = Huffman::new(&counts, values)?;
                    let slot = if class == 0 { dc.get_mut(th) } else { ac.get_mut(th) };
                    *slot.ok_or("invalid Huffman table")? = Some(t);
                    s = &s[17 + n..];
                }
            }
            0xdd if seg.len() >= 2 => restart_interval = u16::from_be_bytes([seg[0], seg[1]]) as usize,
            0xe0 if seg.starts_with(b"JFIF\0") => jfif = true,
            0xee if seg.starts_with(b"Adobe") && seg.len() >= 12 => adobe = Some(seg[11]),
            0xc0 | 0xc1 => {
                if frame.is_some() {
                    return Err("multiple JPEG frame headers".into());
                }
                if seg.len() < 6 {
                    return Err("truncated frame header".into());
                }
                if seg[0] != 8 {
                    return Err(format!("{}-bit JPEG is not supported", seg[0]).into());
                }
                let height = u16::from_be_bytes([seg[1], seg[2]]) as usize;
                let width = u16::from_be_bytes([seg[3], seg[4]]) as usize;
                let n = seg[5] as usize;
                let mut comps = Vec::with_capacity(n);
                for i in 0..n {
                    let c = seg.get(6 + 3 * i..9 + 3 * i).ok_or("truncated frame header")?;
                    let (h, v) = ((c[1] >> 4) as usize, (c[1] & 15) as usize);
                    if !(1..=4).contains(&h) || !(1..=4).contains(&v) || c[2] > 3 {
                        return Err("invalid JPEG component".into());
                    }
                    comps.push(Component { id: c[0], h, v, tq: c[2] as usize, bw: 0, bh: 0, w: 0, hgt: 0, plane: Vec::new() });
                }
                if width == 0 || height == 0 || comps.is_empty() {
                    return Err("empty JPEG image".into());
                }
                if width.saturating_mul(height).saturating_mul(n) > 1 << 31 {
                    return Err(DecodeError::Resource(format!("JPEG image too large ({width} x {height} x {n})")));
                }
                let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
                let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
                let (mcux, mcuy) = (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax));
                for c in &mut comps {
                    c.bw = mcux * c.h;
                    c.bh = mcuy * c.v;
                    c.w = (width * c.h).div_ceil(hmax);
                    c.hgt = (height * c.v).div_ceil(vmax);
                    c.plane = zeroed(&[c.bw * 8, c.bh * 8], "a JPEG component")?;
                }
                frame = Some((width, height, comps));
            }
            0xc2 | 0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                return Err("progressive, lossless and arithmetic-coded JPEG are not supported".into());
            }
            0xda => {
                if scan_count >= MAX_SCANS {
                    return Err(DecodeError::Resource(format!("JPEG stream exceeds maximum of {MAX_SCANS} scans")));
                }
                scan_count += 1;
                let (width, height, comps) = frame.as_mut().ok_or("JPEG scan before its frame")?;
                let n = *seg.first().ok_or("truncated scan header")? as usize;
                if seg.len() < 1 + 2 * n {
                    return Err("truncated scan header".into());
                }
                let mut scan = Vec::with_capacity(n);
                for i in 0..n {
                    let (cs, t) = (seg[1 + 2 * i], seg[2 + 2 * i]);
                    let ci = comps.iter().position(|c| c.id == cs).ok_or("JPEG scan of an unknown component")?;
                    if scan.iter().any(|&(seen, _, _)| seen == ci) {
                        return Err("duplicate component selector in JPEG scan".into());
                    }
                    let (td, ta) = ((t >> 4) as usize, (t & 15) as usize);
                    if td > 3 || ta > 3 {
                        return Err("invalid JPEG Huffman table selector".into());
                    }
                    scan.push((ci, td, ta));
                }
                for &(ci, _, _) in &scan {
                    if !qt_defined[comps[ci].tq] {
                        return Err("missing JPEG quantization table".into());
                    }
                }
                pos = decode_scan(data, pos, comps, &scan, (*width, *height), &qt, &dc, &ac, restart_interval)?;
            }
            _ => {}
        }
    }
    let (width, height, comps) = frame.ok_or("no JPEG frame")?;
    let color = match color {
        Color::Auto => {
            let ids: Vec<u8> = comps.iter().map(|c| c.id).collect();
            let ycc = jfif || adobe.map_or(ids != b"RGB", |t| t != 0);
            if ycc { Color::Rgb } else { Color::Raw }
        }
        c => c,
    };
    Ok((width, height, comps, color))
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

/// Decodes the entropy-coded segment of a scan starting at `pos`; returns where it ends.
#[allow(clippy::too_many_arguments)]
fn decode_scan(
    data: &[u8],
    pos: usize,
    comps: &mut [Component],
    scan: &[(usize, usize, usize)],
    (width, height): (usize, usize),
    qt: &[[u16; 64]; 4],
    dc: &[Option<Huffman>; 4],
    ac: &[Option<Huffman>; 4],
    restart_interval: usize,
) -> Result<usize> {
    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
    let mut bits = Bits::new(data, pos);
    let mut pred = vec![0i32; comps.len()];
    let tables: Vec<(&Huffman, &Huffman)> = scan
        .iter()
        .map(|&(_, td, ta)| Ok((dc[td].as_ref().ok_or("missing DC table")?, ac[ta].as_ref().ok_or("missing AC table")?)))
        .collect::<Result<_>>()?;
    let mut block = [0i32; 64];
    let mut decode_block =
        |bits: &mut Bits, c: &mut Component, (dct, act): (&Huffman, &Huffman), pred: &mut i32, bx: usize, by: usize| -> Result<()> {
            block.fill(0);
            let s = bits.decode(dct)?;
            if s > 11 {
                return Err("invalid JPEG DC coefficient".into());
            }
            *pred = pred.wrapping_add(bits.receive_extend(s));
            block[0] = *pred;
            let mut k = 1;
            while k < 64 {
                let rs = bits.decode(act)?;
                let (r, s) = ((rs >> 4) as usize, rs & 15);
                if s == 0 {
                    if r != 15 {
                        break;
                    }
                    k += 16;
                    continue;
                }
                k += r;
                if k > 63 {
                    return Err("invalid JPEG coefficient".into());
                }
                block[ZIGZAG[k]] = bits.receive_extend(s);
                k += 1;
            }
            if bx < c.bw && by < c.bh {
                let stride = c.bw * 8;
                let at = by * 8 * stride + bx * 8;
                idct_islow(&block, &qt[c.tq], &mut c.plane[at..], stride);
            }
            Ok(())
        };
    let single = scan.len() == 1;
    let (units_x, units_y) = if single {
        let c = &comps[scan[0].0];
        // A non-interleaved scan codes the blocks the component's samples cover.
        ((width * c.h).div_ceil(hmax).div_ceil(8), (height * c.v).div_ceil(vmax).div_ceil(8))
    } else {
        (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax))
    };
    let mut done = 0usize;
    for uy in 0..units_y {
        for ux in 0..units_x {
            if restart_interval > 0 && done > 0 && done.is_multiple_of(restart_interval) {
                bits.restart();
                pred.fill(0);
            }
            for (si, &(ci, _, _)) in scan.iter().enumerate() {
                let c = &mut comps[ci];
                if single {
                    decode_block(&mut bits, c, tables[si], &mut pred[ci], ux, uy)?;
                } else {
                    for v in 0..c.v {
                        for h in 0..c.h {
                            decode_block(&mut bits, c, tables[si], &mut pred[ci], ux * c.h + h, uy * c.v + v)?;
                        }
                    }
                }
            }
            done += 1;
        }
    }
    // The end of the segment: the next marker.
    let mut end = bits.pos;
    while end + 1 < data.len() && !(data[end] == 0xff && data[end + 1] != 0 && !(0xd0..=0xd7).contains(&data[end + 1])) {
        end += 1;
    }
    Ok(end)
}

/// libjpeg's slow-but-accurate integer IDCT (`jpeg_idct_islow`), with its output range limiting.
fn idct_islow(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
    const CONST_BITS: i32 = 13;
    const PASS1_BITS: i32 = 2;
    const F_0_298631336: i64 = 2446;
    const F_0_390180644: i64 = 3196;
    const F_0_541196100: i64 = 4433;
    const F_0_765366865: i64 = 6270;
    const F_0_899976223: i64 = 7373;
    const F_1_175875602: i64 = 9633;
    const F_1_501321110: i64 = 12299;
    const F_1_847759065: i64 = 15137;
    const F_1_961570560: i64 = 16069;
    const F_2_053119869: i64 = 16819;
    const F_2_562915447: i64 = 20995;
    const F_3_072711026: i64 = 25172;
    let descale = |x: i64, n: i32| (x + (1i64 << (n - 1))) >> n;
    // The even and odd parts of a one-dimensional IDCT of `x` (0 to 7).
    let butterfly = |x: [i64; 8]| -> [i64; 8] {
        let (z2, z3) = (x[2], x[6]);
        let z1 = (z2 + z3) * F_0_541196100;
        let tmp2 = z1 + z3 * -F_1_847759065;
        let tmp3 = z1 + z2 * F_0_765366865;
        let tmp0 = (x[0] + x[4]) << CONST_BITS;
        let tmp1 = (x[0] - x[4]) << CONST_BITS;
        let (tmp10, tmp13, tmp11, tmp12) = (tmp0 + tmp3, tmp0 - tmp3, tmp1 + tmp2, tmp1 - tmp2);
        let (mut t0, mut t1, mut t2, mut t3) = (x[7], x[5], x[3], x[1]);
        let (z1, z2, z3, z4) = (t0 + t3, t1 + t2, t0 + t2, t1 + t3);
        let z5 = (z3 + z4) * F_1_175875602;
        t0 *= F_0_298631336;
        t1 *= F_2_053119869;
        t2 *= F_3_072711026;
        t3 *= F_1_501321110;
        let (z1, z2) = (z1 * -F_0_899976223, z2 * -F_2_562915447);
        let (z3, z4) = (z3 * -F_1_961570560 + z5, z4 * -F_0_390180644 + z5);
        t0 += z1 + z3;
        t1 += z2 + z4;
        t2 += z2 + z3;
        t3 += z1 + z4;
        [tmp10 + t3, tmp11 + t2, tmp12 + t1, tmp13 + t0, tmp13 - t0, tmp12 - t1, tmp11 - t2, tmp10 - t3]
    };
    let mut ws = [0i64; 64];
    for col in 0..8 {
        let x: [i64; 8] = std::array::from_fn(|r| coef[r * 8 + col] as i64 * q[r * 8 + col] as i64);
        // A column without AC terms, as libjpeg shortcuts it: the butterfly gives its DC term
        // times 2^PASS1_BITS on every row.
        if x[1..].iter().all(|v| *v == 0) {
            let dc = (x[0] << PASS1_BITS) as i32 as i64;
            for r in 0..8 {
                ws[r * 8 + col] = dc;
            }
            continue;
        }
        let y = butterfly(x);
        for r in 0..8 {
            ws[r * 8 + col] = descale(y[r], CONST_BITS - PASS1_BITS) as i32 as i64;
        }
    }
    for row in 0..8 {
        let x: [i64; 8] = std::array::from_fn(|c| ws[row * 8 + c]);
        let o = &mut out[row * stride..row * stride + 8];
        // A row without AC terms: one value, as the butterfly gives it.
        if x[1..].iter().all(|v| *v == 0) {
            o.fill(range_limit(descale(x[0], PASS1_BITS + 3) as i32));
            continue;
        }
        let y = butterfly(x);
        for c in 0..8 {
            o[c] = range_limit(descale(y[c], CONST_BITS + PASS1_BITS + 3) as i32);
        }
    }
}

/// libjpeg's post-IDCT range limiting: the sample centred on 128 and clamped, its value taken
/// modulo 1024 first, as the lookup table is indexed. Written as arithmetic and a select rather
/// than a branch on the sample's range, so that it can compile to conditional moves: samples fall
/// on either side of 0, so a branch on the sign would be mispredicted about half the time.
fn range_limit(v: i32) -> u8 {
    // Centred, modulo 1024: 0 to 255 are samples, 256 to 639 too bright, 640 to 1023 too dark.
    let i = v.wrapping_add(128) & 1023;
    if i >= 640 { 0 } else { i.min(255) as u8 }
}

/// Upsamples the components to the image size (libjpeg's fancy upsampling) and converts colours,
/// row by row, into the interleaved image.
fn output(width: usize, height: usize, comps: &[Component], color: Color) -> Result<Image> {
    use crate::dataset::fallible;
    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
    let n = comps.len();
    let resource = |e: std::io::Error| DecodeError::Resource(e.to_string());
    let len = fallible::len(&[width, height, n], "a JPEG image").map_err(resource)?;
    let mut data = Vec::new();
    fallible::reserve(&mut data, len, "a JPEG image").map_err(resource)?;
    // A row of each component at the image's width, when it is not one of its plane's rows.
    let mut bufs: Vec<Vec<u8>> = comps.iter().map(|_| zeroed(&[width], "a JPEG component")).collect::<Result<_>>()?;
    let mut scratch = Vec::new();
    for y in 0..height {
        let rows: Vec<&[u8]> = comps
            .iter()
            .zip(&mut bufs)
            .map(|(c, buf)| upsample_row(c, hmax / c.h.max(1), vmax / c.v.max(1), y, buf, &mut scratch))
            .collect();
        let start = data.len();
        data.resize(start + width * n, 0);
        let out = &mut data[start..];
        match rows[..] {
            [grey] => out.copy_from_slice(grey),
            [a, b, c] if color == Color::Rgb => {
                for (px, ((&y, &cb), &cr)) in out.as_chunks_mut::<3>().0.iter_mut().zip(a.iter().zip(b).zip(c)) {
                    *px = ycc(y, cb, cr);
                }
            }
            _ => {
                for (k, row) in rows.iter().enumerate() {
                    for (o, v) in out[k..].iter_mut().step_by(n).zip(row.iter()) {
                        *o = *v;
                    }
                }
            }
        }
    }
    Ok(Image { width, height, components: n, data })
}

/// Row `y` of a component at the image's width, `buf.len()` samples: one of its plane's rows, or
/// that row upsampled by `hs` x `vs` into `buf` as libjpeg does by default (`jdsample.c`: triangle
/// filters for 2x1, 2x2 and 1x2, replication otherwise), its edge rows repeated beyond the image.
/// Samples past the component's (rows past its last, when `vs` does not divide the image's
/// sampling, or columns past `hs` times its width) are 0.
fn upsample_row<'a>(c: &'a Component, hs: usize, vs: usize, y: usize, buf: &'a mut [u8], scratch: &mut Vec<u8>) -> &'a [u8] {
    let width = buf.len();
    let stride = c.bw * 8;
    let (w, h) = (c.w, c.hgt);
    let r = y / vs;
    if r >= h {
        buf.fill(0);
        return buf;
    }
    // A row of the component, its index clamped to the rows it holds.
    let row = |r: isize| -> &[u8] {
        let r = r.clamp(0, h as isize - 1) as usize;
        &c.plane[r * stride..r * stride + w]
    };
    if (hs, vs) == (1, 1) && w >= width {
        return &row(r as isize)[..width];
    }
    // The row upsampled, `w * hs` samples: straight into `buf` when it takes them all.
    let full = w * hs;
    let n = width.min(full);
    buf[n..].fill(0);
    let o: &mut [u8] = if n == full {
        &mut buf[..n]
    } else {
        scratch.clear();
        scratch.resize(full, 0);
        scratch
    };
    let fancy = w > 2;
    match (hs, vs) {
        (1, 1) => o.copy_from_slice(row(r as isize)),
        (2, 1) if fancy => {
            let i = row(r as isize);
            o[0] = i[0];
            o[1] = ((i[0] as u32 * 3 + i[1] as u32 + 2) >> 2) as u8;
            // Pairs 1 to w - 2, from each sample and its neighbours: iterated, without bounds checks.
            let neighbours = i.iter().zip(&i[1..]).zip(&i[2..]);
            for (o, ((&a, &b), &c)) in o[2..2 * w - 2].as_chunks_mut::<2>().0.iter_mut().zip(neighbours) {
                let v = b as u32 * 3;
                *o = [((v + a as u32 + 1) >> 2) as u8, ((v + c as u32 + 2) >> 2) as u8];
            }
            o[2 * w - 2] = ((i[w - 1] as u32 * 3 + i[w - 2] as u32 + 1) >> 2) as u8;
            o[2 * w - 1] = i[w - 1];
        }
        (2, 2) if fancy => {
            let i0 = row(r as isize);
            let i1 = row(if y.is_multiple_of(2) { r as isize - 1 } else { r as isize + 1 });
            let sum = |x: usize| i0[x] as u32 * 3 + i1[x] as u32;
            let first = sum(0);
            let (mut last, mut this) = (first, sum(1));
            o[0] = ((first * 4 + 8) >> 4) as u8;
            o[1] = ((first * 3 + this + 7) >> 4) as u8;
            // Pairs 1 to w - 2, each from the column sums before, at and after it.
            for (o, (&a, &b)) in o[2..2 * w - 2].as_chunks_mut::<2>().0.iter_mut().zip(i0[2..].iter().zip(&i1[2..])) {
                let next = a as u32 * 3 + b as u32;
                *o = [((this * 3 + last + 8) >> 4) as u8, ((this * 3 + next + 7) >> 4) as u8];
                (last, this) = (this, next);
            }
            o[2 * w - 2] = ((this * 3 + last + 8) >> 4) as u8;
            o[2 * w - 1] = ((this * 4 + 7) >> 4) as u8;
        }
        (1, 2) => {
            let i0 = row(r as isize);
            let (i1, bias) = if y.is_multiple_of(2) { (row(r as isize - 1), 1) } else { (row(r as isize + 1), 2) };
            for (o, (a, b)) in o.iter_mut().zip(i0.iter().zip(i1)) {
                *o = ((*a as u32 * 3 + *b as u32 + bias) >> 2) as u8;
            }
        }
        _ => {
            // Replication.
            for (o, v) in o.chunks_exact_mut(hs).zip(row(r as isize)) {
                o.fill(*v);
            }
        }
    }
    if n < full {
        buf[..n].copy_from_slice(&scratch[..n]);
    }
    buf
}

/// A YCbCr sample converted to RGB, with libjpeg's fixed-point tables (`jdcolor.c`).
#[inline]
fn ycc(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = y as i32;
    let (cb, cr) = (cb as usize, cr as usize);
    let r = y + YCC.cr_r[cr];
    let g = y + ((YCC.cb_g[cb] + YCC.cr_g[cr]) >> 16);
    let b = y + YCC.cb_b[cb];
    [r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8]
}

/// `jdcolor.c`'s tables, by Cb or Cr sample: the red and blue offsets, and the green one's two
/// terms, `ONE_HALF` included, before their sum is descaled.
struct YccTables {
    cr_r: [i32; 256],
    cb_b: [i32; 256],
    cr_g: [i32; 256],
    cb_g: [i32; 256],
}

static YCC: YccTables = {
    const SCALEBITS: i32 = 16;
    const ONE_HALF: i32 = 1 << (SCALEBITS - 1);
    const fn fix(x: f64) -> i32 {
        (x * (1i64 << SCALEBITS) as f64 + 0.5) as i32
    }
    let mut t = YccTables { cr_r: [0; 256], cb_b: [0; 256], cr_g: [0; 256], cb_g: [0; 256] };
    let mut i = 0;
    while i < 256 {
        let x = i as i32 - 128;
        t.cr_r[i] = (fix(1.40200) * x + ONE_HALF) >> SCALEBITS;
        t.cb_b[i] = (fix(1.77200) * x + ONE_HALF) >> SCALEBITS;
        t.cr_g[i] = -fix(0.71414) * x;
        t.cb_g[i] = -fix(0.34414) * x + ONE_HALF;
        i += 1;
    }
    t
};

/// libjpeg's reduced 4x4 integer IDCT (`jpeg_idct_4x4` in `jidctred.c`).
fn idct_4x4(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
    const CONST_BITS: i32 = 13;
    const PASS1_BITS: i32 = 2;
    const F_0_211164243: i64 = 1730;
    const F_0_509795579: i64 = 4176;
    const F_0_601344887: i64 = 4926;
    const F_0_765366865: i64 = 6270;
    const F_0_899976223: i64 = 7373;
    const F_1_061594337: i64 = 8697;
    const F_1_451774981: i64 = 11893;
    const F_1_847759065: i64 = 15137;
    const F_2_172734803: i64 = 17799;
    const F_2_562915447: i64 = 20995;
    let descale = |x: i64, n: i32| (x + (1i64 << (n - 1))) >> n;

    let mut ws = [0i64; 32]; // 4 rows x 8 cols (col 4 unused in row pass)
    for col in [0usize, 1, 2, 3, 5, 6, 7] {
        let x0 = coef[col] as i64 * q[col] as i64;
        let x1 = coef[8 + col] as i64 * q[8 + col] as i64;
        let x2 = coef[16 + col] as i64 * q[16 + col] as i64;
        let x3 = coef[24 + col] as i64 * q[24 + col] as i64;
        let x5 = coef[40 + col] as i64 * q[40 + col] as i64;
        let x6 = coef[48 + col] as i64 * q[48 + col] as i64;
        let x7 = coef[56 + col] as i64 * q[56 + col] as i64;
        if (x1 | x2 | x3 | x5 | x6 | x7) == 0 {
            let dc = (x0 << PASS1_BITS) as i32 as i64;
            ws[col] = dc;
            ws[8 + col] = dc;
            ws[16 + col] = dc;
            ws[24 + col] = dc;
            continue;
        }
        let tmp0 = x0 << (CONST_BITS + 1);
        let tmp2 = x2 * F_1_847759065 + x6 * -F_0_765366865;
        let tmp10 = tmp0 + tmp2;
        let tmp12 = tmp0 - tmp2;
        let odd0 = x7 * -F_0_211164243 + x5 * F_1_451774981 + x3 * -F_2_172734803 + x1 * F_1_061594337;
        let odd2 = x7 * -F_0_509795579 + x5 * -F_0_601344887 + x3 * F_0_899976223 + x1 * F_2_562915447;
        ws[col] = descale(tmp10 + odd2, CONST_BITS - PASS1_BITS + 1) as i32 as i64;
        ws[24 + col] = descale(tmp10 - odd2, CONST_BITS - PASS1_BITS + 1) as i32 as i64;
        ws[8 + col] = descale(tmp12 + odd0, CONST_BITS - PASS1_BITS + 1) as i32 as i64;
        ws[16 + col] = descale(tmp12 - odd0, CONST_BITS - PASS1_BITS + 1) as i32 as i64;
    }
    for row in 0..4 {
        let base = row * 8;
        let x0 = ws[base];
        let x1 = ws[base + 1];
        let x2 = ws[base + 2];
        let x3 = ws[base + 3];
        let x5 = ws[base + 5];
        let x6 = ws[base + 6];
        let x7 = ws[base + 7];
        let o = &mut out[row * stride..row * stride + 4];
        if (x1 | x2 | x3 | x5 | x6 | x7) == 0 {
            o.fill(range_limit(descale(x0, PASS1_BITS + 3) as i32));
            continue;
        }
        let tmp0 = x0 << (CONST_BITS + 1);
        let tmp2 = x2 * F_1_847759065 + x6 * -F_0_765366865;
        let tmp10 = tmp0 + tmp2;
        let tmp12 = tmp0 - tmp2;
        let odd0 = x7 * -F_0_211164243 + x5 * F_1_451774981 + x3 * -F_2_172734803 + x1 * F_1_061594337;
        let odd2 = x7 * -F_0_509795579 + x5 * -F_0_601344887 + x3 * F_0_899976223 + x1 * F_2_562915447;
        o[0] = range_limit(descale(tmp10 + odd2, CONST_BITS + PASS1_BITS + 3 + 1) as i32);
        o[3] = range_limit(descale(tmp10 - odd2, CONST_BITS + PASS1_BITS + 3 + 1) as i32);
        o[1] = range_limit(descale(tmp12 + odd0, CONST_BITS + PASS1_BITS + 3 + 1) as i32);
        o[2] = range_limit(descale(tmp12 - odd0, CONST_BITS + PASS1_BITS + 3 + 1) as i32);
    }
}

/// libjpeg's reduced 2x2 integer IDCT (`jpeg_idct_2x2` in `jidctred.c`).
fn idct_2x2(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
    const CONST_BITS: i32 = 13;
    const PASS1_BITS: i32 = 2;
    const F_0_720959822: i64 = 5906;
    const F_0_850430095: i64 = 6967;
    const F_1_272758580: i64 = 10426;
    const F_3_624509785: i64 = 29692;
    let descale = |x: i64, n: i32| (x + (1i64 << (n - 1))) >> n;

    let mut ws = [0i64; 16]; // 2 rows x 8 cols (cols 2, 4, 6 unused in row pass)
    for col in [0usize, 1, 3, 5, 7] {
        let x0 = coef[col] as i64 * q[col] as i64;
        let x1 = coef[8 + col] as i64 * q[8 + col] as i64;
        let x3 = coef[24 + col] as i64 * q[24 + col] as i64;
        let x5 = coef[40 + col] as i64 * q[40 + col] as i64;
        let x7 = coef[56 + col] as i64 * q[56 + col] as i64;
        if (x1 | x3 | x5 | x7) == 0 {
            let dc = (x0 << PASS1_BITS) as i32 as i64;
            ws[col] = dc;
            ws[8 + col] = dc;
            continue;
        }
        let tmp10 = x0 << (CONST_BITS + 2);
        let tmp0 = x7 * -F_0_720959822 + x5 * F_0_850430095 + x3 * -F_1_272758580 + x1 * F_3_624509785;
        ws[col] = descale(tmp10 + tmp0, CONST_BITS - PASS1_BITS + 2) as i32 as i64;
        ws[8 + col] = descale(tmp10 - tmp0, CONST_BITS - PASS1_BITS + 2) as i32 as i64;
    }
    for row in 0..2 {
        let base = row * 8;
        let x0 = ws[base];
        let x1 = ws[base + 1];
        let x3 = ws[base + 3];
        let x5 = ws[base + 5];
        let x7 = ws[base + 7];
        let o = &mut out[row * stride..row * stride + 2];
        if (x1 | x3 | x5 | x7) == 0 {
            o.fill(range_limit(descale(x0, PASS1_BITS + 3) as i32));
            continue;
        }
        let tmp10 = x0 << (CONST_BITS + 2);
        let tmp0 = x7 * -F_0_720959822 + x5 * F_0_850430095 + x3 * -F_1_272758580 + x1 * F_3_624509785;
        o[0] = range_limit(descale(tmp10 + tmp0, CONST_BITS + PASS1_BITS + 3 + 2) as i32);
        o[1] = range_limit(descale(tmp10 - tmp0, CONST_BITS + PASS1_BITS + 3 + 2) as i32);
    }
}

/// libjpeg's reduced 1x1 DC-only integer IDCT (`jpeg_idct_1x1` in `jidctred.c`).
fn idct_1x1(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8]) {
    let dc = (coef[0] as i64 * q[0] as i64 + 4) >> 3;
    out[0] = range_limit(dc as i32);
}

fn idct_scaled(dct: usize, coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
    match dct {
        8 => idct_islow(coef, q, out, stride),
        4 => idct_4x4(coef, q, out, stride),
        2 => idct_2x2(coef, q, out, stride),
        1 => idct_1x1(coef, q, out),
        _ => unreachable!("DCT size is 1, 2, 4, or 8"),
    }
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

/// Backing store for a lazy JPEG reader: an open file cursor bound at open time or shared
/// in-memory bytes.
#[derive(Clone)]
pub(crate) enum JpegSource {
    File(crate::geotiff::FileCursor),
    Bytes(Arc<Vec<u8>>),
}

impl JpegSource {
    fn open(&self) -> Result<SourceHandle<'static>> {
        match self {
            Self::File(cursor) => Ok(SourceHandle::File(cursor.clone())),
            Self::Bytes(b) => Ok(SourceHandle::Bytes(Arc::clone(b))),
        }
    }
}

enum SourceHandle<'a> {
    File(crate::geotiff::FileCursor),
    Bytes(Arc<Vec<u8>>),
    Slice(&'a [u8]),
}

fn read_slice_at(b: &[u8], offset: u64, dst: &mut [u8]) -> usize {
    let start = (offset as usize).min(b.len());
    let avail = b.len() - start;
    let n = dst.len().min(avail);
    dst[..n].copy_from_slice(&b[start..start + n]);
    n
}

/// Reads from `reader` into `dst` until `dst` is full or EOF is reached, retrying `Interrupted`.
fn read_all_or_eof(reader: &mut impl Read, dst: &mut [u8]) -> std::io::Result<usize> {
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
    fn read_at(&mut self, offset: u64, dst: &mut [u8]) -> Result<usize> {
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
struct MarkerScanner<'a, 's> {
    handle: &'a mut SourceHandle<'s>,
    file_pos: u64,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
}

impl<'a, 's> MarkerScanner<'a, 's> {
    fn new(handle: &'a mut SourceHandle<'s>, start_offset: u64, cap: usize) -> Self {
        Self { handle, file_pos: start_offset, buf: vec![0u8; cap], pos: 0, len: 0 }
    }

    fn offset(&self) -> u64 {
        self.file_pos - (self.len - self.pos) as u64
    }

    fn refill(&mut self) -> Result<bool> {
        let n = self.handle.read_at(self.file_pos, &mut self.buf)?;
        self.file_pos += n as u64;
        self.pos = 0;
        self.len = n;
        Ok(n > 0)
    }

    fn next_byte(&mut self) -> Result<Option<u8>> {
        if self.pos >= self.len && !self.refill()? {
            return Ok(None);
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(Some(b))
    }

    fn read_exact_vec(&mut self, count: usize) -> Result<Vec<u8>> {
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

    fn skip_bytes(&mut self, mut count: u64) -> Result<()> {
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
    fn next_marker(&mut self) -> Result<Option<u8>> {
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
    fn skip_entropy_to_marker(&mut self) -> Result<Option<u8>> {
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

/// Streaming entropy bit reader backed by a [`SourceHandle`] with a bounded buffer.
struct StreamBits {
    file_pos: u64,
    buf: Vec<u8>,
    buf_pos: usize,
    buf_len: usize,
    acc: u64,
    count: u32,
    marker: bool,
}

impl StreamBits {
    fn new(start_offset: u64, buf_cap: usize) -> Result<Self> {
        let buf = zeroed(&[buf_cap.max(64)], "a JPEG scan buffer")?;
        Ok(Self { file_pos: start_offset, buf, buf_pos: 0, buf_len: 0, acc: 0, count: 0, marker: false })
    }

    fn reset(&mut self, start_offset: u64) {
        self.file_pos = start_offset;
        self.buf_pos = 0;
        self.buf_len = 0;
        self.acc = 0;
        self.count = 0;
        self.marker = false;
    }

    fn ensure_two(&mut self, handle: &mut SourceHandle<'_>) -> Result<()> {
        let avail = self.buf_len - self.buf_pos;
        if avail >= 2 {
            return Ok(());
        }
        if avail == 1 {
            self.buf[0] = self.buf[self.buf_pos];
        }
        self.buf_pos = 0;
        self.buf_len = avail;
        let n = handle.read_at(self.file_pos, &mut self.buf[avail..])?;
        self.file_pos += n as u64;
        self.buf_len += n;
        Ok(())
    }

    fn fill(&mut self, handle: &mut SourceHandle<'_>) -> Result<()> {
        while self.count <= 56 {
            let mut byte = 0u8;
            if !self.marker {
                if self.buf_pos + 1 >= self.buf_len {
                    self.ensure_two(handle)?;
                }
                if self.buf_pos >= self.buf_len {
                    self.marker = true;
                } else {
                    let b = self.buf[self.buf_pos];
                    if b == 0xff {
                        if self.buf_pos + 1 < self.buf_len && self.buf[self.buf_pos + 1] == 0x00 {
                            byte = 0xff;
                            self.buf_pos += 2;
                        } else {
                            self.marker = true;
                        }
                    } else {
                        byte = b;
                        self.buf_pos += 1;
                    }
                }
            }
            self.acc |= (byte as u64) << (56 - self.count);
            self.count += 8;
        }
        Ok(())
    }

    #[inline]
    fn peek(&mut self, handle: &mut SourceHandle<'_>, n: u32) -> Result<u32> {
        if self.count < n {
            self.fill(handle)?;
        }
        Ok((self.acc >> (64 - n)) as u32)
    }

    #[inline]
    fn skip(&mut self, n: u32) {
        self.acc <<= n;
        self.count -= n;
    }

    #[inline]
    fn bits(&mut self, handle: &mut SourceHandle<'_>, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.peek(handle, n)?;
        self.skip(n);
        Ok(v)
    }

    fn decode(&mut self, handle: &mut SourceHandle<'_>, t: &Huffman) -> Result<u8> {
        let (len, value) = t.fast[self.peek(handle, 8)? as usize];
        if len > 0 {
            self.skip(len as u32);
            return Ok(value);
        }
        let code = self.peek(handle, 16)? as i32;
        for len in 9..=16 {
            let c = code >> (16 - len);
            if c <= t.maxcode[len] {
                self.skip(len as u32);
                return t.values.get((t.valptr[len] + c) as usize).copied().ok_or_else(|| "invalid Huffman code".into());
            }
        }
        Err("invalid Huffman code".into())
    }

    #[inline]
    fn receive_extend(&mut self, handle: &mut SourceHandle<'_>, s: u8) -> Result<i32> {
        if s == 0 {
            return Ok(0);
        }
        let v = self.bits(handle, s as u32)? as i32;
        Ok(if v < 1 << (s - 1) { v - (1 << s) + 1 } else { v })
    }

    /// Advances past the next restart marker (`0xFF 0xD0..=0xD7`), discarding buffered bits.
    fn restart(&mut self, handle: &mut SourceHandle<'_>) -> Result<()> {
        self.acc = 0;
        self.count = 0;
        self.marker = false;
        loop {
            if self.buf_pos + 1 >= self.buf_len {
                self.ensure_two(handle)?;
            }
            if self.buf_pos >= self.buf_len {
                return Ok(());
            }
            if self.buf[self.buf_pos] == 0xff {
                self.buf_pos += 1;
                loop {
                    if self.buf_pos >= self.buf_len {
                        self.ensure_two(handle)?;
                        if self.buf_pos >= self.buf_len {
                            return Ok(());
                        }
                    }
                    let m = self.buf[self.buf_pos];
                    self.buf_pos += 1;
                    if m != 0xff {
                        if (0xd0..=0xd7).contains(&m) {
                            return Ok(());
                        }
                        break;
                    }
                }
            } else {
                self.buf_pos += 1;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct CompMeta {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
}

#[derive(Debug, Clone)]
struct ScanMeta {
    data_offset: u64,
    comps: Vec<(usize, usize, usize)>,
    ss: usize,
    se: usize,
    ah: u8,
    al: u8,
    dc: [Option<Arc<Huffman>>; 4],
    ac: [Option<Arc<Huffman>>; 4],
    restart_interval: usize,
    units_x: usize,
    units_y: usize,
}

/// Parsed JPEG frame metadata and initial tables, read without decoding any pixel data.
#[derive(Debug, Clone)]
pub(crate) struct JpegHeader {
    pub width: usize,
    pub height: usize,
    pub components: usize,
    pub progressive: bool,
    comps: Vec<CompMeta>,
    hmax: usize,
    vmax: usize,
    mcux: usize,
    mcuy: usize,
    color: Color,
    qt: [Option<[u16; 64]>; 4],
    init_dc: [Option<Arc<Huffman>>; 4],
    init_ac: [Option<Arc<Huffman>>; 4],
    init_restart_interval: usize,
    first_scan: Option<ScanMeta>,
}

fn parse_dqt(seg: &[u8], qt: &mut [Option<[u16; 64]>; 4]) -> Result<()> {
    let mut s = seg;
    while !s.is_empty() {
        let (pq, tq) = ((s[0] >> 4) as usize, (s[0] & 15) as usize);
        let size = if pq == 0 { 64 } else { 128 };
        let body = s.get(1..1 + size).ok_or("truncated quantization table")?;
        let slot = qt.get_mut(tq).ok_or("invalid quantization table")?;
        let mut t = [0u16; 64];
        for (k, z) in ZIGZAG.iter().enumerate() {
            t[*z] = if pq == 0 { body[k] as u16 } else { u16::from_be_bytes([body[2 * k], body[2 * k + 1]]) };
        }
        *slot = Some(t);
        s = &s[1 + size..];
    }
    Ok(())
}

fn parse_dht(seg: &[u8], dc: &mut [Option<Arc<Huffman>>; 4], ac: &mut [Option<Arc<Huffman>>; 4]) -> Result<()> {
    let mut s = seg;
    while s.len() >= 17 {
        let (class, th) = (s[0] >> 4, (s[0] & 15) as usize);
        let counts: [u8; 16] = s[1..17].try_into().unwrap_or_default();
        let n: usize = counts.iter().map(|c| *c as usize).sum();
        let values = s.get(17..17 + n).ok_or("truncated Huffman table")?.to_vec();
        let t = Arc::new(Huffman::new(&counts, values)?);
        let slot = if class == 0 { dc.get_mut(th) } else { ac.get_mut(th) };
        *slot.ok_or("invalid Huffman table")? = Some(t);
        s = &s[17 + n..];
    }
    Ok(())
}

/// Indexed scans paired with each frame component's latched quantization table (saved on the
/// first scan where that component appears, matching libjpeg-turbo's `latch_quant_tables`).
type ScanIndex = (Vec<ScanMeta>, Vec<[u16; 64]>);

#[allow(clippy::too_many_arguments)]
fn parse_sos(
    seg: &[u8],
    data_offset: u64,
    width: usize,
    height: usize,
    comps: &[CompMeta],
    hmax: usize,
    vmax: usize,
    progressive: bool,
    dc: &[Option<Arc<Huffman>>; 4],
    ac: &[Option<Arc<Huffman>>; 4],
    restart_interval: usize,
) -> Result<ScanMeta> {
    let n = *seg.first().ok_or("truncated scan header")? as usize;
    if n == 0 || seg.len() < 1 + 2 * n + 3 {
        return Err("truncated scan header".into());
    }
    let mut scan_comps = Vec::with_capacity(n);
    for i in 0..n {
        let (cs, t) = (seg[1 + 2 * i], seg[2 + 2 * i]);
        let ci = comps.iter().position(|c| c.id == cs).ok_or("JPEG scan of an unknown component")?;
        if scan_comps.iter().any(|&(seen, _, _)| seen == ci) {
            return Err("duplicate component selector in JPEG scan".into());
        }
        let (td, ta) = ((t >> 4) as usize, (t & 15) as usize);
        if td > 3 || ta > 3 {
            return Err("invalid JPEG Huffman table selector".into());
        }
        scan_comps.push((ci, td, ta));
    }
    let tail = &seg[1 + 2 * n..];
    let ss = tail[0] as usize;
    let se = tail[1] as usize;
    let ah = tail[2] >> 4;
    let al = tail[2] & 15;
    if ss > 63 || se > 63 || se < ss || ah > 13 || al > 13 {
        return Err("invalid JPEG scan spectral selection".into());
    }
    if progressive && ss > 0 && n != 1 {
        return Err("progressive JPEG AC scan must contain one component".into());
    }
    if progressive && ss == 0 && se != 0 {
        return Err("progressive JPEG DC scan must have Se == 0".into());
    }
    let (units_x, units_y) = if n == 1 {
        let c = &comps[scan_comps[0].0];
        ((width * c.h).div_ceil(hmax).div_ceil(8), (height * c.v).div_ceil(vmax).div_ceil(8))
    } else {
        (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax))
    };
    Ok(ScanMeta { data_offset, comps: scan_comps, ss, se, ah, al, dc: dc.clone(), ac: ac.clone(), restart_interval, units_x, units_y })
}

impl JpegHeader {
    /// Parses JPEG headers from `source` up to the first `SOS` marker without decoding pixels.
    pub(crate) fn parse(source: &JpegSource, color: Color) -> Result<Self> {
        let mut handle = source.open()?;
        Self::parse_handle(&mut handle, color)
    }

    fn parse_handle(handle: &mut SourceHandle<'_>, color: Color) -> Result<Self> {
        let mut soi = [0u8; 2];
        if handle.read_at(0, &mut soi)? < 2 || soi != [0xff, 0xd8] {
            return Err("not a JPEG stream".into());
        }
        let mut scanner = MarkerScanner::new(handle, 2, 8192);
        let mut qt: [Option<[u16; 64]>; 4] = [None; 4];
        let mut dc: [Option<Arc<Huffman>>; 4] = Default::default();
        let mut ac: [Option<Arc<Huffman>>; 4] = Default::default();
        let mut restart_interval = 0usize;
        let mut frame: Option<(usize, usize, bool, Vec<CompMeta>)> = None;
        let (mut jfif, mut adobe) = (false, None::<u8>);

        let mut first_scan = None;
        loop {
            let Some(marker) = scanner.next_marker()? else {
                if frame.is_some() {
                    break;
                }
                return Err("truncated JPEG before scan".into());
            };
            if marker == 0xd9 {
                if frame.is_some() {
                    break;
                }
                return Err("no JPEG frame".into());
            }
            if (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
                continue;
            }
            let len_bytes = scanner.read_exact_vec(2)?;
            let len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
            if len < 2 {
                return Err("invalid JPEG segment length".into());
            }
            let payload_len = len - 2;
            match marker {
                0xdb => {
                    let seg = scanner.read_exact_vec(payload_len)?;
                    parse_dqt(&seg, &mut qt)?;
                }
                0xc4 => {
                    let seg = scanner.read_exact_vec(payload_len)?;
                    parse_dht(&seg, &mut dc, &mut ac)?;
                }
                0xdd => {
                    let seg = scanner.read_exact_vec(payload_len)?;
                    if seg.len() >= 2 {
                        restart_interval = u16::from_be_bytes([seg[0], seg[1]]) as usize;
                    }
                }
                0xe0 => {
                    let seg = scanner.read_exact_vec(payload_len)?;
                    if seg.starts_with(b"JFIF\0") {
                        jfif = true;
                    }
                }
                0xee => {
                    let seg = scanner.read_exact_vec(payload_len)?;
                    if seg.starts_with(b"Adobe") && seg.len() >= 12 {
                        adobe = Some(seg[11]);
                    }
                }
                0xc0..=0xc2 => {
                    if frame.is_some() {
                        return Err("multiple JPEG frame headers".into());
                    }
                    let seg = scanner.read_exact_vec(payload_len)?;
                    if seg.len() < 6 {
                        return Err("truncated frame header".into());
                    }
                    if seg[0] != 8 {
                        return Err(DecodeError::Unsupported(format!("{}-bit JPEG is not supported", seg[0])));
                    }
                    let height = u16::from_be_bytes([seg[1], seg[2]]) as usize;
                    let width = u16::from_be_bytes([seg[3], seg[4]]) as usize;
                    let n = seg[5] as usize;
                    let mut comps = Vec::with_capacity(n);
                    for i in 0..n {
                        let c = seg.get(6 + 3 * i..9 + 3 * i).ok_or("truncated frame header")?;
                        let (h, v) = ((c[1] >> 4) as usize, (c[1] & 15) as usize);
                        if !(1..=4).contains(&h) || !(1..=4).contains(&v) || c[2] > 3 {
                            return Err("invalid JPEG component".into());
                        }
                        comps.push(CompMeta { id: c[0], h, v, tq: c[2] as usize });
                    }
                    if width == 0 || height == 0 || comps.is_empty() {
                        return Err("empty JPEG image".into());
                    }
                    if width.saturating_mul(height).saturating_mul(n) > 1 << 31 {
                        return Err(DecodeError::Resource(format!("JPEG image too large ({width} x {height} x {n})")));
                    }
                    // Only 1-component (grayscale) and 3-component (RGB/YCbCr) streams are handled
                    // lazily; 4-component CMYK/YCCK streams stay on the existing decoder route.
                    if !matches!(n, 1 | 3) {
                        return Err(DecodeError::Unsupported(format!("{n}-component JPEG is not supported lazily")));
                    }
                    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
                    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
                    // Only integer upsampling ratios are supported by the streaming row upsampler.
                    if comps.iter().any(|c| !hmax.is_multiple_of(c.h) || !vmax.is_multiple_of(c.v)) {
                        return Err(DecodeError::Unsupported("fractional JPEG component sampling ratios are not supported lazily".into()));
                    }
                    frame = Some((width, height, marker == 0xc2, comps));
                }
                0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                    return Err(DecodeError::Unsupported("lossless and arithmetic-coded JPEG are not supported".into()));
                }
                0xda => {
                    let Some((width, height, progressive, ref comps)) = frame else {
                        return Err("JPEG scan before its frame".into());
                    };
                    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
                    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
                    let seg = scanner.read_exact_vec(payload_len)?;
                    let data_offset = scanner.offset();
                    first_scan =
                        Some(parse_sos(&seg, data_offset, width, height, comps, hmax, vmax, progressive, &dc, &ac, restart_interval)?);
                    break;
                }
                _ => {
                    scanner.skip_bytes(payload_len as u64)?;
                }
            }
        }
        let (width, height, progressive, comps) = frame.ok_or("no JPEG frame")?;
        let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
        let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
        let mcux = width.div_ceil(8 * hmax);
        let mcuy = height.div_ceil(8 * vmax);
        let resolved_color = match color {
            Color::Auto => {
                let ids: Vec<u8> = comps.iter().map(|c| c.id).collect();
                let ycc = jfif || adobe.map_or(ids != b"RGB", |t| t != 0);
                if ycc { Color::Rgb } else { Color::Raw }
            }
            c => c,
        };
        Ok(Self {
            width,
            height,
            components: comps.len(),
            progressive,
            comps,
            hmax,
            vmax,
            mcux,
            mcuy,
            color: resolved_color,
            qt,
            init_dc: dc,
            init_ac: ac,
            init_restart_interval: restart_interval,
            first_scan,
        })
    }

    /// Indexes scans in the stream using a 64 KiB streaming scan buffer and latches each
    /// component's quantization table when it first enters a scan.
    ///
    /// On the single-scan sequential fast path (when the first `SOS` already covers all frame
    /// components), this returns immediately in O(1) without scanning past the entropy body for
    /// trailing markers. Multi-scan streams (progressive and non-interleaved sequential) scan all
    /// markers and enforce [`MAX_SCANS`].
    ///
    /// The fast path decodes only that first scan, as libjpeg-turbo 3.2.1 does: a sequential
    /// stream whose first scan covers every component has no multiple scans (`jdinput.c`
    /// `initial_setup`), and a later `SOS` stops the decoder with `JERR_EOI_EXPECTED` after the
    /// image's rows are produced. The eager `decode_frame` processes every `SOS` instead, so a
    /// malformed sequential stream repeating an all-component scan can decode differently whole
    /// than by window.
    fn index_scans(&self, handle: &mut SourceHandle<'_>) -> Result<ScanIndex> {
        let first_scan = self.first_scan.as_ref().ok_or("no JPEG scan")?;
        let mut latched: Vec<Option<[u16; 64]>> = vec![None; self.comps.len()];
        for &(ci, _, _) in &first_scan.comps {
            if latched[ci].is_none() {
                let tq = self.comps[ci].tq;
                latched[ci] = Some(self.qt[tq].ok_or("missing JPEG quantization table")?);
            }
        }
        let finish = |scans: Vec<ScanMeta>, latched: Vec<Option<[u16; 64]>>, qt: &[Option<[u16; 64]>; 4]| -> ScanIndex {
            let comp_qt =
                self.comps.iter().enumerate().map(|(ci, c)| latched[ci].unwrap_or_else(|| qt[c.tq].unwrap_or([0u16; 64]))).collect();
            (scans, comp_qt)
        };
        if !self.progressive && first_scan.comps.len() == self.comps.len() {
            return Ok(finish(vec![first_scan.clone()], latched, &self.qt));
        }
        let mut scans = vec![first_scan.clone()];
        let mut qt = self.qt;
        let mut dc = self.init_dc.clone();
        let mut ac = self.init_ac.clone();
        let mut restart_interval = self.init_restart_interval;
        let mut scanner = MarkerScanner::new(handle, first_scan.data_offset, 64 * 1024);

        while let Some(mut marker) = scanner.skip_entropy_to_marker()? {
            loop {
                if marker == 0xd9 {
                    return Ok(finish(scans, latched, &qt));
                }
                if (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
                    let Some(m) = scanner.next_marker()? else { return Ok(finish(scans, latched, &qt)) };
                    marker = m;
                    continue;
                }
                let len_bytes = scanner.read_exact_vec(2)?;
                let len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
                if len < 2 {
                    return Err("invalid JPEG segment length".into());
                }
                let payload_len = len - 2;
                match marker {
                    0xdb => {
                        let seg = scanner.read_exact_vec(payload_len)?;
                        parse_dqt(&seg, &mut qt)?;
                    }
                    0xc4 => {
                        let seg = scanner.read_exact_vec(payload_len)?;
                        parse_dht(&seg, &mut dc, &mut ac)?;
                    }
                    0xdd => {
                        let seg = scanner.read_exact_vec(payload_len)?;
                        if seg.len() >= 2 {
                            restart_interval = u16::from_be_bytes([seg[0], seg[1]]) as usize;
                        }
                    }
                    0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                        return Err("multiple JPEG frame headers".into());
                    }
                    0xda => {
                        if scans.len() >= MAX_SCANS {
                            return Err(DecodeError::Resource(format!("JPEG stream exceeds maximum of {MAX_SCANS} scans")));
                        }
                        let seg = scanner.read_exact_vec(payload_len)?;
                        let data_offset = scanner.offset();
                        let scan = parse_sos(
                            &seg,
                            data_offset,
                            self.width,
                            self.height,
                            &self.comps,
                            self.hmax,
                            self.vmax,
                            self.progressive,
                            &dc,
                            &ac,
                            restart_interval,
                        )?;
                        // libjpeg-turbo (`jdinput.c` `latch_quant_tables`): retain the table active
                        // when each component first enters a scan so later DQT redefinitions do not
                        // alter earlier components.
                        for &(ci, _, _) in &scan.comps {
                            if latched[ci].is_none() {
                                let tq = self.comps[ci].tq;
                                latched[ci] = Some(qt[tq].ok_or("missing JPEG quantization table")?);
                            }
                        }
                        scans.push(scan);
                        break;
                    }
                    _ => {
                        scanner.skip_bytes(payload_len as u64)?;
                    }
                }
                let Some(m) = scanner.next_marker()? else { return Ok(finish(scans, latched, &qt)) };
                marker = m;
            }
        }
        Ok(finish(scans, latched, &qt))
    }
}

#[derive(Debug, Clone)]
struct CompScale {
    dct: usize,
    comp_w: usize,
    comp_h: usize,
    hs: usize,
    vs: usize,
    stride: usize,
    rows_per_mcu: usize,
}

#[derive(Debug, Clone)]
struct ScaledLayout {
    scale_denom: usize,
    min_dct: usize,
    out_width: usize,
    mcu_out_h: usize,
    needs_vertical_neighbor: bool,
    comps: Vec<CompScale>,
}

impl ScaledLayout {
    fn new(header: &JpegHeader, scale_denom: usize) -> Self {
        let min_dct = 8 / scale_denom;
        let out_width = header.width.div_ceil(scale_denom);
        let mut comps = Vec::with_capacity(header.comps.len());
        for c in &header.comps {
            // Double square `DCT_scaled_size` only when the doubled group divides the output MCU
            // sampling group evenly on both axes so `hs` and `vs` remain exact integers.
            let mut dct = min_dct;
            while dct < 8 && (header.hmax * min_dct).is_multiple_of(c.h * dct * 2) && (header.vmax * min_dct).is_multiple_of(c.v * dct * 2)
            {
                dct *= 2;
            }
            let comp_w = (header.width * c.h * dct).div_ceil(header.hmax * 8);
            let comp_h = (header.height * c.v * dct).div_ceil(header.vmax * 8);
            let hs = (header.hmax * min_dct) / (c.h * dct);
            let vs = (header.vmax * min_dct) / (c.v * dct);
            let stride = header.mcux * c.h * dct;
            let rows_per_mcu = c.v * dct;
            comps.push(CompScale { dct, comp_w, comp_h, hs, vs, stride, rows_per_mcu });
        }
        let mcu_out_h = header.vmax * min_dct;
        // libjpeg-turbo (`jdsample.c`) disables fancy upsampling for the entire frame when
        // `min_DCT_scaled_size == 1`, falling back to replication (no neighbor rows needed).
        let needs_vertical_neighbor = min_dct > 1 && comps.iter().any(|c| c.vs == 2);
        Self { scale_denom, min_dct, out_width, mcu_out_h, needs_vertical_neighbor, comps }
    }
}

struct ActiveScan {
    meta: ScanMeta,
    bits: StreamBits,
    pred: Vec<i32>,
    eobrun: u32,
    done: usize,
}

impl ActiveScan {
    fn new(meta: ScanMeta, comp_count: usize, buf_cap: usize) -> Result<Self> {
        let bits = StreamBits::new(meta.data_offset, buf_cap)?;
        Ok(Self { meta, bits, pred: vec![0i32; comp_count], eobrun: 0, done: 0 })
    }

    fn reset(&mut self) {
        self.bits.reset(self.meta.data_offset);
        self.pred.fill(0);
        self.eobrun = 0;
        self.done = 0;
    }

    fn check_restart(&mut self, handle: &mut SourceHandle<'_>) -> Result<()> {
        if self.meta.restart_interval > 0 && self.done > 0 && self.done.is_multiple_of(self.meta.restart_interval) {
            self.bits.restart(handle)?;
            self.pred.fill(0);
            self.eobrun = 0;
        }
        Ok(())
    }
}

/// Decodes one sequential Huffman block into `block`.
fn decode_baseline_block(
    bits: &mut StreamBits,
    handle: &mut SourceHandle<'_>,
    dct: &Huffman,
    act: &Huffman,
    pred: &mut i32,
    block: &mut [i32; 64],
) -> Result<()> {
    block.fill(0);
    let s = bits.decode(handle, dct)?;
    if s > 11 {
        return Err("invalid JPEG DC coefficient".into());
    }
    *pred = pred.wrapping_add(bits.receive_extend(handle, s)?);
    block[0] = *pred;
    let mut k = 1;
    while k < 64 {
        let rs = bits.decode(handle, act)?;
        let (r, s) = ((rs >> 4) as usize, rs & 15);
        if s == 0 {
            if r != 15 {
                break;
            }
            k += 16;
            continue;
        }
        k += r;
        if k > 63 {
            return Err("invalid JPEG coefficient".into());
        }
        block[ZIGZAG[k]] = bits.receive_extend(handle, s)?;
        k += 1;
    }
    Ok(())
}

/// Decodes one progressive DC first-scan block.
fn decode_prog_dc_first(
    bits: &mut StreamBits,
    handle: &mut SourceHandle<'_>,
    dct: &Huffman,
    pred: &mut i32,
    al: u8,
    block: &mut [i16; 64],
) -> Result<()> {
    let s = bits.decode(handle, dct)?;
    if s > 11 {
        return Err("invalid JPEG DC coefficient".into());
    }
    *pred = pred.wrapping_add(bits.receive_extend(handle, s)?);
    block[0] = (*pred << al) as i16;
    Ok(())
}

/// Decodes one progressive DC refinement-scan block.
fn decode_prog_dc_refine(bits: &mut StreamBits, handle: &mut SourceHandle<'_>, al: u8, block: &mut [i16; 64]) -> Result<()> {
    if bits.bits(handle, 1)? != 0 {
        block[0] |= 1i16 << al;
    }
    Ok(())
}

/// Decodes one progressive AC first-scan block (`ss..=se`, `ah == 0`).
#[allow(clippy::too_many_arguments)]
fn decode_prog_ac_first(
    bits: &mut StreamBits,
    handle: &mut SourceHandle<'_>,
    act: &Huffman,
    ss: usize,
    se: usize,
    al: u8,
    eobrun: &mut u32,
    block: &mut [i16; 64],
) -> Result<()> {
    if *eobrun > 0 {
        *eobrun -= 1;
        return Ok(());
    }
    let mut k = ss;
    while k <= se {
        let rs = bits.decode(handle, act)?;
        let (r, s) = ((rs >> 4) as usize, rs & 15);
        if s != 0 {
            k += r;
            if k > se {
                return Err("invalid JPEG coefficient".into());
            }
            let v = bits.receive_extend(handle, s)?;
            block[ZIGZAG[k]] = (v << al) as i16;
            k += 1;
        } else if r == 15 {
            k += 16;
        } else {
            let run = (1u32 << r) + bits.bits(handle, r as u32)?;
            *eobrun = run - 1;
            break;
        }
    }
    Ok(())
}

/// Decodes one progressive AC refinement-scan block (`ss..=se`, `ah > 0`).
#[allow(clippy::too_many_arguments)]
fn decode_prog_ac_refine(
    bits: &mut StreamBits,
    handle: &mut SourceHandle<'_>,
    act: &Huffman,
    ss: usize,
    se: usize,
    al: u8,
    eobrun: &mut u32,
    block: &mut [i16; 64],
) -> Result<()> {
    let p1 = 1i16 << al;
    let m1 = (-1i16) << al;
    let mut k = ss;
    if *eobrun == 0 {
        while k <= se {
            let rs = bits.decode(handle, act)?;
            let mut r = (rs >> 4) as usize;
            let s = rs & 15;
            let new_val = if s != 0 {
                if s != 1 {
                    return Err("invalid JPEG AC refinement symbol".into());
                }
                if bits.bits(handle, 1)? != 0 { p1 } else { m1 }
            } else if r != 15 {
                *eobrun = (1u32 << r) + bits.bits(handle, r as u32)?;
                break;
            } else {
                0
            };
            loop {
                let c = &mut block[ZIGZAG[k]];
                if *c != 0 {
                    if bits.bits(handle, 1)? != 0 && (*c & p1) == 0 {
                        *c = if *c >= 0 { c.wrapping_add(p1) } else { c.wrapping_add(m1) };
                    }
                } else {
                    if r == 0 {
                        *c = new_val;
                        break;
                    }
                    r -= 1;
                }
                k += 1;
                if k > se {
                    break;
                }
            }
            k += 1;
        }
    }
    if *eobrun > 0 {
        while k <= se {
            let c = &mut block[ZIGZAG[k]];
            if *c != 0 && bits.bits(handle, 1)? != 0 && (*c & p1) == 0 {
                *c = if *c >= 0 { c.wrapping_add(p1) } else { c.wrapping_add(m1) };
            }
            k += 1;
        }
        *eobrun -= 1;
    }
    Ok(())
}

/// Natural-order positions of DC and the first 9 zigzag AC coefficients used by libjpeg-turbo's
/// progressive block smoothing (`src/jdcoefct.c`).
const SMOOTH_Q_POS: [usize; 10] = [0, 1, 8, 16, 9, 2, 3, 10, 17, 24];

/// Computes the final transmitted precision (`Al` in `0..=13`, or `-1` if omitted) of the first
/// 10 zigzag coefficients per component across all progressive scans (matching libjpeg-turbo's
/// `coef_bits` tracking in `src/jdphuff.c`).
fn progressive_coef_bits(n_comps: usize, scans: &[ScanMeta]) -> Vec<[i8; 10]> {
    let mut bits = vec![[-1i8; 10]; n_comps];
    for scan in scans {
        let se = scan.se.min(9);
        if scan.ss > se {
            continue;
        }
        for &(ci, _, _) in &scan.comps {
            for b in &mut bits[ci][scan.ss..=se] {
                *b = scan.al as i8;
            }
        }
    }
    bits
}

/// Whether libjpeg-turbo's progressive interblock smoothing (`src/jdcoefct.c` `smoothing_ok`)
/// applies to this stream and can modify at least one coefficient.
fn smoothing_active(header: &JpegHeader, comp_qt: &[[u16; 64]], coef_bits: &[[i8; 10]]) -> bool {
    if !header.progressive {
        return false;
    }
    let mut useful = false;
    for (qt, bits) in comp_qt.iter().zip(coef_bits.iter()) {
        // Verify DC and the first 9 AC quantizers are nonzero to avoid divide-by-zero.
        if SMOOTH_Q_POS.iter().any(|&pos| qt[pos] == 0) {
            return false;
        }
        // DC values must be at least partly known for every component.
        if bits[0] < 0 {
            return false;
        }
        // Positions 6..=9 are only estimated when `change_dc` is true (all 1..=9 == -1), which
        // already implies positions 1..=5 are nonzero. So smoothing alters output iff at least one
        // of positions 1..=5 was omitted or left unrefined (`Al > 0`).
        if bits[1..6].iter().any(|&b| b != 0) {
            useful = true;
        }
    }
    useful
}

#[inline]
fn smooth_pred(num: i64, q: i64, al: i8) -> i16 {
    let mut pred = if num >= 0 { ((q << 7) + num) / (q << 8) } else { ((q << 7) - num) / (q << 8) };
    if al > 0 && pred >= (1i64 << al) {
        pred = (1i64 << al) - 1;
    }
    if num < 0 {
        pred = -pred;
    }
    pred as i16
}

/// Estimates missing or unrefined low-frequency AC coefficients (and DC when no AC band 1..=9 was
/// transmitted) from a 5x5 neighborhood of block DC values, reproducing libjpeg-turbo 3.2.1
/// `src/jdcoefct.c` (`decompress_smooth_data`).
#[allow(clippy::too_many_arguments)]
fn smooth_block(block: &[i16; 64], dc: &[[i64; 5]; 5], qt: &[u16; 64], coef_bits: &[i8; 10], change_dc: bool) -> [i32; 64] {
    let mut w = *block;
    let [dc01, dc02, dc03, dc04, dc05] = dc[0];
    let [dc06, dc07, dc08, dc09, dc10] = dc[1];
    let [dc11, dc12, dc13, dc14, dc15] = dc[2];
    let [dc16, dc17, dc18, dc19, dc20] = dc[3];
    let [dc21, dc22, dc23, dc24, dc25] = dc[4];
    let q00 = i64::from(qt[0]);

    // AC01 (zigzag 1, natural 1)
    let al = coef_bits[1];
    if al != 0 && w[1] == 0 {
        let num = q00
            * if change_dc {
                -dc01 - dc02 + dc04 + dc05 - 3 * dc06 + 13 * dc07 - 13 * dc09 + 3 * dc10 - 3 * dc11 + 38 * dc12 - 38 * dc14 + 3 * dc15
                    - 3 * dc16
                    + 13 * dc17
                    - 13 * dc19
                    + 3 * dc20
                    - dc21
                    - dc22
                    + dc24
                    + dc25
            } else {
                -7 * dc11 + 50 * dc12 - 50 * dc14 + 7 * dc15
            };
        w[1] = smooth_pred(num, i64::from(qt[1]), al);
    }
    // AC10 (zigzag 2, natural 8)
    let al = coef_bits[2];
    if al != 0 && w[8] == 0 {
        let num = q00
            * if change_dc {
                -dc01 - 3 * dc02 - 3 * dc03 - 3 * dc04 - dc05 - dc06 + 13 * dc07 + 38 * dc08 + 13 * dc09 - dc10 + dc16
                    - 13 * dc17
                    - 38 * dc18
                    - 13 * dc19
                    + dc20
                    + dc21
                    + 3 * dc22
                    + 3 * dc23
                    + 3 * dc24
                    + dc25
            } else {
                -7 * dc03 + 50 * dc08 - 50 * dc18 + 7 * dc23
            };
        w[8] = smooth_pred(num, i64::from(qt[8]), al);
    }
    // AC20 (zigzag 3, natural 16)
    let al = coef_bits[3];
    if al != 0 && w[16] == 0 {
        let num = q00
            * if change_dc {
                dc03 + 2 * dc07 + 7 * dc08 + 2 * dc09 - 5 * dc12 - 14 * dc13 - 5 * dc14 + 2 * dc17 + 7 * dc18 + 2 * dc19 + dc23
            } else {
                -dc03 + 13 * dc08 - 24 * dc13 + 13 * dc18 - dc23
            };
        w[16] = smooth_pred(num, i64::from(qt[16]), al);
    }
    // AC11 (zigzag 4, natural 9)
    let al = coef_bits[4];
    if al != 0 && w[9] == 0 {
        let num = q00
            * if change_dc {
                -dc01 + dc05 + 9 * dc07 - 9 * dc09 - 9 * dc17 + 9 * dc19 + dc21 - dc25
            } else {
                dc10 + dc16 - 10 * dc17 + 10 * dc19 - dc02 - dc20 + dc22 - dc24 + dc04 - dc06 + 10 * dc07 - 10 * dc09
            };
        w[9] = smooth_pred(num, i64::from(qt[9]), al);
    }
    // AC02 (zigzag 5, natural 2)
    let al = coef_bits[5];
    if al != 0 && w[2] == 0 {
        let num = q00
            * if change_dc {
                2 * dc07 - 5 * dc08 + 2 * dc09 + dc11 + 7 * dc12 - 14 * dc13 + 7 * dc14 + dc15 + 2 * dc17 - 5 * dc18 + 2 * dc19
            } else {
                -dc11 + 13 * dc12 - 24 * dc13 + 13 * dc14 - dc15
            };
        w[2] = smooth_pred(num, i64::from(qt[2]), al);
    }
    if change_dc {
        // AC03 (zigzag 6, natural 3)
        let al = coef_bits[6];
        if al != 0 && w[3] == 0 {
            let num = q00 * (dc07 - dc09 + 2 * dc12 - 2 * dc14 + dc17 - dc19);
            w[3] = smooth_pred(num, i64::from(qt[3]), al);
        }
        // AC12 (zigzag 7, natural 10)
        let al = coef_bits[7];
        if al != 0 && w[10] == 0 {
            let num = q00 * (dc07 - 3 * dc08 + dc09 - dc17 + 3 * dc18 - dc19);
            w[10] = smooth_pred(num, i64::from(qt[10]), al);
        }
        // AC21 (zigzag 8, natural 17)
        let al = coef_bits[8];
        if al != 0 && w[17] == 0 {
            let num = q00 * (dc07 - dc09 - 3 * dc12 + 3 * dc14 + dc17 - dc19);
            w[17] = smooth_pred(num, i64::from(qt[17]), al);
        }
        // AC30 (zigzag 9, natural 24)
        let al = coef_bits[9];
        if al != 0 && w[24] == 0 {
            let num = q00 * (dc07 + 2 * dc08 + dc09 - dc17 - 2 * dc18 - dc19);
            w[24] = smooth_pred(num, i64::from(qt[24]), al);
        }
        // DC (natural 0)
        let num = q00
            * (-2 * dc01 - 6 * dc02 - 8 * dc03 - 6 * dc04 - 2 * dc05 - 6 * dc06 + 6 * dc07 + 42 * dc08 + 6 * dc09 - 6 * dc10 - 8 * dc11
                + 42 * dc12
                + 152 * dc13
                + 42 * dc14
                - 8 * dc15
                - 6 * dc16
                + 6 * dc17
                + 42 * dc18
                + 6 * dc19
                - 6 * dc20
                - 2 * dc21
                - 6 * dc22
                - 8 * dc23
                - 6 * dc24
                - 2 * dc25);
        w[0] = smooth_pred(num, q00, -1);
    }
    w.map(i32::from)
}

fn alloc_coef_row(header: &JpegHeader) -> Result<Vec<Vec<[i16; 64]>>> {
    header
        .comps
        .iter()
        .map(|c| {
            let blocks = crate::dataset::fallible::len(&[header.mcux, c.h, c.v], "a JPEG coefficient row")
                .map_err(|e| DecodeError::Resource(e.to_string()))?;
            let mut v = Vec::new();
            crate::dataset::fallible::reserve(&mut v, blocks, "a JPEG coefficient row")
                .map_err(|e| DecodeError::Resource(e.to_string()))?;
            v.resize(blocks, [0i16; 64]);
            Ok(v)
        })
        .collect()
}

/// Sliding 5-block-row DC/coefficient state allocated only for progressive streams that need
/// libjpeg-turbo's interblock smoothing (omitted or unrefined low-frequency AC coefficients).
struct SmoothState {
    coef_bits: Vec<[i8; 10]>,
    /// Next MCU row index to decode from the active entropy scan cursors.
    decoded_next_my: usize,
    /// Sliding window of decoded MCU rows (`my`, optionally `my + 1`, `my + 2`), at most 3 entries.
    ring: VecDeque<(usize, Vec<Vec<[i16; 64]>>)>,
    /// Recycled coefficient-row buffers popped from `ring`.
    spare: Vec<Vec<Vec<[i16; 64]>>>,
    /// For each component, the DC values of the 2 block rows immediately before `ring[0]`
    /// (`[row - 2, row - 1]`).
    prev_dc: Vec<[Vec<i16>; 2]>,
}

impl SmoothState {
    fn new(header: &JpegHeader, coef_bits: Vec<[i8; 10]>) -> Result<Self> {
        let prev_dc = header
            .comps
            .iter()
            .map(|c| {
                let bw = crate::dataset::fallible::len(&[header.mcux, c.h], "a JPEG smoothing DC row")
                    .map_err(|e| DecodeError::Resource(e.to_string()))?;
                let mut r0 = Vec::new();
                let mut r1 = Vec::new();
                crate::dataset::fallible::reserve(&mut r0, bw, "a JPEG smoothing DC row")
                    .map_err(|e| DecodeError::Resource(e.to_string()))?;
                crate::dataset::fallible::reserve(&mut r1, bw, "a JPEG smoothing DC row")
                    .map_err(|e| DecodeError::Resource(e.to_string()))?;
                r0.resize(bw, 0);
                r1.resize(bw, 0);
                Ok([r0, r1])
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { coef_bits, decoded_next_my: 0, ring: VecDeque::with_capacity(3), spare: Vec::with_capacity(3), prev_dc })
    }

    fn reset(&mut self) {
        while let Some((_, buf)) = self.ring.pop_front() {
            self.spare.push(buf);
        }
        self.decoded_next_my = 0;
        for pair in &mut self.prev_dc {
            pair[0].fill(0);
            pair[1].fill(0);
        }
    }

    fn push_prev_dc(&mut self, header: &JpegHeader, mcu_row: &[Vec<[i16; 64]>]) {
        for (ci, c) in header.comps.iter().enumerate() {
            let bw = header.mcux * c.h;
            for v in 0..c.v {
                self.prev_dc[ci].swap(0, 1);
                let dst = &mut self.prev_dc[ci][1];
                let src = &mcu_row[ci][v * bw..(v + 1) * bw];
                for (d, blk) in dst.iter_mut().zip(src.iter()) {
                    *d = blk[0];
                }
            }
        }
    }

    /// Reads the DC value at block row offset `rel` (relative to `ring[0]`'s first block row, in
    /// `-2 .. 3 * c.v`) and column `bx` for component `ci`.
    #[inline]
    fn dc_at(&self, header: &JpegHeader, ci: usize, rel: isize, bx: usize) -> i64 {
        let c = &header.comps[ci];
        let bw = header.mcux * c.h;
        if rel < 0 {
            let idx = (rel + 2) as usize;
            i64::from(self.prev_dc[ci][idx][bx])
        } else {
            let r = rel as usize;
            let ring_idx = r / c.v;
            let v = r % c.v;
            i64::from(self.ring[ring_idx].1[ci][v * bw + bx][0])
        }
    }
}

/// Decodes one MCU row `my` of a progressive JPEG across all active scans into `coef_row`.
fn decode_prog_coef_row(
    header: &JpegHeader,
    scans: &mut [ActiveScan],
    handle: &mut SourceHandle<'_>,
    my: usize,
    coef_row: &mut [Vec<[i16; 64]>],
) -> Result<()> {
    let mcux = header.mcux;
    for comp in coef_row.iter_mut() {
        comp.fill([0i16; 64]);
    }
    for scan in scans.iter_mut() {
        let single = scan.meta.comps.len() == 1;
        let (ss, se, ah, al) = (scan.meta.ss, scan.meta.se, scan.meta.ah, scan.meta.al);
        if ss == 0 {
            // DC scan (first or refine, interleaved or single-component).
            if single {
                let (ci, td, _) = scan.meta.comps[0];
                let dct = if ah == 0 { Some(scan.meta.dc[td].as_ref().ok_or("missing DC table")?.clone()) } else { None };
                let c = &header.comps[ci];
                let bw = mcux * c.h;
                let by_start = my * c.v;
                let by_end = ((my + 1) * c.v).min(scan.meta.units_y);
                for by in by_start..by_end {
                    for bx in 0..scan.meta.units_x {
                        scan.check_restart(handle)?;
                        let mut discard = [0i16; 64];
                        let blk = if bx < bw { &mut coef_row[ci][(by - by_start) * bw + bx] } else { &mut discard };
                        if let Some(dct) = dct.as_deref() {
                            decode_prog_dc_first(&mut scan.bits, handle, dct, &mut scan.pred[ci], al, blk)?;
                        } else {
                            decode_prog_dc_refine(&mut scan.bits, handle, al, blk)?;
                        }
                        scan.done += 1;
                    }
                }
            } else {
                let tables: Vec<Option<Arc<Huffman>>> = scan
                    .meta
                    .comps
                    .iter()
                    .map(
                        |&(_, td, _)| {
                            if ah == 0 { Ok(Some(scan.meta.dc[td].as_ref().ok_or("missing DC table")?.clone())) } else { Ok(None) }
                        },
                    )
                    .collect::<Result<_>>()?;
                for ux in 0..mcux {
                    scan.check_restart(handle)?;
                    for (si, &(ci, _, _)) in scan.meta.comps.iter().enumerate() {
                        let c = &header.comps[ci];
                        let bw = mcux * c.h;
                        for v in 0..c.v {
                            for h in 0..c.h {
                                let blk = &mut coef_row[ci][v * bw + ux * c.h + h];
                                if let Some(dct) = tables[si].as_deref() {
                                    decode_prog_dc_first(&mut scan.bits, handle, dct, &mut scan.pred[ci], al, blk)?;
                                } else {
                                    decode_prog_dc_refine(&mut scan.bits, handle, al, blk)?;
                                }
                            }
                        }
                    }
                    scan.done += 1;
                }
            }
        } else {
            // AC scan (always single-component).
            let (ci, _, ta) = scan.meta.comps[0];
            let act = scan.meta.ac[ta].as_ref().ok_or("missing AC table")?.clone();
            let c = &header.comps[ci];
            let bw = mcux * c.h;
            let by_start = my * c.v;
            let by_end = ((my + 1) * c.v).min(scan.meta.units_y);
            for by in by_start..by_end {
                for bx in 0..scan.meta.units_x {
                    scan.check_restart(handle)?;
                    let mut discard = [0i16; 64];
                    let blk = if bx < bw { &mut coef_row[ci][(by - by_start) * bw + bx] } else { &mut discard };
                    if ah == 0 {
                        decode_prog_ac_first(&mut scan.bits, handle, &act, ss, se, al, &mut scan.eobrun, blk)?;
                    } else {
                        decode_prog_ac_refine(&mut scan.bits, handle, &act, ss, se, al, &mut scan.eobrun, blk)?;
                    }
                    scan.done += 1;
                }
            }
        }
    }
    Ok(())
}

/// Stateful MCU-row streaming JPEG decoder for a single resolution (`scale_denom` in `{1, 2, 4, 8}`).
/// Holds at most two MCU rows of decoded component samples plus (for progressive streams) one MCU
/// row of DCT coefficients (or up to three when block smoothing is active) — O(width) memory
/// independent of image height.
pub(crate) struct JpegStreamReader<'a> {
    header: JpegHeader,
    layout: ScaledLayout,
    comp_qt: Vec<[u16; 64]>,
    handle: SourceHandle<'a>,
    scans: Vec<ActiveScan>,
    /// Bottom component row of `curr_my - 1`, for fancy vertical upsampling across MCU boundaries.
    prev_last: Vec<Vec<u8>>,
    /// Decoded component samples of `curr_my`.
    curr: Vec<Vec<u8>>,
    /// Decoded component samples of `curr_my + 1`, when vertical fancy upsampling needs it.
    next: Vec<Vec<u8>>,
    curr_my: Option<usize>,
    next_loaded: bool,
    stream_next_my: usize,
    /// Single MCU row of DCT coefficients, allocated for unsmoothed progressive streams.
    coef_row: Vec<Vec<[i16; 64]>>,
    /// Sliding 5-block-row smoothing state, allocated only for progressive streams with omitted
    /// or unrefined low-frequency AC bands.
    smooth: Option<SmoothState>,
    /// Per-component upsampled row buffers (`out_width` each) and scratch.
    row_bufs: Vec<Vec<u8>>,
    upsample_scratch: Vec<u8>,
}

impl JpegStreamReader<'static> {
    fn open(
        source: &JpegSource,
        header: &JpegHeader,
        indexed_scans: Option<&ScanIndex>,
        scale_denom: usize,
    ) -> Result<(Self, Option<ScanIndex>)> {
        Self::open_handle(source.open()?, header, indexed_scans, scale_denom)
    }
}

impl<'a> JpegStreamReader<'a> {
    fn open_handle(
        mut handle: SourceHandle<'a>,
        header: &JpegHeader,
        indexed_scans: Option<&ScanIndex>,
        scale_denom: usize,
    ) -> Result<(Self, Option<ScanIndex>)> {
        let (all_scans, comp_qt, newly_indexed) = match indexed_scans {
            Some((s, q)) => (s.clone(), q.clone(), None),
            None => {
                let (s, q) = header.index_scans(&mut handle)?;
                (s.clone(), q.clone(), Some((s, q)))
            }
        };
        let layout = ScaledLayout::new(header, scale_denom);
        // Track final transmitted precision across ALL scans before filtering AC scans for 1/8
        // overviews, so DC-only progressive streams still apply DC smoothing at 1/8 scale while
        // full-precision progressive streams keep the direct zero-overhead IDCT path.
        let smooth = if header.progressive {
            let coef_bits = progressive_coef_bits(header.comps.len(), &all_scans);
            if smoothing_active(header, &comp_qt, &coef_bits) { Some(SmoothState::new(header, coef_bits)?) } else { None }
        } else {
            None
        };
        // For progressive 1/8 overviews, AC scans for components using 1x1 DC-only IDCT are not needed.
        let needed_scans: Vec<ScanMeta> = all_scans
            .into_iter()
            .filter(|s| !header.progressive || s.ss == 0 || s.comps.iter().any(|&(ci, _, _)| layout.comps[ci].dct > 1))
            .collect();
        let buf_cap = if needed_scans.len() <= 1 {
            64 * 1024
        } else if needed_scans.len() <= 16 {
            4 * 1024
        } else {
            1024
        };
        let mut scans = Vec::new();
        crate::dataset::fallible::reserve(&mut scans, needed_scans.len(), "JPEG scan readers")
            .map_err(|e| DecodeError::Resource(e.to_string()))?;
        for m in needed_scans {
            scans.push(ActiveScan::new(m, header.comps.len(), buf_cap)?);
        }

        let prev_last = if layout.needs_vertical_neighbor {
            layout.comps.iter().map(|c| zeroed(&[c.stride], "a JPEG row")).collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let curr = layout.comps.iter().map(|c| zeroed(&[c.stride, c.rows_per_mcu], "a JPEG MCU row")).collect::<Result<Vec<_>>>()?;
        let next = if layout.needs_vertical_neighbor {
            layout.comps.iter().map(|c| zeroed(&[c.stride, c.rows_per_mcu], "a JPEG MCU row")).collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let coef_row = if header.progressive && smooth.is_none() { alloc_coef_row(header)? } else { Vec::new() };
        let row_bufs = header.comps.iter().map(|_| zeroed(&[layout.out_width], "a JPEG output row")).collect::<Result<Vec<_>>>()?;

        Ok((
            Self {
                header: header.clone(),
                layout,
                comp_qt,
                handle,
                scans,
                prev_last,
                curr,
                next,
                curr_my: None,
                next_loaded: false,
                stream_next_my: 0,
                coef_row,
                smooth,
                row_bufs,
                upsample_scratch: Vec::new(),
            },
            newly_indexed,
        ))
    }

    pub(crate) fn scale_denom(&self) -> usize {
        self.layout.scale_denom
    }

    fn reset(&mut self) {
        for s in &mut self.scans {
            s.reset();
        }
        if let Some(smooth) = &mut self.smooth {
            smooth.reset();
        }
        self.curr_my = None;
        self.next_loaded = false;
        self.stream_next_my = 0;
    }

    /// Decodes MCU row `my` from the active scan cursors. When `dst_is_next` is true, writes IDCT
    /// output into `self.next`; otherwise into `self.curr`. When `run_idct` is false, advances the
    /// entropy streams without running IDCT.
    fn decode_mcu_row(&mut self, my: usize, dst_is_next: bool, run_idct: bool) -> Result<()> {
        let mcux = self.header.mcux;
        if !self.header.progressive {
            let dst = if dst_is_next { &mut self.next } else { &mut self.curr };
            let mut block = [0i32; 64];
            for scan in &mut self.scans {
                let single = scan.meta.comps.len() == 1;
                if single {
                    let (ci, td, ta) = scan.meta.comps[0];
                    let dct = scan.meta.dc[td].as_ref().ok_or("missing DC table")?.clone();
                    let act = scan.meta.ac[ta].as_ref().ok_or("missing AC table")?.clone();
                    let c = &self.header.comps[ci];
                    let cs = &self.layout.comps[ci];
                    let by_start = my * c.v;
                    let by_end = ((my + 1) * c.v).min(scan.meta.units_y);
                    for by in by_start..by_end {
                        for bx in 0..scan.meta.units_x {
                            scan.check_restart(&mut self.handle)?;
                            decode_baseline_block(&mut scan.bits, &mut self.handle, &dct, &act, &mut scan.pred[ci], &mut block)?;
                            if run_idct && bx < mcux * c.h {
                                let at = (by - by_start) * cs.dct * cs.stride + bx * cs.dct;
                                idct_scaled(cs.dct, &block, &self.comp_qt[ci], &mut dst[ci][at..], cs.stride);
                            }
                            scan.done += 1;
                        }
                    }
                } else {
                    let tables: Vec<(Arc<Huffman>, Arc<Huffman>)> = scan
                        .meta
                        .comps
                        .iter()
                        .map(|&(_, td, ta)| {
                            Ok((
                                scan.meta.dc[td].as_ref().ok_or("missing DC table")?.clone(),
                                scan.meta.ac[ta].as_ref().ok_or("missing AC table")?.clone(),
                            ))
                        })
                        .collect::<Result<_>>()?;
                    for ux in 0..mcux {
                        scan.check_restart(&mut self.handle)?;
                        for (si, &(ci, _, _)) in scan.meta.comps.iter().enumerate() {
                            let c = &self.header.comps[ci];
                            let cs = &self.layout.comps[ci];
                            let (dct, act) = (&tables[si].0, &tables[si].1);
                            for v in 0..c.v {
                                for h in 0..c.h {
                                    decode_baseline_block(&mut scan.bits, &mut self.handle, dct, act, &mut scan.pred[ci], &mut block)?;
                                    if run_idct {
                                        let bx = ux * c.h + h;
                                        let at = v * cs.dct * cs.stride + bx * cs.dct;
                                        idct_scaled(cs.dct, &block, &self.comp_qt[ci], &mut dst[ci][at..], cs.stride);
                                    }
                                }
                            }
                        }
                        scan.done += 1;
                    }
                }
            }
            return Ok(());
        }

        if let Some(mut smooth) = self.smooth.take() {
            let res = self.decode_smoothed_mcu_row(&mut smooth, my, dst_is_next, run_idct);
            self.smooth = Some(smooth);
            return res;
        }

        // Unsmoothed progressive stream: accumulate all scans for MCU row `my` into the
        // single-MCU-row coefficient buffer, then IDCT if needed.
        decode_prog_coef_row(&self.header, &mut self.scans, &mut self.handle, my, &mut self.coef_row)?;
        if run_idct {
            let dst = if dst_is_next { &mut self.next } else { &mut self.curr };
            for (ci, c) in self.header.comps.iter().enumerate() {
                let cs = &self.layout.comps[ci];
                let bw = mcux * c.h;
                for v in 0..c.v {
                    for bx in 0..bw {
                        let coef_i32 = self.coef_row[ci][v * bw + bx].map(i32::from);
                        let at = v * cs.dct * cs.stride + bx * cs.dct;
                        idct_scaled(cs.dct, &coef_i32, &self.comp_qt[ci], &mut dst[ci][at..], cs.stride);
                    }
                }
            }
        }
        Ok(())
    }

    fn decode_smoothed_mcu_row(&mut self, smooth: &mut SmoothState, my: usize, dst_is_next: bool, run_idct: bool) -> Result<()> {
        let mcuy = self.header.mcuy;
        let last_my = mcuy - 1;
        // Drop MCU rows earlier than `my`, recording their DC values into `prev_dc` and recycling
        // their coefficient buffers.
        while smooth.ring.front().is_some_and(|&(row_my, _)| row_my < my) {
            let (_, buf) = smooth.ring.pop_front().expect("checked");
            smooth.push_prev_dc(&self.header, &buf);
            smooth.spare.push(buf);
        }
        // When skipping rows before the target, decode only up to `my` (still recording `prev_dc`).
        // When running IDCT on `my`, look ahead up to 2 MCU rows so 5x5 DC neighbors are available.
        let need_through = if run_idct { (my + 2).min(last_my) } else { my };
        while smooth.decoded_next_my <= need_through {
            let dec_my = smooth.decoded_next_my;
            let mut buf = match smooth.spare.pop() {
                Some(b) => b,
                None => alloc_coef_row(&self.header)?,
            };
            decode_prog_coef_row(&self.header, &mut self.scans, &mut self.handle, dec_my, &mut buf)?;
            smooth.decoded_next_my += 1;
            if dec_my < my {
                smooth.push_prev_dc(&self.header, &buf);
                smooth.spare.push(buf);
            } else {
                smooth.ring.push_back((dec_my, buf));
            }
        }
        if !run_idct {
            if smooth.ring.front().is_some_and(|&(row_my, _)| row_my == my) {
                let (_, buf) = smooth.ring.pop_front().expect("checked");
                smooth.push_prev_dc(&self.header, &buf);
                smooth.spare.push(buf);
            }
            return Ok(());
        }

        debug_assert_eq!(smooth.ring.front().map(|&(m, _)| m), Some(my));
        let dst = if dst_is_next { &mut self.next } else { &mut self.curr };
        for (ci, c) in self.header.comps.iter().enumerate() {
            let cs = &self.layout.comps[ci];
            let bw = self.header.mcux * c.h;
            let width_in_blocks = (self.header.width * c.h).div_ceil(self.header.hmax).div_ceil(8);
            let height_in_blocks = (self.header.height * c.v).div_ceil(self.header.vmax).div_ceil(8);
            let block_rows = if my < last_my {
                c.v
            } else {
                let rem = height_in_blocks % c.v;
                if rem == 0 { c.v } else { rem }
            };
            // libjpeg-turbo's `decompress_smooth_data` indexes block rows with the current iMCU
            // row's `block_rows`, not the component's `height_in_blocks`: `image_block_rows =
            // block_rows * total_iMCU_rows` and `image_block_row = output_iMCU_row * block_rows +
            // block_row`. In a partial last iMCU row (`height_in_blocks % v != 0`) these are not
            // true block-row indices, but they choose libjpeg's (and so GDAL's) 5x5 DC neighbours;
            // keep them as they are. `smoothing_partial_last_mcu_row_matches_libjpeg` pins this.
            let image_block_rows = block_rows * mcuy;
            let last_col = width_in_blocks - 1;
            let bits = &smooth.coef_bits[ci];
            let change_dc = bits[1..10].iter().all(|&b| b == -1);
            let qt = &self.comp_qt[ci];

            for block_row in 0..block_rows {
                let image_block_row = my * block_rows + block_row;
                let rel = block_row as isize;
                let prev_rel = if image_block_row > 0 { rel - 1 } else { rel };
                let prev_prev_rel = if image_block_row > 1 { rel - 2 } else { prev_rel };
                let next_rel = if image_block_row + 1 < image_block_rows { rel + 1 } else { rel };
                let next_next_rel = if image_block_row + 2 < image_block_rows { rel + 2 } else { next_rel };
                let row_rels = [prev_prev_rel, prev_rel, rel, next_rel, next_next_rel];

                for bx in 0..width_in_blocks {
                    let cols = [bx.saturating_sub(2), bx.saturating_sub(1), bx, (bx + 1).min(last_col), (bx + 2).min(last_col)];
                    let mut dc = [[0i64; 5]; 5];
                    for (ri, &r_rel) in row_rels.iter().enumerate() {
                        for (ci_col, &col) in cols.iter().enumerate() {
                            dc[ri][ci_col] = smooth.dc_at(&self.header, ci, r_rel, col);
                        }
                    }
                    let blk = &smooth.ring[0].1[ci][block_row * bw + bx];
                    let workspace = smooth_block(blk, &dc, qt, bits, change_dc);
                    let at = block_row * cs.dct * cs.stride + bx * cs.dct;
                    idct_scaled(cs.dct, &workspace, qt, &mut dst[ci][at..], cs.stride);
                }
            }
        }
        Ok(())
    }

    fn save_last_row(&mut self, from_next: bool) {
        if !self.layout.needs_vertical_neighbor {
            return;
        }
        let src = if from_next { &self.next } else { &self.curr };
        for (ci, cs) in self.layout.comps.iter().enumerate() {
            let start = (cs.rows_per_mcu - 1) * cs.stride;
            self.prev_last[ci].copy_from_slice(&src[ci][start..start + cs.stride]);
        }
    }

    fn ensure_mcu_row(&mut self, target_my: usize) -> Result<()> {
        if self.curr_my == Some(target_my) {
            if self.layout.needs_vertical_neighbor && !self.next_loaded && target_my + 1 < self.header.mcuy {
                self.decode_mcu_row(target_my + 1, true, true)?;
                self.next_loaded = true;
                self.stream_next_my = target_my + 2;
            }
            return Ok(());
        }
        if self.curr_my.is_some_and(|m| target_my < m) {
            self.reset();
        }
        // Adjacent forward step where `self.next` already holds `target_my`.
        if self.next_loaded && self.curr_my.is_some_and(|m| m + 1 == target_my) {
            self.save_last_row(false);
            std::mem::swap(&mut self.curr, &mut self.next);
            self.curr_my = Some(target_my);
            self.next_loaded = false;
            if self.layout.needs_vertical_neighbor && target_my + 1 < self.header.mcuy {
                self.decode_mcu_row(target_my + 1, true, true)?;
                self.next_loaded = true;
                self.stream_next_my = target_my + 2;
            }
            return Ok(());
        }
        // Forward jump where `self.next` already holds `target_my - 1`.
        if self.next_loaded && self.curr_my.is_some_and(|m| m + 2 == target_my) {
            self.save_last_row(true);
            self.next_loaded = false;
        }
        while self.stream_next_my < target_my {
            let my = self.stream_next_my;
            let need_prev = self.layout.needs_vertical_neighbor && my + 1 == target_my;
            self.decode_mcu_row(my, false, need_prev)?;
            if need_prev {
                self.save_last_row(false);
            }
            self.stream_next_my += 1;
        }
        if self.layout.needs_vertical_neighbor && self.curr_my.is_some_and(|m| m + 1 == target_my) && !self.next_loaded {
            self.save_last_row(false);
        }
        self.decode_mcu_row(target_my, false, true)?;
        self.curr_my = Some(target_my);
        self.stream_next_my = target_my + 1;
        self.next_loaded = false;
        if self.layout.needs_vertical_neighbor && target_my + 1 < self.header.mcuy {
            self.decode_mcu_row(target_my + 1, true, true)?;
            self.next_loaded = true;
            self.stream_next_my = target_my + 2;
        }
        Ok(())
    }

    /// Reads a band-major pixel window `(x, y, w, h)` of `bands` (1-based) at this reader's scale
    /// into `out` (length `w * h * bands.len()`).
    fn read_window_into(&mut self, x: usize, y: usize, w: usize, h: usize, bands: &[usize], out: &mut [u8]) -> Result<()> {
        let win_n = w * h;
        let n_comps = self.header.comps.len();
        let color = self.header.color;
        let out_width = self.layout.out_width;
        let mcu_out_h = self.layout.mcu_out_h;
        let min_dct = self.layout.min_dct;

        for out_r in 0..h {
            let gy = y + out_r;
            let my = gy / mcu_out_h;
            self.ensure_mcu_row(my)?;

            // Upsample each component into its row slice (borrowing `curr` directly when 1x1).
            for ci in 0..n_comps {
                let cs = &self.layout.comps[ci];
                let prev = if self.layout.needs_vertical_neighbor { self.prev_last[ci].as_slice() } else { &[] };
                let curr = self.curr[ci].as_slice();
                let next = if self.layout.needs_vertical_neighbor { self.next[ci].as_slice() } else { &[] };
                upsample_mcu_row(cs, min_dct, my, gy, out_width, prev, curr, next, &mut self.row_bufs[ci], &mut self.upsample_scratch);
            }
            let dst_off = out_r * w;
            if n_comps == 3 && color == Color::Rgb {
                let (cy, cb, cr) = (&self.row_bufs[0][x..x + w], &self.row_bufs[1][x..x + w], &self.row_bufs[2][x..x + w]);
                if bands == [1, 2, 3] {
                    let (r_band, rest) = out.split_at_mut(win_n);
                    let (g_band, b_band) = rest.split_at_mut(win_n);
                    let r_dst = &mut r_band[dst_off..dst_off + w];
                    let g_dst = &mut g_band[dst_off..dst_off + w];
                    let b_dst = &mut b_band[dst_off..dst_off + w];
                    for dx in 0..w {
                        let rgb = ycc(cy[dx], cb[dx], cr[dx]);
                        r_dst[dx] = rgb[0];
                        g_dst[dx] = rgb[1];
                        b_dst[dx] = rgb[2];
                    }
                } else {
                    for dx in 0..w {
                        let rgb = ycc(cy[dx], cb[dx], cr[dx]);
                        for (bi, &b1) in bands.iter().enumerate() {
                            out[bi * win_n + dst_off + dx] = rgb[b1 - 1];
                        }
                    }
                }
            } else {
                for (bi, &b1) in bands.iter().enumerate() {
                    out[bi * win_n + dst_off..bi * win_n + dst_off + w].copy_from_slice(&self.row_bufs[b1 - 1][x..x + w]);
                }
            }
        }
        Ok(())
    }
}

/// Upsamples row `gy` of component `cs` from the rolling MCU-row buffers into `buf` (`out_width` samples).
#[allow(clippy::too_many_arguments)]
fn upsample_mcu_row(
    cs: &CompScale,
    min_dct: usize,
    my: usize,
    gy: usize,
    out_width: usize,
    prev_last: &[u8],
    curr: &[u8],
    next: &[u8],
    buf: &mut [u8],
    scratch: &mut Vec<u8>,
) {
    let (w, h, hs, vs, stride, rows_per_mcu) = (cs.comp_w, cs.comp_h, cs.hs, cs.vs, cs.stride, cs.rows_per_mcu);
    let r = gy / vs;
    if r >= h {
        buf.fill(0);
        return;
    }
    let base = my * rows_per_mcu;
    let row = |req: isize| -> &[u8] {
        let clamped = req.clamp(0, h as isize - 1) as usize;
        if clamped < base {
            &prev_last[..w]
        } else if clamped >= base + rows_per_mcu {
            &next[..w]
        } else {
            let local = clamped - base;
            &curr[local * stride..local * stride + w]
        }
    };
    if (hs, vs) == (1, 1) && w >= out_width {
        buf.copy_from_slice(&row(r as isize)[..out_width]);
        return;
    }
    let full = w * hs;
    let n = out_width.min(full);
    buf[n..].fill(0);
    let o: &mut [u8] = if n == full {
        &mut buf[..n]
    } else {
        scratch.clear();
        scratch.resize(full, 0);
        scratch
    };
    // libjpeg-turbo (`jdsample.c`) disables fancy upsampling for the entire frame when
    // `min_DCT_scaled_size == 1` (the 1/8 overview).
    let fancy = min_dct > 1 && w > 2;
    match (hs, vs) {
        (1, 1) => o.copy_from_slice(row(r as isize)),
        (2, 1) if fancy => {
            let i = row(r as isize);
            o[0] = i[0];
            o[1] = ((i[0] as u32 * 3 + i[1] as u32 + 2) >> 2) as u8;
            let neighbours = i.iter().zip(&i[1..]).zip(&i[2..]);
            for (o, ((&a, &b), &c)) in o[2..2 * w - 2].as_chunks_mut::<2>().0.iter_mut().zip(neighbours) {
                let v = b as u32 * 3;
                *o = [((v + a as u32 + 1) >> 2) as u8, ((v + c as u32 + 2) >> 2) as u8];
            }
            o[2 * w - 2] = ((i[w - 1] as u32 * 3 + i[w - 2] as u32 + 1) >> 2) as u8;
            o[2 * w - 1] = i[w - 1];
        }
        (2, 2) if fancy => {
            let i0 = row(r as isize);
            let i1 = row(if gy.is_multiple_of(2) { r as isize - 1 } else { r as isize + 1 });
            let sum = |x: usize| i0[x] as u32 * 3 + i1[x] as u32;
            let first = sum(0);
            let (mut last, mut this) = (first, sum(1));
            o[0] = ((first * 4 + 8) >> 4) as u8;
            o[1] = ((first * 3 + this + 7) >> 4) as u8;
            for (o, (&a, &b)) in o[2..2 * w - 2].as_chunks_mut::<2>().0.iter_mut().zip(i0[2..].iter().zip(&i1[2..])) {
                let next_s = a as u32 * 3 + b as u32;
                *o = [((this * 3 + last + 8) >> 4) as u8, ((this * 3 + next_s + 7) >> 4) as u8];
                (last, this) = (this, next_s);
            }
            o[2 * w - 2] = ((this * 3 + last + 8) >> 4) as u8;
            o[2 * w - 1] = ((this * 4 + 7) >> 4) as u8;
        }
        (1, 2) if min_dct > 1 => {
            let i0 = row(r as isize);
            let (i1, bias) = if gy.is_multiple_of(2) { (row(r as isize - 1), 1) } else { (row(r as isize + 1), 2) };
            for (o, (a, b)) in o.iter_mut().zip(i0.iter().zip(i1)) {
                *o = ((*a as u32 * 3 + *b as u32 + bias) >> 2) as u8;
            }
        }
        _ => {
            for (o, v) in o.chunks_exact_mut(hs).zip(row(r as isize)) {
                o.fill(*v);
            }
        }
    }
    if n < full {
        buf[..n].copy_from_slice(&scratch[..n]);
    }
}

/// Decodes a baseline or progressive JPEG byte slice whole into an interleaved [`Image`] using
/// the row-streaming decoder without copying the compressed input bytes.
fn decode_streaming_bytes(b: &[u8], color: Color) -> Result<Image> {
    let mut handle = SourceHandle::Slice(b);
    let header = JpegHeader::parse_handle(&mut handle, color)?;
    let (w, h, n) = (header.width, header.height, header.components);
    // Reserve the full output image fallibly before indexing/opening scans so a scanless header
    // declaring an unallocatable frame returns a typed resource refusal instead of falling back.
    let mut data = zeroed(&[w, h, n], "a JPEG image")?;
    let (mut reader, _) = JpegStreamReader::open_handle(handle, &header, None, 1)?;
    let mcu_out_h = reader.layout.mcu_out_h;
    let min_dct = reader.layout.min_dct;
    let resolved_color = header.color;
    for gy in 0..h {
        let my = gy / mcu_out_h;
        reader.ensure_mcu_row(my)?;
        for ci in 0..n {
            let cs = &reader.layout.comps[ci];
            let prev = if reader.layout.needs_vertical_neighbor { reader.prev_last[ci].as_slice() } else { &[] };
            let curr = reader.curr[ci].as_slice();
            let next = if reader.layout.needs_vertical_neighbor { reader.next[ci].as_slice() } else { &[] };
            upsample_mcu_row(cs, min_dct, my, gy, w, prev, curr, next, &mut reader.row_bufs[ci], &mut reader.upsample_scratch);
        }
        let row_out = &mut data[gy * w * n..(gy + 1) * w * n];
        if n == 1 {
            row_out.copy_from_slice(&reader.row_bufs[0]);
        } else if n == 3 && resolved_color == Color::Rgb {
            let (cy, cb, cr) = (&reader.row_bufs[0], &reader.row_bufs[1], &reader.row_bufs[2]);
            for (px, ((&yv, &cbv), &crv)) in row_out.as_chunks_mut::<3>().0.iter_mut().zip(cy.iter().zip(cb).zip(cr)) {
                *px = ycc(yv, cbv, crv);
            }
        } else {
            for (ci, row) in reader.row_bufs.iter().enumerate() {
                for (o, &v) in row_out[ci..].iter_mut().step_by(n).zip(row.iter()) {
                    *o = v;
                }
            }
        }
    }
    Ok(Image { width: w, height: h, components: n, data })
}

/// Cached scan index plus active MCU-row decoder for a lazy JPEG [`crate::cog::WindowSource`].
pub(crate) struct LazyJpegState {
    source: JpegSource,
    header: JpegHeader,
    indexed_scans: Option<ScanIndex>,
    active: Option<JpegStreamReader<'static>>,
}

impl LazyJpegState {
    pub(crate) fn new(source: JpegSource, header: JpegHeader) -> Self {
        Self { source, header, indexed_scans: None, active: None }
    }

    pub(crate) fn read_window(&mut self, scale_denom: usize, x: usize, y: usize, w: usize, h: usize, bands: &[usize]) -> Result<Vec<u8>> {
        // Allocate the requested window buffer fallibly before opening/validating the scan stream
        // so a scanless frame declaring an unallocatable size fails with a resource refusal.
        let win_n = crate::dataset::fallible::len(&[w, h], "the JPEG window").map_err(|e| DecodeError::Resource(e.to_string()))?;
        let mut out = zeroed(&[win_n, bands.len()], "the JPEG window")?;
        let need_open = self.active.as_ref().is_none_or(|r| r.scale_denom() != scale_denom);
        if need_open {
            let (reader, newly_indexed) = JpegStreamReader::open(&self.source, &self.header, self.indexed_scans.as_ref(), scale_denom)?;
            if let Some(idx) = newly_indexed {
                self.indexed_scans = Some(idx);
            }
            self.active = Some(reader);
        }
        let res = self.active.as_mut().expect("opened above").read_window_into(x, y, w, h, bands, &mut out);
        if let Err(e) = res {
            self.active = None;
            return Err(e);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decoder's output stages as first written: the reference of the faster ones.
    mod reference {
        use super::super::*;

        /// libjpeg's slow-but-accurate integer IDCT (`jpeg_idct_islow`), with its output range limiting.
        pub(super) fn idct_islow(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
            const CONST_BITS: i32 = 13;
            const PASS1_BITS: i32 = 2;
            const F_0_298631336: i64 = 2446;
            const F_0_390180644: i64 = 3196;
            const F_0_541196100: i64 = 4433;
            const F_0_765366865: i64 = 6270;
            const F_0_899976223: i64 = 7373;
            const F_1_175875602: i64 = 9633;
            const F_1_501321110: i64 = 12299;
            const F_1_847759065: i64 = 15137;
            const F_1_961570560: i64 = 16069;
            const F_2_053119869: i64 = 16819;
            const F_2_562915447: i64 = 20995;
            const F_3_072711026: i64 = 25172;
            let descale = |x: i64, n: i32| (x + (1i64 << (n - 1))) >> n;
            // The even and odd parts of a one-dimensional IDCT of `x` (0 to 7).
            let butterfly = |x: [i64; 8]| -> [i64; 8] {
                let (z2, z3) = (x[2], x[6]);
                let z1 = (z2 + z3) * F_0_541196100;
                let tmp2 = z1 + z3 * -F_1_847759065;
                let tmp3 = z1 + z2 * F_0_765366865;
                let tmp0 = (x[0] + x[4]) << CONST_BITS;
                let tmp1 = (x[0] - x[4]) << CONST_BITS;
                let (tmp10, tmp13, tmp11, tmp12) = (tmp0 + tmp3, tmp0 - tmp3, tmp1 + tmp2, tmp1 - tmp2);
                let (mut t0, mut t1, mut t2, mut t3) = (x[7], x[5], x[3], x[1]);
                let (z1, z2, z3, z4) = (t0 + t3, t1 + t2, t0 + t2, t1 + t3);
                let z5 = (z3 + z4) * F_1_175875602;
                t0 *= F_0_298631336;
                t1 *= F_2_053119869;
                t2 *= F_3_072711026;
                t3 *= F_1_501321110;
                let (z1, z2) = (z1 * -F_0_899976223, z2 * -F_2_562915447);
                let (z3, z4) = (z3 * -F_1_961570560 + z5, z4 * -F_0_390180644 + z5);
                t0 += z1 + z3;
                t1 += z2 + z4;
                t2 += z2 + z3;
                t3 += z1 + z4;
                [tmp10 + t3, tmp11 + t2, tmp12 + t1, tmp13 + t0, tmp13 - t0, tmp12 - t1, tmp11 - t2, tmp10 - t3]
            };
            let mut ws = [0i64; 64];
            for col in 0..8 {
                let x: [i64; 8] = std::array::from_fn(|r| coef[r * 8 + col] as i64 * q[r * 8 + col] as i64);
                let y = butterfly(x);
                for r in 0..8 {
                    ws[r * 8 + col] = descale(y[r], CONST_BITS - PASS1_BITS) as i32 as i64;
                }
            }
            for row in 0..8 {
                let x: [i64; 8] = std::array::from_fn(|c| ws[row * 8 + c]);
                let y = butterfly(x);
                for c in 0..8 {
                    out[row * stride + c] = range_limit(descale(y[c], CONST_BITS + PASS1_BITS + 3) as i32);
                }
            }
        }

        /// libjpeg's post-IDCT range limiting, as its table reads.
        pub(super) fn range_limit(v: i32) -> u8 {
            match v & 1023 {
                i @ 0..=127 => (i + 128) as u8,
                128..=511 => 255,
                512..=895 => 0,
                i => (i - 896) as u8,
            }
        }

        /// Upsamples the components to the image size (libjpeg's fancy upsampling) and converts colours.
        pub(super) fn output(width: usize, height: usize, comps: &[Component], color: Color) -> Result<Image> {
            let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
            let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
            let planes: Vec<Vec<u8>> =
                comps.iter().map(|c| upsample(c, hmax / c.h.max(1), vmax / c.v.max(1), width, height)).collect::<Result<_>>()?;
            let n = comps.len();
            let mut data = zeroed(&[width, height, n], "a JPEG image")?;
            for (k, p) in planes.iter().enumerate() {
                for (i, v) in p.iter().enumerate() {
                    data[i * n + k] = *v;
                }
            }
            if n == 3 && color == Color::Rgb {
                ycc_to_rgb(&mut data);
            }
            Ok(Image { width, height, components: n, data })
        }

        /// A component's samples at the image's size, `width` x `height`: copied, or upsampled by
        /// `hs` x `vs` as libjpeg does by default (`jdsample.c`: triangle filters for 2x1, 2x2 and 1x2,
        /// replication otherwise), its edge rows repeated beyond the image.
        fn upsample(c: &Component, hs: usize, vs: usize, width: usize, height: usize) -> Result<Vec<u8>> {
            let stride = c.bw * 8;
            let (w, h) = (c.w, c.hgt);
            // A row of the component, its index clamped to the rows it holds.
            let row = |r: isize| -> &[u8] {
                let r = r.clamp(0, h as isize - 1) as usize;
                &c.plane[r * stride..r * stride + w]
            };
            let mut out = zeroed(&[width, height], "a JPEG component")?;
            let mut put_row = |r: usize, vals: &[u8]| {
                if r < height {
                    let n = width.min(vals.len());
                    out[r * width..r * width + n].copy_from_slice(&vals[..n]);
                }
            };
            let fancy = w > 2;
            match (hs, vs) {
                (1, 1) => (0..h).for_each(|r| put_row(r, row(r as isize))),
                (2, 1) if fancy => {
                    for r in 0..h {
                        let i = row(r as isize);
                        let mut o = Vec::with_capacity(2 * w);
                        o.push(i[0]);
                        o.push(((i[0] as u32 * 3 + i[1] as u32 + 2) >> 2) as u8);
                        for x in 1..w - 1 {
                            let v = i[x] as u32 * 3;
                            o.push(((v + i[x - 1] as u32 + 1) >> 2) as u8);
                            o.push(((v + i[x + 1] as u32 + 2) >> 2) as u8);
                        }
                        o.push(((i[w - 1] as u32 * 3 + i[w - 2] as u32 + 1) >> 2) as u8);
                        o.push(i[w - 1]);
                        put_row(r, &o);
                    }
                }
                (2, 2) if fancy => {
                    for r in 0..h {
                        for v in 0..2 {
                            let i0 = row(r as isize);
                            let i1 = row(if v == 0 { r as isize - 1 } else { r as isize + 1 });
                            let sum = |x: usize| i0[x] as u32 * 3 + i1[x] as u32;
                            let mut o = Vec::with_capacity(2 * w);
                            let first = sum(0);
                            let (mut last, mut this) = (first, sum(1));
                            o.push(((first * 4 + 8) >> 4) as u8);
                            o.push(((first * 3 + this + 7) >> 4) as u8);
                            for x in 2..w {
                                let next = sum(x);
                                o.push(((this * 3 + last + 8) >> 4) as u8);
                                o.push(((this * 3 + next + 7) >> 4) as u8);
                                (last, this) = (this, next);
                            }
                            o.push(((this * 3 + last + 8) >> 4) as u8);
                            o.push(((this * 4 + 7) >> 4) as u8);
                            put_row(2 * r + v, &o);
                        }
                    }
                }
                (1, 2) => {
                    for r in 0..h {
                        for v in 0..2 {
                            let i0 = row(r as isize);
                            let i1 = row(if v == 0 { r as isize - 1 } else { r as isize + 1 });
                            let bias = if v == 0 { 1 } else { 2 };
                            let o: Vec<u8> = (0..w).map(|x| ((i0[x] as u32 * 3 + i1[x] as u32 + bias) >> 2) as u8).collect();
                            put_row(2 * r + v, &o);
                        }
                    }
                }
                _ => {
                    // Replication.
                    for r in 0..h {
                        let i = row(r as isize);
                        let o: Vec<u8> = i.iter().flat_map(|v| std::iter::repeat_n(*v, hs)).collect();
                        for k in 0..vs {
                            put_row(r * vs + k, &o);
                        }
                    }
                }
            }
            Ok(out)
        }

        /// Converts YCbCr samples to RGB in place, with libjpeg's fixed-point tables (`jdcolor.c`).
        pub(super) fn ycc_to_rgb(v: &mut [u8]) {
            const SCALEBITS: i32 = 16;
            const ONE_HALF: i32 = 1 << (SCALEBITS - 1);
            let fix = |x: f64| (x * (1i64 << SCALEBITS) as f64 + 0.5) as i32;
            let (cr_r, cb_b, cr_g, cb_g) = (fix(1.40200), fix(1.77200), fix(0.71414), fix(0.34414));
            for px in v.as_chunks_mut::<3>().0 {
                let y = px[0] as i32;
                let (cb, cr) = (px[1] as i32 - 128, px[2] as i32 - 128);
                let r = y + ((cr_r * cr + ONE_HALF) >> SCALEBITS);
                let g = y + ((-cb_g * cb + ONE_HALF - cr_g * cr) >> SCALEBITS);
                let b = y + ((cb_b * cb + ONE_HALF) >> SCALEBITS);
                px[0] = r.clamp(0, 255) as u8;
                px[1] = g.clamp(0, 255) as u8;
                px[2] = b.clamp(0, 255) as u8;
            }
        }
    }

    #[test]
    fn duplicate_frame_cannot_bypass_header_preflight() {
        let sof = |size: u16| {
            let mut raw = vec![0xff, 0xc0, 0, 11, 8];
            raw.extend_from_slice(&size.to_be_bytes());
            raw.extend_from_slice(&size.to_be_bytes());
            raw.extend_from_slice(&[1, 1, 0x11, 0]);
            raw
        };
        let stream = [vec![0xff, 0xd8], sof(1), sof(65535), vec![0xff, 0xd9]].concat();
        assert_eq!(frame_dimensions(&stream).unwrap(), (1, 1, 1));
        assert!(matches!(decode(&stream, Color::Raw), Err(super::DecodeError::InvalidData(e)) if e == "multiple JPEG frame headers"));
    }

    #[test]
    fn ycc_converts_as_libjpeg() {
        // Grey stays grey; saturated chroma, worked out with libjpeg's tables.
        assert_eq!([ycc(128, 128, 128), ycc(0, 0, 255), ycc(255, 255, 0)], [[128, 128, 128], [178, 0, 0], [76, 255, 255]]);
        // Every sample, as the arithmetic gives it.
        for y in 0..=255u8 {
            let mut theirs: Vec<u8> = (0..1 << 16).flat_map(|i: u32| [y, (i >> 8) as u8, i as u8]).collect();
            let ours: Vec<u8> = theirs.as_chunks::<3>().0.iter().flat_map(|p| ycc(p[0], p[1], p[2])).collect();
            reference::ycc_to_rgb(&mut theirs);
            assert_eq!(ours, theirs, "Y {y}");
        }
    }

    #[test]
    fn range_limit_follows_libjpegs_table() {
        assert_eq!([-129, -128, 0, 127, 128, 511, 512].map(range_limit), [0, 0, 128, 255, 255, 255, 0]);
        // Every residue modulo 1024, and the extremes a corrupt stream's coefficients can reach.
        for v in (-1024..1024).chain([i32::MIN, i32::MIN + 1, i32::MAX - 128, i32::MAX - 127, i32::MAX]) {
            assert_eq!(range_limit(v), reference::range_limit(v), "{v}");
        }
    }

    #[test]
    fn decodes_subsampled_and_restarted_streams() {
        // Images coded by another encoder, decoded within the rounding differences of another
        // decoder: every chroma subsampling libjpeg upsamples, with and without restart markers.
        let (w, h) = (37, 29);
        let rgb: Vec<u8> = (0..w * h).flat_map(|i| [(i * 7 % 256) as u8, (i / w * 8) as u8, (255 - i % w * 6) as u8]).collect();
        use jpeg_encoder::SamplingFactor as F;
        for (sampling, restart) in [(F::F_1_1, 0), (F::F_2_1, 3), (F::F_1_2, 0), (F::F_2_2, 1), (F::F_2_2, 0)] {
            let mut bytes = Vec::new();
            let mut enc = jpeg_encoder::Encoder::new(&mut bytes, 90);
            enc.set_sampling_factor(sampling);
            if restart > 0 {
                enc.set_restart_interval(restart);
            }
            enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();
            let ours = decode(&bytes, Color::Auto).unwrap();
            assert_eq!((ours.width, ours.height, ours.components), (w, h, 3));
            let mut other = jpeg_decoder::Decoder::new(std::io::Cursor::new(&bytes));
            let theirs = other.decode().unwrap();
            let max = ours.data.iter().zip(&theirs).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
            assert!(max <= 4, "{sampling:?}, restart {restart}: differs by {max}");
        }
        // Grey.
        let grey: Vec<u8> = (0..w * h).map(|i| (i * 3 % 256) as u8).collect();
        let mut bytes = Vec::new();
        jpeg_encoder::Encoder::new(&mut bytes, 75).encode(&grey, w as u16, h as u16, jpeg_encoder::ColorType::Luma).unwrap();
        let ours = decode_file(&bytes).unwrap();
        assert_eq!((ours.width, ours.height, ours.components), (w, h, 1));
    }

    /// A table with more codes of one length than fit in that many bits is an error, not a panic.
    #[test]
    fn overfull_huffman_table_is_an_error() {
        let mut counts = [0u8; 16];
        counts[0] = 2;
        assert!(Huffman::new(&counts, vec![0, 1]).is_ok());
        counts[0] = 3;
        assert!(Huffman::new(&counts, vec![0, 1, 2]).is_err());
    }

    /// A scan naming a Huffman table beyond JPEG's four is an error, not a panic.
    #[test]
    fn scan_with_an_invalid_table_selector_is_an_error() {
        let mut bytes = Vec::new();
        jpeg_encoder::Encoder::new(&mut bytes, 75).encode(&[128; 64], 8, 8, jpeg_encoder::ColorType::Luma).unwrap();
        assert!(decode(&bytes, Color::Auto).is_ok());
        // SOS: the marker, its length, the component count, then each component and its tables.
        let sos = bytes.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
        bytes[sos + 6] = 0x44;
        let err = decode(&bytes, Color::Auto).err().unwrap();
        assert!(matches!(&err, super::DecodeError::InvalidData(message) if message.contains("selector")), "{err}");
    }

    /// Pseudo-random bytes from `seed`.
    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..n)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (state >> 56) as u8
            })
            .collect()
    }

    /// The IDCT, with libjpeg's shortcuts for columns and rows without AC terms, gives the full
    /// transform's samples: on blocks of every sparsity, coefficients as far out of range as a
    /// stream can code included.
    #[test]
    fn idct_shortcuts_give_the_full_transform() {
        for seed in 0..4000u64 {
            let bytes = noise(64 * 3 + 64, seed);
            let mut coef = [0i32; 64];
            let mut q = [0u16; 64];
            for i in 0..64 {
                // Most coefficients zero, the more so the higher the seed's class.
                let keep = bytes[192 + i] as u64 % 8 < (seed % 8);
                let v = i16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]) as i32;
                coef[i] = match seed % 5 {
                    _ if !keep && i > 0 => 0,
                    0 => v,
                    1 => v % 64,
                    // A DC term as far out as its wrapping predictor reaches.
                    2 if i == 0 => v.wrapping_mul(70_000),
                    _ => v % 8,
                };
                q[i] = if seed % 3 == 0 { u16::from_le_bytes([bytes[128 + i], bytes[i]]) } else { 1 + bytes[128 + i] as u16 % 32 };
            }
            let (mut ours, mut theirs) = ([0u8; 64], [0u8; 64]);
            idct_islow(&coef, &q, &mut ours, 8);
            reference::idct_islow(&coef, &q, &mut theirs, 8);
            assert_eq!(ours, theirs, "seed {seed}: {coef:?} {q:?}");
        }
    }

    /// The row-by-row output stage gives the image the plane-by-plane one gives: every sampling
    /// factor of up to four components (those libjpeg upsamples, those it replicates, and ratios
    /// that do not divide), images narrower and shorter than an MCU, raw and YCbCr colour.
    #[test]
    fn output_rows_match_the_whole_planes() {
        let sizes: [(usize, usize); 8] = [(1, 1), (2, 3), (3, 2), (5, 7), (16, 16), (17, 9), (37, 29), (64, 33)];
        let factors = [1, 2, 3, 4];
        let mut seed = 0;
        for &(width, height) in &sizes {
            for &h0 in &factors {
                for &v0 in &factors {
                    for n in 1..=4usize {
                        // The first component at (h0, v0), the others at 1x1, or at 2x1 for the
                        // fourth, so that some frames mix several upsamplings.
                        let fs: Vec<(usize, usize)> = (0..n)
                            .map(|k| match k {
                                0 => (h0, v0),
                                3 => (2, 1),
                                _ => (1, 1),
                            })
                            .collect();
                        let hmax = fs.iter().map(|f| f.0).max().unwrap();
                        let vmax = fs.iter().map(|f| f.1).max().unwrap();
                        let (mcux, mcuy) = (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax));
                        let comps: Vec<Component> = fs
                            .iter()
                            .enumerate()
                            .map(|(k, &(h, v))| {
                                seed += 1;
                                let (bw, bh) = (mcux * h, mcuy * v);
                                let (w, hgt) = ((width * h).div_ceil(hmax), (height * v).div_ceil(vmax));
                                Component { id: k as u8, h, v, tq: 0, bw, bh, w, hgt, plane: noise(bw * 8 * bh * 8, seed) }
                            })
                            .collect();
                        for color in [Color::Raw, Color::Rgb] {
                            let ours = output(width, height, &comps, color).unwrap();
                            let theirs = reference::output(width, height, &comps, color).unwrap();
                            assert_eq!(ours.data, theirs.data, "{width}x{height}, factors {fs:?}, {color:?}");
                        }
                    }
                }
            }
        }
        // Streams of another encoder, every subsampling it writes, decoded whole.
        let (w, h) = (45usize, 31usize);
        let rgb = noise(w * h * 3, 7);
        use jpeg_encoder::SamplingFactor as F;
        for sampling in [F::F_1_1, F::F_2_1, F::F_1_2, F::F_2_2, F::F_4_1, F::F_4_2, F::F_1_4, F::F_2_4] {
            let mut bytes = Vec::new();
            let mut enc = jpeg_encoder::Encoder::new(&mut bytes, 85);
            enc.set_sampling_factor(sampling);
            enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();
            for color in [Color::Raw, Color::Rgb] {
                let (width, height, comps, color) = decode_frame(&bytes, color).unwrap();
                let theirs = reference::output(width, height, &comps, color).unwrap();
                assert_eq!(decode(&bytes, color).unwrap().data, theirs.data, "{sampling:?}, {color:?}");
            }
        }
    }

    #[test]
    fn dc_only_block_is_flat() {
        let mut coef = [0i32; 64];
        coef[0] = 80; // with a quantizer of 1: 80 / 8 = 10 above the centre
        let mut out = [0u8; 64];
        idct_islow(&coef, &[1; 64], &mut out, 8);
        assert!(out.iter().all(|v| *v == 138));
        let mut out4 = [0u8; 16];
        idct_4x4(&coef, &[1; 64], &mut out4, 4);
        assert!(out4.iter().all(|v| *v == 138));
        let mut out2 = [0u8; 4];
        idct_2x2(&coef, &[1; 64], &mut out2, 2);
        assert!(out2.iter().all(|v| *v == 138));
        let mut out1 = [0u8; 1];
        idct_1x1(&coef, &[1; 64], &mut out1);
        assert_eq!(out1, [138]);
    }

    /// GDAL 3.13.3 overview dimensions and thresholds (`JPGDatasetCommon::InitInternalOverviews`):
    /// `denom` in `[2, 4, 8]` included iff `width / denom >= 128 || height / denom >= 128`, with
    /// sizes `ceil(width / denom) x ceil(height / denom)`.
    #[test]
    fn gdal_overview_dimensions_and_thresholds() {
        assert_eq!(gdal_overviews(255, 255), vec![]);
        assert_eq!(gdal_overviews(256, 255), vec![(2, 128, 128)]);
        assert_eq!(gdal_overviews(254, 256), vec![(2, 127, 128)]);
        assert_eq!(gdal_overviews(511, 511), vec![(2, 256, 256)]);
        assert_eq!(gdal_overviews(512, 511), vec![(2, 256, 256), (4, 128, 128)]);
        assert_eq!(gdal_overviews(1023, 1023), vec![(2, 512, 512), (4, 256, 256)]);
        assert_eq!(gdal_overviews(1024, 1023), vec![(2, 512, 512), (4, 256, 256), (8, 128, 128)]);
        assert_eq!(gdal_overviews(1024, 1), vec![(2, 512, 1), (4, 256, 1), (8, 128, 1)]);
        assert_eq!(gdal_overviews(2600, 1800), vec![(2, 1300, 900), (4, 650, 450), (8, 325, 225)]);
        assert_eq!(gdal_overviews(2601, 1801), vec![(2, 1301, 901), (4, 651, 451), (8, 326, 226)]);
        assert_eq!(gdal_overviews(2607, 1807), vec![(2, 1304, 904), (4, 652, 452), (8, 326, 226)]);
    }

    /// Streaming MCU-row decoding matches whole-image decoding bit-for-bit across all standard
    /// subsampling modes, restart intervals, odd dimensions, forward/backward/single-band windows,
    /// and both baseline and progressive streams (including DCT-scaled 1/2, 1/4, 1/8 overviews).
    #[test]
    fn streaming_baseline_and_progressive_match_full_decode_and_overviews() {
        let (w, h) = (131usize, 93usize);
        let rgb: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                [((x * 5 + y * 3) % 256) as u8, ((x * 2 + y * 7 + 40) % 256) as u8, (255 - (x * 3 + y * 11) % 256) as u8]
            })
            .collect();
        use jpeg_encoder::SamplingFactor as F;
        for (sampling, restart) in [(F::F_1_1, 0), (F::F_2_1, 3), (F::F_1_2, 0), (F::F_2_2, 0), (F::F_2_2, 5)] {
            let mut base_bytes = Vec::new();
            let mut enc = jpeg_encoder::Encoder::new(&mut base_bytes, 85);
            enc.set_sampling_factor(sampling);
            if restart > 0 {
                enc.set_restart_interval(restart);
            }
            enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();

            let mut prog_bytes = Vec::new();
            let mut enc = jpeg_encoder::Encoder::new(&mut prog_bytes, 85);
            enc.set_sampling_factor(sampling);
            enc.set_progressive(true);
            if restart > 0 {
                enc.set_restart_interval(restart);
            }
            enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();

            let whole = decode(&base_bytes, Color::Auto).unwrap();
            let base_src = JpegSource::Bytes(Arc::new(base_bytes));
            let base_hdr = JpegHeader::parse(&base_src, Color::Auto).unwrap();
            assert!(!base_hdr.progressive);
            let mut base_state = LazyJpegState::new(base_src, base_hdr);

            let prog_src = JpegSource::Bytes(Arc::new(prog_bytes));
            let prog_hdr = JpegHeader::parse(&prog_src, Color::Auto).unwrap();
            assert!(prog_hdr.progressive);
            let mut prog_state = LazyJpegState::new(prog_src, prog_hdr);

            // Full-resolution baseline streaming matches whole decode bit-for-bit, and progressive
            // matches baseline bit-for-bit (same quantization tables & DCT coefficients).
            let base_full = base_state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap();
            let prog_full = prog_state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap();
            for b in 0..3 {
                for i in 0..w * h {
                    assert_eq!(base_full[b * w * h + i], whole.data[i * 3 + b], "{sampling:?} r={restart} b={b} i={i}");
                }
            }
            assert_eq!(prog_full, base_full, "progressive vs baseline full-res {sampling:?} r={restart}");

            // Windows in forward, bottom, backward, and single-band order.
            for (x, y, ww, wh, bands) in [
                (0, 0, 17, 15, &[1, 2, 3][..]),
                (50, 40, 33, 25, &[1, 2, 3][..]),
                (w - 19, h - 17, 19, 17, &[2][..]),
                (13, 11, 29, 23, &[3, 1][..]), // backward seek + reordered bands
            ] {
                let bw = base_state.read_window(1, x, y, ww, wh, bands).unwrap();
                let pw = prog_state.read_window(1, x, y, ww, wh, bands).unwrap();
                assert_eq!(pw, bw, "prog vs base window ({x},{y},{ww},{wh}) {sampling:?}");
                for (bi, &b1) in bands.iter().enumerate() {
                    for r in 0..wh {
                        for c in 0..ww {
                            assert_eq!(
                                bw[bi * ww * wh + r * ww + c],
                                whole.data[((y + r) * w + (x + c)) * 3 + (b1 - 1)],
                                "window ({x},{y},{ww},{wh}) b={b1} ({c},{r}) {sampling:?}"
                            );
                        }
                    }
                }
            }

            // DCT-scaled 1/2, 1/4, 1/8 levels: progressive matches baseline bit-for-bit, and
            // sub-windows match full scaled reads bit-for-bit.
            for denom in [2usize, 4, 8] {
                let (ow, oh) = (w.div_ceil(denom), h.div_ceil(denom));
                let bo = base_state.read_window(denom, 0, 0, ow, oh, &[1, 2, 3]).unwrap();
                let po = prog_state.read_window(denom, 0, 0, ow, oh, &[1, 2, 3]).unwrap();
                assert_eq!(po, bo, "prog vs base scale 1/{denom} {sampling:?}");
                let (sx, sy, sw, sh) = (ow / 3, oh / 3, (ow / 2).max(1), (oh / 2).max(1));
                let sub = prog_state.read_window(denom, sx, sy, sw, sh, &[2]).unwrap();
                for r in 0..sh {
                    for c in 0..sw {
                        assert_eq!(sub[r * sw + c], bo[ow * oh + (sy + r) * ow + (sx + c)], "scale 1/{denom} subwin");
                    }
                }
            }
        }
    }

    /// 4-component (CMYK / Adobe YCCK) streams are left as `Unsupported` by the streaming path so
    /// progressive files keep the `jpeg-decoder` route (including Adobe YCCK conversion).
    #[test]
    fn progressive_four_component_ycck_falls_back_to_jpeg_decoder() {
        let (w, h) = (24usize, 20usize);
        let cmyk: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                [((x * 9) % 256) as u8, ((y * 11) % 256) as u8, (((x + y) * 7) % 256) as u8, ((255 - x * 5) % 256) as u8]
            })
            .collect();
        for color_type in [jpeg_encoder::ColorType::CmykAsYcck, jpeg_encoder::ColorType::Cmyk] {
            let mut bytes = Vec::new();
            let mut enc = jpeg_encoder::Encoder::new(&mut bytes, 85);
            enc.set_progressive(true);
            enc.encode(&cmyk, w as u16, h as u16, color_type).unwrap();

            let src = JpegSource::Bytes(Arc::new(bytes.clone()));
            let err = JpegHeader::parse(&src, Color::Auto).unwrap_err();
            assert!(is_unsupported(&err), "{color_type:?}: expected Unsupported, got {err}");

            let ours = decode_file(&bytes).unwrap();
            let mut dec = jpeg_decoder::Decoder::new(std::io::Cursor::new(&bytes));
            let theirs = dec.decode().unwrap();
            assert_eq!((ours.width, ours.height, ours.components), (w, h, 4), "{color_type:?}");
            assert_eq!(ours.data, theirs, "{color_type:?}: decode_file must match jpeg-decoder");
        }
    }

    /// A scanless JPEG parses its frame header lazily and checks window allocation before failing
    /// with `"no JPEG scan"`.
    #[test]
    fn scanless_frame_header_defers_no_scan_error_until_after_window_allocation() {
        let small = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0, 0xff, 0xd9];
        let src = JpegSource::Bytes(Arc::new(small.to_vec()));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        assert_eq!((hdr.width, hdr.height, hdr.components), (8, 8, 1));
        let mut state = LazyJpegState::new(src, hdr);
        let err = state.read_window(1, 0, 0, 8, 8, &[1]).unwrap_err();
        assert!(matches!(err, DecodeError::InvalidData(ref m) if m == "no JPEG scan"), "{err}");

        let large = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0x80, 0x00, 0xff, 0xff, 1, 1, 0x11, 0, 0xff, 0xd9];
        let src = JpegSource::Bytes(Arc::new(large.to_vec()));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        assert_eq!((hdr.width, hdr.height, hdr.components), (65535, 32768, 1));
        let mut state = LazyJpegState::new(src, hdr);
        let err = state.read_window(1, 0, 0, usize::MAX, 2, &[1]).unwrap_err();
        assert!(is_resource_refusal(&err), "expected resource refusal, got {err}");
    }

    /// Minimal DC-only Huffman JPEG builder for constructing custom sampling factors and
    /// multi-scan DQT redefinition streams in tests.
    fn build_dc_only_jpeg(
        (w, h): (usize, usize),
        (yh, yv): (usize, usize),
        separate_scans: bool,
        (q_y, q_chroma): (u8, u8),
        block_dc: impl Fn(usize, usize, usize) -> i32,
    ) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8];
        let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
            out.push(0xff);
            out.push(marker);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        };
        // JFIF APP0
        seg(&mut out, 0xe0, b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00");
        // Initial DQT slot 0 = q_y
        let mut dqt0 = vec![0u8];
        dqt0.resize(65, q_y);
        seg(&mut out, 0xdb, &dqt0);
        // SOF0: 3 components, all referencing quantization table slot 0
        let mut sof0 = vec![8u8];
        sof0.extend_from_slice(&(h as u16).to_be_bytes());
        sof0.extend_from_slice(&(w as u16).to_be_bytes());
        sof0.push(3);
        sof0.extend_from_slice(&[1, ((yh as u8) << 4) | (yv as u8), 0, 2, 0x11, 0, 3, 0x11, 0]);
        seg(&mut out, 0xc0, &sof0);
        // Minimal DC table (12 symbols 0..=11 all at length 4) and AC table (EOB 0x00 at length 1).
        let mut dht_dc = vec![0u8; 1 + 16 + 12];
        dht_dc[0] = 0x00;
        dht_dc[4] = 12;
        for i in 0..12u8 {
            dht_dc[17 + i as usize] = i;
        }
        seg(&mut out, 0xc4, &dht_dc);
        let mut dht_ac = vec![0u8; 1 + 16 + 1];
        dht_ac[0] = 0x10;
        dht_ac[1] = 1;
        dht_ac[17] = 0x00;
        seg(&mut out, 0xc4, &dht_ac);

        struct BitWriter {
            buf: Vec<u8>,
            acc: u8,
            nbits: u8,
        }
        impl BitWriter {
            fn new() -> Self {
                Self { buf: Vec::new(), acc: 0, nbits: 0 }
            }
            fn write(&mut self, val: u32, n: u8) {
                for i in (0..n).rev() {
                    self.acc = (self.acc << 1) | (((val >> i) & 1) as u8);
                    self.nbits += 1;
                    if self.nbits == 8 {
                        self.buf.push(self.acc);
                        if self.acc == 0xff {
                            self.buf.push(0x00);
                        }
                        self.acc = 0;
                        self.nbits = 0;
                    }
                }
            }
            fn encode_dc(&mut self, diff: i32) {
                let s = if diff == 0 { 0u8 } else { (32 - diff.unsigned_abs().leading_zeros()) as u8 };
                self.write(s as u32, 4);
                if s > 0 {
                    let v = if diff > 0 { diff as u32 } else { (diff + (1 << s) - 1) as u32 };
                    self.write(v, s);
                }
                self.write(0, 1); // AC EOB
            }
            fn finish(mut self) -> Vec<u8> {
                if self.nbits > 0 {
                    let pad = 8 - self.nbits;
                    self.write((1u32 << pad) - 1, pad);
                }
                self.buf
            }
        }

        let mcux = w.div_ceil(8 * yh);
        let mcuy = h.div_ceil(8 * yv);
        if separate_scans {
            for ci in 0..3usize {
                if ci == 1 && q_chroma != q_y {
                    let mut dqt_next = vec![0u8];
                    dqt_next.resize(65, q_chroma);
                    seg(&mut out, 0xdb, &dqt_next);
                }
                seg(&mut out, 0xda, &[1, (ci + 1) as u8, 0x00, 0, 63, 0]);
                let (ch, cv) = if ci == 0 { (yh, yv) } else { (1, 1) };
                let bw = (w * ch).div_ceil(yh).div_ceil(8);
                let bh = (h * cv).div_ceil(yv).div_ceil(8);
                let mut bits = BitWriter::new();
                let mut pred = 0i32;
                for by in 0..bh {
                    for bx in 0..bw {
                        let dc = block_dc(ci, bx, by);
                        bits.encode_dc(dc - pred);
                        pred = dc;
                    }
                }
                out.extend_from_slice(&bits.finish());
            }
        } else {
            seg(&mut out, 0xda, &[3, 1, 0x00, 2, 0x00, 3, 0x00, 0, 63, 0]);
            let mut bits = BitWriter::new();
            let mut pred = [0i32; 3];
            for my in 0..mcuy {
                for mx in 0..mcux {
                    for v in 0..yv {
                        for hh in 0..yh {
                            let dc = block_dc(0, mx * yh + hh, my * yv + v);
                            bits.encode_dc(dc - pred[0]);
                            pred[0] = dc;
                        }
                    }
                    for ci in [1usize, 2] {
                        let dc = block_dc(ci, mx, my);
                        bits.encode_dc(dc - pred[ci]);
                        pred[ci] = dc;
                    }
                }
            }
            out.extend_from_slice(&bits.finish());
        }
        out.extend_from_slice(&[0xff, 0xd9]);
        out
    }

    /// In a sequential multi-scan JPEG where DQT redefines slot 0 between component scans, each
    /// component keeps the quantization table active when it first appeared in a scan (matching
    /// libjpeg-turbo's `latch_quant_tables` and the eager decoder).
    #[test]
    fn sequential_multiscan_redefined_dqt_preserves_first_component_table() {
        let (w, h) = (16usize, 16usize);
        // Slot 0 starts with DC quantizer 1 for Y (DC=80 -> 128 + 10 = 138, NOT 148),
        // then is redefined to DC quantizer 2 before Cb (DC=40 -> 138) and Cr (DC=-40 -> 118).
        let bytes = build_dc_only_jpeg((w, h), (1, 1), true, (1, 2), |ci, _, _| match ci {
            0 => 80,
            1 => 40,
            _ => -40,
        });

        for color in [Color::Raw, Color::Auto] {
            let eager = decode(&bytes, color).unwrap();
            let src = JpegSource::Bytes(Arc::new(bytes.clone()));
            let hdr = JpegHeader::parse(&src, color).unwrap();
            let mut state = LazyJpegState::new(src, hdr);
            let lazy = state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap();
            for b in 0..3 {
                for i in 0..w * h {
                    assert_eq!(lazy[b * w * h + i], eager.data[i * 3 + b], "{color:?} b={b} i={i}");
                }
            }
            if color == Color::Raw {
                assert!(lazy[..w * h].iter().all(|&v| v == 138), "Y must use initial q=1 (138, not 148)");
                assert!(lazy[w * h..2 * w * h].iter().all(|&v| v == 138), "Cb must use redefined q=2 (138)");
                assert!(lazy[2 * w * h..].iter().all(|&v| v == 118), "Cr must use redefined q=2 (118)");
                let half = state.read_window(2, 0, 0, w / 2, h / 2, &[1, 2, 3]).unwrap();
                let hn = (w / 2) * (h / 2);
                assert!(half[..hn].iter().all(|&v| v == 138));
                assert!(half[hn..2 * hn].iter().all(|&v| v == 138));
                assert!(half[2 * hn..].iter().all(|&v| v == 118));
            }
        }
    }

    /// Streams with more than `MAX_SCANS` SOS markers return a typed resource refusal from both
    /// lazy reads and `decode_file` (never retrying through `jpeg-decoder`).
    #[test]
    fn excessive_scan_count_returns_typed_resource_refusal() {
        for sof_marker in [0xc0u8, 0xc2u8] {
            let mut bytes = vec![0xff, 0xd8];
            let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
                out.push(0xff);
                out.push(marker);
                out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
                out.extend_from_slice(payload);
            };
            let mut dqt = vec![0u8];
            dqt.resize(65, 1);
            seg(&mut bytes, 0xdb, &dqt);
            // 8x8 3-component frame (single-component scans enter multi-scan indexing for both
            // sequential SOF0 and progressive SOF2).
            seg(&mut bytes, sof_marker, &[8, 0, 8, 0, 8, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
            // Minimal DC and AC Huffman tables (single 1-bit code 0 -> symbol 0)
            let mut dht_dc = vec![0x00u8; 18];
            dht_dc[1] = 1;
            seg(&mut bytes, 0xc4, &dht_dc);
            let mut dht_ac = vec![0u8; 18];
            dht_ac[0] = 0x10;
            dht_ac[1] = 1;
            seg(&mut bytes, 0xc4, &dht_ac);
            // Append MAX_SCANS + 1 valid SOS headers (each with a 1-byte zero entropy payload).
            let sos = if sof_marker == 0xc2 { [1, 1, 0x00, 0, 0, 0] } else { [1, 1, 0x00, 0, 63, 0] };
            for _ in 0..=MAX_SCANS {
                seg(&mut bytes, 0xda, &sos);
                bytes.push(0x00);
            }
            bytes.extend_from_slice(&[0xff, 0xd9]);

            let src = JpegSource::Bytes(Arc::new(bytes.clone()));
            let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
            let mut state = LazyJpegState::new(src, hdr);
            let err = state.read_window(1, 0, 0, 8, 8, &[1]).unwrap_err();
            assert!(is_resource_refusal(&err), "SOF 0x{sof_marker:02x} lazy: expected Resource, got {err}");

            let err = decode_file(&bytes).unwrap_err();
            assert!(is_resource_refusal(&err), "SOF 0x{sof_marker:02x} decode_file: expected Resource, got {err}");
        }
    }

    /// Unusual `(2x3, 1x1, 1x1)` sampling factors decode at all reduced scales (`1/2`, `1/4`,
    /// `1/8`) without truncating the vertical upsampling ratio or panicking, matching GDAL 3.13.3
    /// (libjpeg-turbo 3.x) pixel values.
    #[test]
    fn unusual_2x3_sampling_decodes_all_reduced_scales_without_panicking() {
        let (w, h) = (1024usize, 1024usize);
        let bytes = build_dc_only_jpeg((w, h), (2, 3), false, (1, 1), |ci, bx, by| match ci {
            0 => ((bx * 37 + by * 53) % 800) as i32 - 400,
            1 => {
                if by.is_multiple_of(2) {
                    -400
                } else {
                    400
                }
            }
            _ => {
                if bx.is_multiple_of(2) {
                    320
                } else {
                    -320
                }
            }
        });
        let src = JpegSource::Bytes(Arc::new(bytes));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut state = LazyJpegState::new(src, hdr);

        // Reference col 0 rows 0..8 from live GDAL 3.13.3 (libjpeg-turbo 3.x).
        let expected = [
            (2usize, [134u8, 134, 134, 134, 141, 141, 141, 141], [67u8, 67, 67, 67, 74, 74, 74, 74], [0u8, 0, 0, 0, 0, 0, 0, 0]),
            (4, [134, 134, 141, 141, 147, 147, 154, 154], [67, 67, 74, 74, 80, 80, 52, 52], [0, 0, 0, 0, 2, 2, 187, 187]),
            (8, [134, 141, 147, 154, 161, 167, 174, 180], [67, 74, 80, 52, 59, 65, 107, 113], [0, 0, 2, 187, 194, 200, 29, 35]),
        ];
        for (denom, exp_r, exp_g, exp_b) in expected {
            let (ow, oh) = (w.div_ceil(denom), h.div_ceil(denom));
            // Read past the first MCU row (where truncated vertical ratios previously panicked).
            let win_h = oh.min(32);
            let out = state.read_window(denom, 0, 0, ow, win_h, &[1, 2, 3]).unwrap();
            let plane = ow * win_h;
            let got_r: Vec<u8> = (0..8).map(|r| out[r * ow]).collect();
            let got_g: Vec<u8> = (0..8).map(|r| out[plane + r * ow]).collect();
            let got_b: Vec<u8> = (0..8).map(|r| out[2 * plane + r * ow]).collect();
            assert_eq!(got_r, exp_r, "2x3 scale 1/{denom} R");
            assert_eq!(got_g, exp_g, "2x3 scale 1/{denom} G");
            assert_eq!(got_b, exp_b, "2x3 scale 1/{denom} B");
        }
    }

    /// At `1/8` scale (`min_DCT_scaled_size == 1`), fancy upsampling is disabled frame-wide even
    /// for components whose own `DCT_scaled_size == 2` (such as chroma in `(2x4, 1x1, 1x1)`), while
    /// `1/4` scale (`min_DCT_scaled_size == 2`) keeps fancy 1x2 vertical interpolation (matching
    /// libjpeg-turbo `jdsample.c` and GDAL 3.13.3).
    #[test]
    fn one_eighth_scale_disables_fancy_upsampling_frame_wide() {
        let (w, h) = (1024usize, 1024usize);
        let bytes = build_dc_only_jpeg((w, h), (2, 4), false, (1, 1), |ci, bx, by| match ci {
            0 => ((bx * 37 + by * 53) % 800) as i32 - 400,
            1 => {
                if by.is_multiple_of(2) {
                    -400
                } else {
                    400
                }
            }
            _ => {
                if bx.is_multiple_of(2) {
                    320
                } else {
                    -320
                }
            }
        });
        let src = JpegSource::Bytes(Arc::new(bytes));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut state = LazyJpegState::new(src, hdr);

        // Reference col 0 rows 0..8 from live GDAL 3.13.3 (libjpeg-turbo 3.x):
        // At 1/4 scale row 7 has fancy vertical blending (G=78, B=54);
        // at 1/8 scale row 3 has NO blending with row 4 (G=87, B=9; row 4 jumps cleanly to G=59, B=194).
        let expected = [
            (2usize, [134u8, 134, 134, 134, 141, 141, 141, 141], [67u8, 67, 67, 67, 74, 74, 74, 74], [0u8, 0, 0, 0, 0, 0, 0, 0]),
            (4, [134, 134, 141, 141, 147, 147, 154, 154], [67, 67, 74, 74, 80, 80, 87, 78], [0, 0, 0, 0, 2, 2, 9, 54]),
            (8, [134, 141, 147, 154, 161, 167, 174, 180], [67, 74, 80, 87, 59, 65, 72, 78], [0, 0, 2, 9, 194, 200, 207, 213]),
        ];
        for (denom, exp_r, exp_g, exp_b) in expected {
            let (ow, oh) = (w.div_ceil(denom), h.div_ceil(denom));
            let win_h = oh.min(16);
            let out = state.read_window(denom, 0, 0, ow, win_h, &[1, 2, 3]).unwrap();
            let plane = ow * win_h;
            let got_r: Vec<u8> = (0..8).map(|r| out[r * ow]).collect();
            let got_g: Vec<u8> = (0..8).map(|r| out[plane + r * ow]).collect();
            let got_b: Vec<u8> = (0..8).map(|r| out[2 * plane + r * ow]).collect();
            assert_eq!(got_r, exp_r, "2x4 scale 1/{denom} R");
            assert_eq!(got_g, exp_g, "2x4 scale 1/{denom} G");
            assert_eq!(got_b, exp_b, "2x4 scale 1/{denom} B");
        }
    }

    /// `read_all_or_eof` loops across short reads and `Interrupted` errors until the destination
    /// buffer is full or EOF is reached, while propagating other I/O errors.
    #[test]
    fn read_all_or_eof_handles_short_reads_and_interrupts() {
        struct ShortReader {
            data: Vec<u8>,
            pos: usize,
            calls: usize,
            fail_at: Option<usize>,
        }
        impl Read for ShortReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if self.calls == 2 {
                    return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "EINTR"));
                }
                if self.fail_at == Some(self.calls) {
                    return Err(std::io::Error::other("disk error"));
                }
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = 1.min(buf.len()).min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        let mut r = ShortReader { data: vec![0xff, 0xd8, 0xff, 0x00, 0xab], pos: 0, calls: 0, fail_at: None };
        let mut dst = [0u8; 4];
        assert_eq!(read_all_or_eof(&mut r, &mut dst).unwrap(), 4);
        assert_eq!(dst, [0xff, 0xd8, 0xff, 0x00]);
        let mut tail = [0u8; 4];
        assert_eq!(read_all_or_eof(&mut r, &mut tail).unwrap(), 1);
        assert_eq!(tail[0], 0xab);

        let mut err_r = ShortReader { data: vec![1, 2, 3, 4], pos: 0, calls: 0, fail_at: Some(3) };
        let mut buf = [0u8; 4];
        assert!(read_all_or_eof(&mut err_r, &mut buf).is_err());
    }

    /// Referencing a quantization-table slot that was never defined by a DQT marker is rejected
    /// with an error on both single-scan and multi-scan streams (eager and lazy).
    #[test]
    fn undefined_dqt_slot_is_rejected() {
        let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
            out.push(0xff);
            out.push(marker);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        };
        let build = |single_scan: bool| {
            let mut out = vec![0xff, 0xd8];
            // Define only slot 0; leave slot 1 undefined.
            let mut dqt0 = vec![0u8];
            dqt0.resize(65, 1);
            seg(&mut out, 0xdb, &dqt0);
            if single_scan {
                // 8x8 grayscale referencing undefined slot 1.
                seg(&mut out, 0xc0, &[8, 0, 8, 0, 8, 1, 1, 0x11, 1]);
            } else {
                // 8x8 3-component: Y uses defined slot 0, Cb/Cr reference undefined slot 1.
                seg(&mut out, 0xc0, &[8, 0, 8, 0, 8, 3, 1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 1]);
            }
            let mut dht_dc = vec![0x00u8; 18];
            dht_dc[1] = 1;
            seg(&mut out, 0xc4, &dht_dc);
            let mut dht_ac = vec![0x00u8; 18];
            dht_ac[0] = 0x10;
            dht_ac[1] = 1;
            seg(&mut out, 0xc4, &dht_ac);
            if single_scan {
                seg(&mut out, 0xda, &[1, 1, 0x00, 0, 63, 0]);
                out.push(0x00);
            } else {
                for comp_id in 1u8..=3 {
                    seg(&mut out, 0xda, &[1, comp_id, 0x00, 0, 63, 0]);
                    out.push(0x00);
                }
            }
            out.extend_from_slice(&[0xff, 0xd9]);
            out
        };

        for single_scan in [true, false] {
            let bytes = build(single_scan);
            let src = JpegSource::Bytes(Arc::new(bytes.clone()));
            let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
            let mut state = LazyJpegState::new(src, hdr);
            assert!(state.read_window(1, 0, 0, 8, 8, &[1]).is_err(), "lazy single_scan={single_scan} must reject undefined DQT");
            assert!(decode(&bytes, Color::Auto).is_err(), "eager single_scan={single_scan} must reject undefined DQT");
        }
    }

    /// Builds a minimal grayscale progressive JPEG (`w x h`, multiples of 8) with unit quantizers,
    /// the given block DC values in raster order, and an optional all-zero AC scan `(ss, se, al)`.
    fn build_prog_gray_jpeg(w: usize, h: usize, dcs: &[i32], ac_scan: Option<(u8, u8, u8)>) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8];
        let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
            out.push(0xff);
            out.push(marker);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        };
        let mut dqt = vec![0u8];
        dqt.resize(65, 1);
        seg(&mut out, 0xdb, &dqt);
        seg(&mut out, 0xc2, &[8, (h >> 8) as u8, h as u8, (w >> 8) as u8, w as u8, 1, 1, 0x11, 0]);
        // DC Huffman table: 13 symbols (0..=12) with 4-bit codes.
        let mut dht_dc = vec![0x00u8; 17];
        dht_dc[4] = 13;
        dht_dc.extend(0u8..13);
        seg(&mut out, 0xc4, &dht_dc);
        // DC scan: Ss=0, Se=0, Ah=0, Al=0.
        seg(&mut out, 0xda, &[1, 1, 0x00, 0, 0, 0]);
        let write_bits = |bits: &[(u32, u8)]| -> Vec<u8> {
            let mut buf = Vec::new();
            let (mut acc, mut nbits) = (0u8, 0u8);
            for &(val, len) in bits {
                for i in (0..len).rev() {
                    acc = (acc << 1) | (((val >> i) & 1) as u8);
                    nbits += 1;
                    if nbits == 8 {
                        buf.push(acc);
                        if acc == 0xff {
                            buf.push(0x00);
                        }
                        acc = 0;
                        nbits = 0;
                    }
                }
            }
            if nbits > 0 {
                let pad = 8 - nbits;
                acc = (acc << pad) | ((1u8 << pad) - 1);
                buf.push(acc);
                if acc == 0xff {
                    buf.push(0x00);
                }
            }
            buf
        };
        let mut dc_bits = Vec::new();
        let mut pred = 0i32;
        for &dc in dcs {
            let diff = dc - pred;
            pred = dc;
            let s = if diff == 0 { 0u8 } else { (32 - diff.unsigned_abs().leading_zeros()) as u8 };
            dc_bits.push((s as u32, 4));
            if s > 0 {
                let v = if diff > 0 { diff as u32 } else { (diff + (1 << s) - 1) as u32 };
                dc_bits.push((v, s));
            }
        }
        out.extend_from_slice(&write_bits(&dc_bits));
        if let Some((ss, se, al)) = ac_scan {
            // AC Huffman table: single 1-bit code 0 -> 0x00 (EOB).
            let mut dht_ac = vec![0x00u8; 18];
            dht_ac[0] = 0x10;
            dht_ac[1] = 1;
            seg(&mut out, 0xc4, &dht_ac);
            seg(&mut out, 0xda, &[1, 1, 0x00, ss, se, al]);
            let ac_bits: Vec<(u32, u8)> = vec![(0, 1); dcs.len()];
            out.extend_from_slice(&write_bits(&ac_bits));
        }
        out.extend_from_slice(&[0xff, 0xd9]);
        out
    }

    /// Reads an 8-bit RGB PNG into `(width, height, interleaved RGB samples)`.
    fn read_rgb_png(path: &std::path::Path) -> (usize, usize, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap())).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.color_type, info.bit_depth), (png::ColorType::Rgb, png::BitDepth::Eight));
        buf.truncate(info.buffer_size());
        (info.width as usize, info.height as usize, buf)
    }

    /// Progressive 4:2:0 JPEGs whose luma block-row count is not a multiple of its vertical
    /// sampling factor (17 and 40 rows: 3 and 5 luma block rows in 2-row iMCU rows) have a partial
    /// last iMCU row. DC-only scans make block smoothing predict every low-frequency coefficient
    /// from the 5x5 DC neighbourhood, so the edge rows libjpeg-turbo picks there decide the output.
    /// Full-resolution and 1/2-scaled decodes, eager and lazy, equal libjpeg-turbo 3.2.1's `djpeg`
    /// exactly; GDAL 3.12.1 (libjpeg-turbo 3.1.2) decodes the same pixels. Fixtures and references:
    /// `tests/data/progressive_smoothing/README.md`.
    #[test]
    fn smoothing_partial_last_mcu_row_matches_libjpeg() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/progressive_smoothing");
        for name in ["dc_only_420_40x17", "dc_only_420_37x40"] {
            let jpg = std::fs::read(dir.join(format!("{name}.jpg"))).unwrap();
            let (w, h, full) = read_rgb_png(&dir.join(format!("{name}.png")));
            let (hw, hh, half) = read_rgb_png(&dir.join(format!("{name}_half.png")));
            let eager = decode_file(&jpg).unwrap();
            assert_eq!((eager.width, eager.height, eager.components), (w, h, 3), "{name}");
            assert!(eager.data == full, "{name}: eager decode differs from libjpeg-turbo");

            let planar = |rgb: &[u8], n: usize| {
                (0..3).flat_map(|b| rgb.iter().skip(b).step_by(3).take(n).copied().collect::<Vec<_>>()).collect::<Vec<u8>>()
            };
            let src = JpegSource::Bytes(Arc::new(jpg));
            let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
            let mut state = LazyJpegState::new(src, hdr);
            assert!(state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap() == planar(&full, w * h), "{name}: lazy full resolution");
            assert!(state.read_window(2, 0, 0, hw, hh, &[1, 2, 3]).unwrap() == planar(&half, hw * hh), "{name}: lazy 1/2 scale");
            // The partial last iMCU row alone, after a backward seek.
            let last = h - 8;
            let tail = state.read_window(1, 0, last, w, 8, &[1]).unwrap();
            let expected: Vec<u8> = full[last * w * 3..].iter().step_by(3).copied().collect();
            assert!(tail == expected, "{name}: lazy last rows");
        }
    }

    /// Progressive JPEGs that omit or leave unrefined low-frequency AC coefficients apply
    /// libjpeg-turbo 3.2.1's interblock smoothing (`src/jdcoefct.c` `decompress_smooth_data`),
    /// matching live GDAL 3.13.3 bit-for-bit across full resolution, overviews and random windows,
    /// while full-precision progressive streams keep the direct IDCT path.
    #[test]
    fn progressive_block_smoothing_matches_gdal_reference() {
        let dcs = [-640, -320, 0, 320, 640];

        // 1. Omitted AC[1], AC[2..=63]=0 at Al=0 (change_dc = false).
        //    Reference row 0 from live GDAL 3.13.3 (libjpeg-turbo 3.2.1):
        let expected_omit_ac1: [u8; 40] = [
            40, 41, 44, 46, 50, 52, 55, 56, 71, 73, 78, 85, 91, 98, 103, 105, 112, 115, 119, 125, 131, 137, 141, 144, 151, 153, 158, 165,
            171, 178, 183, 185, 200, 201, 204, 206, 210, 212, 215, 216,
        ];
        let jpg_omit = build_prog_gray_jpeg(40, 8, &dcs, Some((2, 63, 0)));
        let eager = decode_file(&jpg_omit).unwrap();
        assert_eq!(&eager.data[..40], &expected_omit_ac1);
        let src = JpegSource::Bytes(Arc::new(jpg_omit));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut state = LazyJpegState::new(src, hdr);
        assert_eq!(state.read_window(1, 0, 0, 40, 1, &[1]).unwrap(), expected_omit_ac1);
        assert_eq!(state.read_window(1, 16, 4, 8, 1, &[1]).unwrap(), expected_omit_ac1[16..24]);

        // 2. DC-only progressive stream (all AC bands omitted -> change_dc = true).
        let expected_dc_only: [u8; 40] = [
            40, 41, 42, 43, 45, 50, 55, 59, 64, 68, 75, 81, 87, 93, 100, 105, 110, 114, 120, 126, 130, 136, 142, 146, 151, 156, 163, 169,
            175, 181, 188, 192, 197, 201, 206, 211, 213, 214, 215, 216,
        ];
        let jpg_dc = build_prog_gray_jpeg(40, 8, &dcs, None);
        assert_eq!(&decode_file(&jpg_dc).unwrap().data[..40], &expected_dc_only);

        // 3. Full precision AC[1..=63]=0 at Al=0: no smoothing (direct IDCT path -> flat 128).
        let jpg_full = build_prog_gray_jpeg(40, 8, &dcs, Some((1, 63, 0)));
        let src_full = JpegSource::Bytes(Arc::new(jpg_full.clone()));
        let hdr_full = JpegHeader::parse(&src_full, Color::Auto).unwrap();
        let (reader_full, _) = JpegStreamReader::open(&src_full, &hdr_full, None, 1).unwrap();
        assert!(reader_full.smooth.is_none(), "full-precision progressive stream must keep direct IDCT path");
        assert_eq!(&decode_file(&jpg_full).unwrap().data[16..24], &[128; 8]);

        // 4. Unrefined AC[1..=63]=0 at Al=4: prediction clamped to (1 << 4) - 1 = 15.
        let jpg_al4 = build_prog_gray_jpeg(40, 8, &dcs, Some((1, 63, 4)));
        assert_eq!(&decode_file(&jpg_al4).unwrap().data[16..24], &[125, 126, 127, 127, 129, 129, 130, 131]);

        // 5. 2D 48x48 (6x6 blocks) exercising vertical 5-block-row neighbors and backward seeks.
        let dcs_2d: Vec<i32> = (0..6).flat_map(|by| (0..6).map(move |bx| (bx - 2) * 180 + (by - 2) * 120)).collect();
        let jpg_2d_dc = build_prog_gray_jpeg(48, 48, &dcs_2d, None);
        let eager_2d = decode_file(&jpg_2d_dc).unwrap();
        let src_2d = JpegSource::Bytes(Arc::new(jpg_2d_dc));
        let hdr_2d = JpegHeader::parse(&src_2d, Color::Auto).unwrap();
        let mut state_2d = LazyJpegState::new(src_2d, hdr_2d);
        // Jump past block row 2 (row 24 -> MCU row 3), then seek backward across the MCU-row
        // boundary to block row 2 (rows 16..24 -> MCU row 2) so SmoothState::reset runs.
        let next_top = state_2d.read_window(1, 16, 24, 8, 1, &[1]).unwrap();
        let mid_top = state_2d.read_window(1, 16, 16, 8, 1, &[1]).unwrap();
        let mid_center = state_2d.read_window(1, 16, 20, 8, 1, &[1]).unwrap();
        let mid_bottom = state_2d.read_window(1, 16, 23, 8, 1, &[1]).unwrap();
        assert_eq!(next_top, &eager_2d.data[24 * 48 + 16..24 * 48 + 24]);
        assert_eq!(mid_top, [111, 113, 116, 119, 122, 125, 129, 131]);
        assert_eq!(mid_center, [118, 121, 124, 128, 130, 134, 137, 140]);
        assert_eq!(mid_bottom, [125, 127, 131, 134, 137, 140, 143, 145]);

        // 6. 256x256 overview scale 1/2 (128x128) matches live GDAL 3.13.3 for both omit-AC[1] and DC-only.
        let dcs_256: Vec<i32> = (0..32).flat_map(|by| (0..32).map(move |bx| (bx - 16) * 40 + (by - 16) * 20)).collect();
        for (ac_scan, exp_top, exp_mid) in [
            (Some((2, 63, 0)), [7u8, 8, 8, 9, 11, 12, 14, 15], [126u8, 127, 129, 130, 131, 132, 134, 135]),
            (None, [7, 7, 8, 9, 10, 11, 13, 14], [125, 126, 128, 129, 130, 131, 133, 134]),
        ] {
            let jpg = build_prog_gray_jpeg(256, 256, &dcs_256, ac_scan);
            let src = JpegSource::Bytes(Arc::new(jpg));
            let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
            let mut state = LazyJpegState::new(src, hdr);
            assert_eq!(state.read_window(2, 0, 0, 8, 1, &[1]).unwrap(), exp_top);
            assert_eq!(state.read_window(2, 64, 64, 8, 1, &[1]).unwrap(), exp_mid);
        }
    }

    /// On the single-scan sequential fast path (first SOS names every frame component),
    /// `JpegHeader::index_scans` stops at the first SOS in O(1) without scanning trailing SOS
    /// markers, while eager `decode_frame` scans the full stream and enforces `MAX_SCANS`.
    #[test]
    fn single_scan_fast_path_skips_trailing_sos_while_eager_enforces_max_scans() {
        let mut bytes = vec![0xff, 0xd8];
        let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
            out.push(0xff);
            out.push(marker);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        };
        let mut dqt = vec![0u8];
        dqt.resize(65, 1);
        seg(&mut bytes, 0xdb, &dqt);
        // 8x8 1-component baseline frame; first SOS covers all frame components.
        seg(&mut bytes, 0xc0, &[8, 0, 8, 0, 8, 1, 1, 0x11, 0]);
        let mut dht_dc = vec![0x00u8; 18];
        dht_dc[1] = 1;
        seg(&mut bytes, 0xc4, &dht_dc);
        let mut dht_ac = vec![0x00u8; 18];
        dht_ac[0] = 0x10;
        dht_ac[1] = 1;
        seg(&mut bytes, 0xc4, &dht_ac);
        for _ in 0..=MAX_SCANS {
            seg(&mut bytes, 0xda, &[1, 1, 0x00, 0, 63, 0]);
            bytes.push(0x00);
        }
        bytes.extend_from_slice(&[0xff, 0xd9]);

        let src = JpegSource::Bytes(Arc::new(bytes.clone()));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut handle = src.open().unwrap();
        let (scans, _) = hdr.index_scans(&mut handle).unwrap();
        assert_eq!(scans.len(), 1, "single-scan fast path returns only the first SOS");
        let mut state = LazyJpegState::new(src, hdr);
        assert_eq!(state.read_window(1, 0, 0, 8, 8, &[1]).unwrap(), vec![128u8; 64]);

        let err = decode(&bytes, Color::Auto).unwrap_err();
        assert!(is_resource_refusal(&err), "eager decode_frame must enforce MAX_SCANS, got {err}");
    }

    /// An SOS header that repeats a frame component selector (e.g. naming component 1 twice in a
    /// 3-component frame while omitting component 2) must be rejected instead of taking the
    /// single-scan fast path and leaving an unpopulated component buffer.
    #[test]
    fn duplicate_component_selector_in_sos_is_rejected() {
        let mut base = vec![0xff, 0xd8];
        let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
            out.push(0xff);
            out.push(marker);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        };
        let mut dqt = vec![0u8];
        dqt.extend_from_slice(&[16u8; 64]);
        seg(&mut base, 0xdb, &dqt);
        // 8x8 3-component 4:4:4 baseline frame (components 1, 2, 3).
        seg(&mut base, 0xc0, &[8, 0, 8, 0, 8, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
        // Minimal 1-symbol DC table 0 (0 -> cat 0) and AC table 0 (0 -> EOB).
        let mut dht_dc = vec![0x00u8];
        dht_dc.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        seg(&mut base, 0xc4, &dht_dc);
        let mut dht_ac = vec![0x10u8];
        dht_ac.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        seg(&mut base, 0xc4, &dht_ac);

        // Repeated selector: component 1 named twice, component 2 omitted.
        let mut dup = base.clone();
        seg(&mut dup, 0xda, &[3, 1, 0x00, 1, 0x00, 3, 0x00, 0, 63, 0]);
        dup.push(0x00);
        dup.extend_from_slice(&[0xff, 0xd9]);

        let dup_src = JpegSource::Bytes(Arc::new(dup.clone()));
        assert!(JpegHeader::parse(&dup_src, Color::Auto).is_err(), "lazy header parse must reject repeated SOS component");
        assert!(decode_streaming_bytes(&dup, Color::Auto).is_err(), "streaming decode must reject repeated SOS component");
        assert!(decode(&dup, Color::Auto).is_err(), "eager decode_frame must reject repeated SOS component");

        // Distinct selectors (1, 2, 3) still take the single-scan fast path and decode cleanly.
        let mut ok = base;
        seg(&mut ok, 0xda, &[3, 1, 0x00, 2, 0x00, 3, 0x00, 0, 63, 0]);
        ok.push(0x00);
        ok.extend_from_slice(&[0xff, 0xd9]);
        let ok_src = JpegSource::Bytes(Arc::new(ok.clone()));
        let hdr = JpegHeader::parse(&ok_src, Color::Auto).unwrap();
        let mut handle = ok_src.open().unwrap();
        let (scans, _) = hdr.index_scans(&mut handle).unwrap();
        assert_eq!(scans.len(), 1);
        let mut state = LazyJpegState::new(ok_src, hdr);
        let lazy = state.read_window(1, 0, 0, 8, 8, &[1, 2, 3]).unwrap();
        assert_eq!(lazy.len(), 8 * 8 * 3);
    }
}

#[cfg(test)]
mod resource_tests {
    #[test]
    fn oversized_frame_is_a_typed_resource_refusal() {
        let header = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0xff, 0xff, 0xff, 0xff, 1, 1, 0x11, 0, 0xff, 0xd9];
        assert!(matches!(super::decode_file(&header), Err(super::DecodeError::Resource(_))));
    }

    #[test]
    fn declared_frame_dimensions_read_progressive_frames_baseline_ones_do_not() {
        let progressive = [0xff, 0xd8, 0xff, 0xc2, 0, 17, 8, 0x4e, 0x20, 0x75, 0x30, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 0xff, 0xd9];
        assert_eq!(super::declared_frame_dimensions(&progressive).unwrap(), (30000, 20000, 3));
        assert!(super::frame_dimensions(&progressive).is_err());
        // DHT (0xc4) and DAC (0xcc) share the 0xcN range but are not frames.
        let tables = [0xff, 0xd8, 0xff, 0xc4, 0, 8, 0, 0, 0, 0, 0, 0, 0xff, 0xd9];
        assert!(super::declared_frame_dimensions(&tables).is_err());
    }

    #[test]
    fn progressive_oversized_frame_is_a_typed_resource_refusal() {
        // SOF2 progressive frames fall through to jpeg-decoder.
        let header = [0xff, 0xd8, 0xff, 0xc2, 0, 17, 8, 0xff, 0xff, 0xff, 0xff, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 0xff, 0xd9];
        assert!(matches!(super::decode_file(&header), Err(super::DecodeError::Resource(_))));
    }

    #[cfg(target_pointer_width = "32")]
    #[test]
    fn progressive_wrapped_sample_count_is_a_typed_resource_refusal() {
        // 65535 * 21846 * 3 wraps to 65534 only on 32-bit targets, including WebAssembly.
        assert_eq!(65535_u32.wrapping_mul(21846).wrapping_mul(3), 65534);
        let header = [0xff, 0xd8, 0xff, 0xc2, 0, 17, 8, 0x55, 0x56, 0xff, 0xff, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 0xff, 0xd9];
        assert!(matches!(super::decode_file(&header), Err(super::DecodeError::Resource(_))));
    }

    #[test]
    fn allocation_failure_keeps_its_kind_independently_of_message_text() {
        let error = super::zeroed(&[usize::MAX, 2], "JPEG component").unwrap_err();
        assert!(super::is_resource_refusal(&error));
        let parser = super::DecodeError::from("cannot allocate is merely parser diagnostic text");
        assert!(!super::is_resource_refusal(&parser));
    }
}
