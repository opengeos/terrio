//! The whole-image sequential decoder: walks the stream's markers and decodes each Huffman scan
//! into component planes, which [`super::color::output`] upsamples and converts.

use super::*;

/// A frame component.
#[derive(Debug, Clone)]
pub(super) struct Component {
    pub(super) h: usize,
    pub(super) v: usize,
    pub(super) tq: usize,
    /// Blocks across and down in the component's plane (whole MCUs).
    pub(super) bw: usize,
    pub(super) bh: usize,
    /// Samples across and down in the image (libjpeg's `downsampled_width`/`height`).
    pub(super) w: usize,
    pub(super) hgt: usize,
    /// Dequantized coefficients are not kept: blocks are transformed as they are decoded into
    /// this plane, `bw * 8` samples wide.
    pub(super) plane: Vec<u8>,
}

/// Decodes a JPEG stream's components, each in its plane, and how they are to be delivered.
pub(super) fn decode_frame(data: &[u8], color: Color) -> Result<(usize, usize, Vec<Component>, Color)> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return Err("not a JPEG stream".into());
    }
    let mut pos = 2;
    let mut tables = Tables::default();
    let mut scan_count = 0usize;
    let mut frame: Option<(usize, usize, Vec<CompMeta>, Vec<Component>)> = None;
    let mut color_markers = ColorMarkers::default();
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
            m if Tables::defines(m) => tables.define(m, seg)?,
            0xe0 | 0xee => color_markers.note(marker, seg),
            0xc0 | 0xc1 => {
                if frame.is_some() {
                    return Err("multiple JPEG frame headers".into());
                }
                // The whole-image decoder reports other precisions as invalid data, as it always
                // has; the lazy parser keeps `parse_frame`'s `Unsupported`.
                let Frame { width, height, comps: metas } = parse_frame(seg).map_err(|e| match e {
                    DecodeError::Unsupported(message) => DecodeError::InvalidData(message),
                    e => e,
                })?;
                let mut comps: Vec<Component> =
                    metas.iter().map(|c| Component { h: c.h, v: c.v, tq: c.tq, bw: 0, bh: 0, w: 0, hgt: 0, plane: Vec::new() }).collect();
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
                frame = Some((width, height, metas, comps));
            }
            0xc2 | 0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                return Err("progressive, lossless and arithmetic-coded JPEG are not supported".into());
            }
            0xda => {
                if scan_count >= MAX_SCANS {
                    return Err(DecodeError::Resource(format!("JPEG stream exceeds maximum of {MAX_SCANS} scans")));
                }
                scan_count += 1;
                let (width, height, metas, comps) = frame.as_mut().ok_or("JPEG scan before its frame")?;
                let scan = scan_components(seg, metas)?;
                // Unlike the lazy decoder, which latches each component's table when it first
                // enters a scan, each scan here uses the tables defined when it starts.
                for &(ci, _, _) in &scan {
                    tables.quant(metas[ci].tq)?;
                }
                let qt = tables.qt.map(|t| t.unwrap_or([0u16; 64]));
                pos = decode_scan(data, pos, comps, &scan, (*width, *height), &qt, &tables)?;
            }
            _ => {}
        }
    }
    let (width, height, metas, comps) = frame.ok_or("no JPEG frame")?;
    let color = color_markers.resolve(color, &metas);
    Ok((width, height, comps, color))
}

/// Decodes the entropy-coded segment of a scan starting at `pos`; returns where it ends.
pub(super) fn decode_scan(
    data: &[u8],
    pos: usize,
    comps: &mut [Component],
    scan: &[(usize, usize, usize)],
    (width, height): (usize, usize),
    qt: &[[u16; 64]; 4],
    huffman: &Tables,
) -> Result<usize> {
    let restart_interval = huffman.restart_interval;
    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
    let mut bits = Bits::new(data, pos);
    let mut pred = vec![0i32; comps.len()];
    let tables: Vec<(&Huffman, &Huffman)> = scan
        .iter()
        .map(|&(_, td, ta)| {
            Ok((huffman.dc[td].as_deref().ok_or("missing DC table")?, huffman.ac[ta].as_deref().ok_or("missing AC table")?))
        })
        .collect::<Result<_>>()?;
    let mut block = [0i32; 64];
    // A block of an MCU that starts with the reader out of data keeps zero coefficients, as
    // libjpeg-turbo 3.2.1's `decode_mcu` leaves it (`src/jdhuff.c`): uniform gray up to the
    // next restart marker the reader moves past.
    let mut decode_block = |bits: &mut Bits,
                            c: &mut Component,
                            (dct, act): (&Huffman, &Huffman),
                            pred: &mut i32,
                            (bx, by): (usize, usize),
                            skip: bool|
     -> Result<()> {
        block.fill(0);
        if !skip {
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
                bits.restart()?;
                pred.fill(0);
            }
            let skip = bits.insufficient;
            for (si, &(ci, _, _)) in scan.iter().enumerate() {
                let c = &mut comps[ci];
                if single {
                    decode_block(&mut bits, c, tables[si], &mut pred[ci], (ux, uy), skip)?;
                } else {
                    for v in 0..c.v {
                        for h in 0..c.h {
                            decode_block(&mut bits, c, tables[si], &mut pred[ci], (ux * c.h + h, uy * c.v + v), skip)?;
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
