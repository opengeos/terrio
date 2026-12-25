//! The whole-image sequential decoder: walks the stream's markers and decodes each Huffman scan
//! into component planes, which [`super::color::Output`] upsamples and converts: a few rows of each
//! at a time when one scan has them all, in the processor's cache, and whole otherwise.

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
    /// The component's row that `plane` starts with: 0 when it holds them all.
    pub(super) first: usize,
}

/// What [`decode_frame`] gives.
pub(super) enum Decoded {
    /// The image, from its only scan.
    Image(Image),
    /// Its width, height and components, each in its whole plane, and how they are to be delivered.
    Planes(usize, usize, Vec<Component>, Color),
}

/// The least bytes of planes that an image is decoded by rows for. Smaller ones, of tiles of 256 x 256 and of
/// strips, stay in the processor's cache whole, and then the image's buffer is held for its last step alone.
pub(super) const BY_ROWS_BYTES: usize = 128 << 10;

/// Decodes a JPEG stream's components. With `by_rows`, a stream of one scan of them all, whose planes take that
/// many bytes or more, is decoded to the image by rows ([`ByRows`]), in the buffer that the function may have for
/// an image of a number of bytes.
pub(super) fn decode_frame<S: FnOnce(usize) -> Option<Vec<u8>>>(
    data: &[u8],
    color: Color,
    mut by_rows: Option<(usize, S)>,
) -> Result<Decoded> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return Err("not a JPEG stream".into());
    }
    let mut pos = 2;
    let mut tables = Tables::default();
    let mut scan_count = 0usize;
    let mut frame: Option<(usize, usize, Vec<CompMeta>, Vec<Component>)> = None;
    let mut color_markers = ColorMarkers::default();
    // The image made from the first scan, and as which colours.
    let mut image: Option<(Image, Color)> = None;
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
                let mut comps: Vec<Component> = metas
                    .iter()
                    .map(|c| Component { h: c.h, v: c.v, tq: c.tq, bw: 0, bh: 0, w: 0, hgt: 0, plane: Vec::new(), first: 0 })
                    .collect();
                let (hmax, vmax) = sampling(&comps);
                let (mcux, mcuy) = (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax));
                for c in &mut comps {
                    c.bw = mcux * c.h;
                    c.bh = mcuy * c.v;
                    c.w = (width * c.h).div_ceil(hmax);
                    c.hgt = (height * c.v).div_ceil(vmax);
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
                if image.is_some() {
                    // Another scan after one of every component, which decodes over it.
                    return decode_frame(data, color, None::<(usize, S)>);
                }
                let (width, height, metas, comps) = frame.as_mut().ok_or("JPEG scan before its frame")?;
                let scan = scan_components(seg, metas)?;
                // Unlike the lazy decoder, which latches each component's table when it first
                // enters a scan, each scan here uses the tables defined when it starts.
                for &(ci, _, _) in &scan {
                    tables.quant(metas[ci].tq)?;
                }
                let qt = tables.qt.map(|t| t.unwrap_or([0u16; 64]));
                let size = (*width, *height);
                let planes = comps.iter().map(|c| c.bw * c.bh * 64).sum::<usize>();
                if scan_count == 1
                    && ByRows::fits(comps, &scan)
                    && let Some((_, spare)) = by_rows.take_if(|(least, _)| planes >= *least)
                {
                    let len = width.saturating_mul(*height).saturating_mul(comps.len());
                    let color = color_markers.resolve(color, metas);
                    let output = Output::new(size, comps, color, spare(len).unwrap_or_default())?;
                    let mut rows = ByRows::new(comps, output)?;
                    pos = decode_scan(data, pos, comps, &scan, size, &qt, &tables, |comps, done| rows.decoded(comps, done))?;
                    image = Some((rows.output.finish(), color));
                } else {
                    whole_planes(comps)?;
                    pos = decode_scan(data, pos, comps, &scan, size, &qt, &tables, |_, _| ())?;
                }
            }
            _ => {}
        }
    }
    let (width, height, metas, mut comps) = frame.ok_or("no JPEG frame")?;
    let delivered = color_markers.resolve(color, &metas);
    match image {
        Some((image, made)) if made == delivered => Ok(Decoded::Image(image)),
        // A marker after the scan says otherwise.
        Some(_) => decode_frame(data, color, None::<(usize, S)>),
        None => {
            whole_planes(&mut comps)?;
            Ok(Decoded::Planes(width, height, comps, delivered))
        }
    }
}

/// Gives each component its whole plane, zeros, if it has none.
fn whole_planes(comps: &mut [Component]) -> Result<()> {
    for c in comps.iter_mut().filter(|c| c.plane.is_empty()) {
        c.plane = zeroed(&[c.bw * 8, c.bh * 8], "a JPEG component")?;
        crate::hugepage_alloc::populate(&mut c.plane);
    }
    Ok(())
}

/// The image made while its only scan is decoded: each component's plane holds a row of MCUs, and the rows
/// before it that the image's next ones are upsampled from.
pub(super) struct ByRows {
    pub(super) output: Output,
    /// Rows of the image in a row of MCUs, and how many of its last ones wait for the next: those upsampled
    /// from its first rows too.
    mcu: usize,
    wait: usize,
}

impl ByRows {
    /// Whether `scan` gives every row of the image's components in turn, whole multiples apart.
    pub(super) fn fits(comps: &[Component], scan: &[(usize, usize, usize)]) -> bool {
        let (hmax, vmax) = sampling(comps);
        let whole = comps.iter().all(|c| hmax.is_multiple_of(c.h) && vmax.is_multiple_of(c.v));
        // A scan of one component has a block an MCU, whatever its sampling: only at 1 x 1 are its rows of MCUs
        // the image's.
        whole && scan.len() == comps.len() && (comps.len() > 1 || (hmax, vmax) == (1, 1))
    }

    pub(super) fn new(comps: &mut [Component], output: Output) -> Result<Self> {
        let vmax = sampling(comps).1;
        let wait = comps.iter().map(|c| vmax / c.v).filter(|&vs| vs > 1).max().unwrap_or(0);
        for c in comps {
            let kept = wait.div_ceil(vmax / c.v) + 1;
            // No more than the component has: nothing is kept of one row of MCUs alone.
            c.plane = zeroed(&[c.bw * 8, (c.v * 8 + kept).min(c.bh * 8)], "a JPEG component")?;
        }
        Ok(Self { output, mcu: 8 * vmax, wait })
    }

    /// Makes the image's rows that `done` rows of MCUs give, and makes room in the planes for the next.
    pub(super) fn decoded(&mut self, comps: &mut [Component], done: usize) {
        let rows = done * self.mcu;
        let to = if rows >= self.output.height { self.output.height } else { rows - self.wait };
        self.output.rows(comps, to);
        for c in comps {
            let stride = c.bw * 8;
            let keep = (to / (self.mcu / (8 * c.v))).saturating_sub(1);
            let end = (done * 8 * c.v - c.first) * stride;
            c.plane.copy_within((keep - c.first) * stride..end, 0);
            c.first = keep;
        }
    }
}

/// The largest horizontal and vertical sampling factors.
pub(super) fn sampling(comps: &[Component]) -> (usize, usize) {
    (comps.iter().map(|c| c.h).max().unwrap_or(1), comps.iter().map(|c| c.v).max().unwrap_or(1))
}

/// Decodes the entropy-coded segment of a scan starting at `pos`; returns where it ends. `decoded` is told how
/// many rows of MCUs are done after each, and may move the components' planes on.
#[allow(clippy::too_many_arguments)]
pub(super) fn decode_scan(
    data: &[u8],
    pos: usize,
    comps: &mut [Component],
    scan: &[(usize, usize, usize)],
    (width, height): (usize, usize),
    qt: &[[u16; 64]; 4],
    huffman: &Tables,
    mut decoded: impl FnMut(&mut [Component], usize),
) -> Result<usize> {
    let restart_interval = huffman.restart_interval;
    let (hmax, vmax) = sampling(comps);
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
            bits.decode_block(dct, act, pred, &mut block)?;
        }
        if bx < c.bw && by < c.bh {
            let stride = c.bw * 8;
            let at = (by * 8 - c.first) * stride + bx * 8;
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
        decoded(comps, uy + 1);
    }
    // The end of the segment: the next marker.
    let mut end = bits.pos;
    while end + 1 < data.len() && !(data[end] == 0xff && data[end + 1] != 0 && !(0xd0..=0xd7).contains(&data[end + 1])) {
        end += 1;
    }
    Ok(end)
}
