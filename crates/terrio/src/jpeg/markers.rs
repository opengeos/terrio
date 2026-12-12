// SPDX-FileCopyrightText: Copyright (C) 1994-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1999, Ken Murchison.
// SPDX-FileCopyrightText: Copyright (C) 2016, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jdapimin.c

//! Marker segments shared by the whole-image decoder, the lazy header parser and the scan index:
//! the table-defining segments (`DQT`, `DHT`, `DRI`), the frame and scan headers, quantization table
//! latching, and the `JFIF` and `Adobe` markers that decide the colour transform (`jdapimin.c`).

use super::*;

/// The tables and restart interval that `DQT`, `DHT` and `DRI` segments define, as libjpeg holds
/// them between scans: a later segment replaces a slot, and each scan uses the slots it selects.
#[derive(Debug, Clone, Default)]
pub(super) struct Tables {
    pub(super) qt: [Option<[u16; 64]>; 4],
    pub(super) dc: [Option<Arc<Huffman>>; 4],
    pub(super) ac: [Option<Arc<Huffman>>; 4],
    pub(super) restart_interval: usize,
}

impl Tables {
    /// Whether `marker` is a table-defining segment (`DQT`, `DHT` or `DRI`), read by
    /// [`Tables::define`].
    pub(super) fn defines(marker: u8) -> bool {
        matches!(marker, 0xdb | 0xc4 | 0xdd)
    }

    /// Applies a `DQT`, `DHT` or `DRI` segment's payload `seg`; other markers are left alone. A
    /// `DRI` payload shorter than its two bytes is ignored.
    pub(super) fn define(&mut self, marker: u8, seg: &[u8]) -> Result<()> {
        match marker {
            0xdb => parse_dqt(seg, &mut self.qt),
            0xc4 => parse_dht(seg, &mut self.dc, &mut self.ac),
            0xdd => {
                if seg.len() >= 2 {
                    self.restart_interval = u16::from_be_bytes([seg[0], seg[1]]) as usize;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The quantization table in slot `tq`, which a scan's component selects: an error when no
    /// `DQT` has defined it.
    pub(super) fn quant(&self, tq: usize) -> Result<[u16; 64]> {
        Ok(self.qt[tq].ok_or("missing JPEG quantization table")?)
    }
}

/// A frame component: its identifier, sampling factors and quantization table slot.
#[derive(Debug, Clone)]
pub(super) struct CompMeta {
    pub(super) id: u8,
    pub(super) h: usize,
    pub(super) v: usize,
    pub(super) tq: usize,
}

/// A frame header (`SOFn`): the image size and its components.
pub(super) struct Frame {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) comps: Vec<CompMeta>,
}

/// Parses a frame header's payload `seg`: 8-bit samples (other precisions are
/// [`DecodeError::Unsupported`]), components sampled 1 to 4 times on each axis with quantization
/// slots 0 to 3, a non-empty image, and at most 2^31 samples (a larger frame is a
/// [`DecodeError::Resource`] refusal).
pub(super) fn parse_frame(seg: &[u8]) -> Result<Frame> {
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
    Ok(Frame { width, height, comps })
}

/// The components a scan header's payload `seg` selects, in order: `(frame component index, DC
/// table slot, AC table slot)`. Each selector names a frame component, at most once, and table
/// slots 0 to 3. The spectral selection and successive approximation bytes that follow are
/// neither required nor read here.
pub(super) fn scan_components(seg: &[u8], comps: &[CompMeta]) -> Result<Vec<(usize, usize, usize)>> {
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
    Ok(scan)
}

/// Latches the quantization table of each component of `scan` that enters a scan for the first
/// time, with the behaviour (not the code) of libjpeg-turbo's `latch_quant_tables` (`jdinput.c`),
/// so that a later `DQT` redefining the slot does not alter a component already being decoded.
pub(super) fn latch_quant_tables(
    latched: &mut [Option<[u16; 64]>],
    scan: &[(usize, usize, usize)],
    comps: &[CompMeta],
    tables: &Tables,
) -> Result<()> {
    for &(ci, _, _) in scan {
        if latched[ci].is_none() {
            latched[ci] = Some(tables.quant(comps[ci].tq)?);
        }
    }
    Ok(())
}

/// The `APP0` `JFIF` and `APP14` `Adobe` markers that decide a three-component stream's colour
/// transform.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ColorMarkers {
    jfif: bool,
    /// The `Adobe` marker's transform flag.
    adobe: Option<u8>,
}

impl ColorMarkers {
    /// Records an `APP0` or `APP14` segment's payload `seg`; other markers are left alone.
    pub(super) fn note(&mut self, marker: u8, seg: &[u8]) {
        match marker {
            0xe0 if seg.starts_with(b"JFIF\0") => self.jfif = true,
            0xee if seg.starts_with(b"Adobe") && seg.len() >= 12 => self.adobe = Some(seg[11]),
            _ => {}
        }
    }

    /// `color` with [`Color::Auto`] resolved as libjpeg decides (`jdapimin.c`
    /// `default_decompress_parms`): for 4 components, YCCK (converted to CMYK) under an `Adobe`
    /// marker's nonzero transform and raw CMYK otherwise; for 3 components, YCbCr (converted to
    /// RGB) under a `JFIF` marker, an `Adobe` marker's nonzero transform, or (with neither marker)
    /// component identifiers other than `R`, `G`, `B`.
    pub(super) fn resolve(self, color: Color, comps: &[CompMeta]) -> Color {
        match color {
            Color::Auto if comps.len() == 4 => {
                if self.adobe.is_some_and(|t| t != 0) {
                    Color::Cmyk
                } else {
                    Color::Raw
                }
            }
            Color::Auto => {
                let ids: Vec<u8> = comps.iter().map(|c| c.id).collect();
                let ycc = self.jfif || self.adobe.map_or(ids != b"RGB", |t| t != 0);
                if ycc { Color::Rgb } else { Color::Raw }
            }
            c => c,
        }
    }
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
        let t = Arc::new(Huffman::new(&counts, values, class != 0)?);
        let slot = if class == 0 { dc.get_mut(th) } else { ac.get_mut(th) };
        *slot.ok_or("invalid Huffman table")? = Some(t);
        s = &s[17 + n..];
    }
    Ok(())
}
