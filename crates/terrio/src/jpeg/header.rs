//! The lazy reader's view of a stream: its frame header and tables up to the first scan, and the
//! index of its scans.

use super::*;

#[derive(Debug, Clone)]
pub(super) struct ScanMeta {
    pub(super) data_offset: u64,
    pub(super) comps: Vec<(usize, usize, usize)>,
    pub(super) ss: usize,
    pub(super) se: usize,
    pub(super) ah: u8,
    pub(super) al: u8,
    pub(super) dc: [Option<Arc<Huffman>>; 4],
    pub(super) ac: [Option<Arc<Huffman>>; 4],
    pub(super) restart_interval: usize,
    pub(super) units_x: usize,
    pub(super) units_y: usize,
}

/// Parsed JPEG frame metadata and initial tables, read without decoding any pixel data.
#[derive(Debug, Clone)]
pub(crate) struct JpegHeader {
    pub width: usize,
    pub height: usize,
    pub components: usize,
    pub progressive: bool,
    pub(super) comps: Vec<CompMeta>,
    pub(super) hmax: usize,
    pub(super) vmax: usize,
    pub(super) mcux: usize,
    pub(super) mcuy: usize,
    pub(super) color: Color,
    /// The tables defined before the first scan.
    pub(super) tables: Tables,
    pub(super) first_scan: Option<ScanMeta>,
}

/// Indexed scans paired with each frame component's latched quantization table (saved on the
/// first scan where that component appears, matching libjpeg-turbo's `latch_quant_tables`).
pub(super) type ScanIndex = (Vec<ScanMeta>, Vec<[u16; 64]>);

#[allow(clippy::too_many_arguments)]
pub(super) fn parse_sos(
    seg: &[u8],
    data_offset: u64,
    width: usize,
    height: usize,
    comps: &[CompMeta],
    hmax: usize,
    vmax: usize,
    progressive: bool,
    tables: &Tables,
) -> Result<ScanMeta> {
    let n = *seg.first().ok_or("truncated scan header")? as usize;
    if n == 0 || seg.len() < 1 + 2 * n + 3 {
        return Err("truncated scan header".into());
    }
    let scan_comps = scan_components(seg, comps)?;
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
    Ok(ScanMeta {
        data_offset,
        comps: scan_comps,
        ss,
        se,
        ah,
        al,
        dc: tables.dc.clone(),
        ac: tables.ac.clone(),
        restart_interval: tables.restart_interval,
        units_x,
        units_y,
    })
}

impl JpegHeader {
    /// Parses JPEG headers from `source` up to the first `SOS` marker without decoding pixels.
    pub(crate) fn parse(source: &JpegSource, color: Color) -> Result<Self> {
        let mut handle = source.open()?;
        Self::parse_handle(&mut handle, color)
    }

    pub(super) fn parse_handle(handle: &mut SourceHandle<'_>, color: Color) -> Result<Self> {
        let mut soi = [0u8; 2];
        if handle.read_at(0, &mut soi)? < 2 || soi != [0xff, 0xd8] {
            return Err("not a JPEG stream".into());
        }
        let mut scanner = MarkerScanner::new(handle, 2, 8192);
        let mut tables = Tables::default();
        let mut frame: Option<(usize, usize, bool, Vec<CompMeta>)> = None;
        let mut color_markers = ColorMarkers::default();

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
                m if Tables::defines(m) => {
                    let seg = scanner.read_exact_vec(payload_len)?;
                    tables.define(m, &seg)?;
                }
                0xe0 | 0xee => {
                    let seg = scanner.read_exact_vec(payload_len)?;
                    color_markers.note(marker, &seg);
                }
                0xc0..=0xc2 => {
                    if frame.is_some() {
                        return Err("multiple JPEG frame headers".into());
                    }
                    let seg = scanner.read_exact_vec(payload_len)?;
                    let Frame { width, height, comps } = parse_frame(&seg)?;
                    let n = comps.len();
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
                    first_scan = Some(parse_sos(&seg, data_offset, width, height, comps, hmax, vmax, progressive, &tables)?);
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
        let resolved_color = color_markers.resolve(color, &comps);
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
            tables,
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
    pub(super) fn index_scans(&self, handle: &mut SourceHandle<'_>) -> Result<ScanIndex> {
        let first_scan = self.first_scan.as_ref().ok_or("no JPEG scan")?;
        let mut latched: Vec<Option<[u16; 64]>> = vec![None; self.comps.len()];
        latch_quant_tables(&mut latched, &first_scan.comps, &self.comps, &self.tables)?;
        let finish = |scans: Vec<ScanMeta>, latched: Vec<Option<[u16; 64]>>, tables: &Tables| -> ScanIndex {
            let comp_qt =
                self.comps.iter().enumerate().map(|(ci, c)| latched[ci].unwrap_or_else(|| tables.qt[c.tq].unwrap_or([0u16; 64]))).collect();
            (scans, comp_qt)
        };
        if !self.progressive && first_scan.comps.len() == self.comps.len() {
            return Ok(finish(vec![first_scan.clone()], latched, &self.tables));
        }
        let mut scans = vec![first_scan.clone()];
        let mut tables = self.tables.clone();
        let mut scanner = MarkerScanner::new(handle, first_scan.data_offset, 64 * 1024);

        while let Some(mut marker) = scanner.skip_entropy_to_marker()? {
            loop {
                if marker == 0xd9 {
                    return Ok(finish(scans, latched, &tables));
                }
                if (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
                    let Some(m) = scanner.next_marker()? else { return Ok(finish(scans, latched, &tables)) };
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
                    m if Tables::defines(m) => {
                        let seg = scanner.read_exact_vec(payload_len)?;
                        tables.define(m, &seg)?;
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
                            &tables,
                        )?;
                        latch_quant_tables(&mut latched, &scan.comps, &self.comps, &tables)?;
                        scans.push(scan);
                        break;
                    }
                    _ => {
                        scanner.skip_bytes(payload_len as u64)?;
                    }
                }
                let Some(m) = scanner.next_marker()? else { return Ok(finish(scans, latched, &tables)) };
                marker = m;
            }
        }
        Ok(finish(scans, latched, &tables))
    }
}
