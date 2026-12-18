//! The overviews of a written Zarr pyramid, each computed from the level above it, a strip of
//! rows at a time: from the level held in memory by a whole write, or read back from the store by
//! a write in bounded memory ([`super::ZarrWriter::finish`]). Both compute every row the same
//! way, so that they write the same chunks.
//!
//! Nearest neighbour samples pixel `floor(0.5 + i * ratio)` of the level above, the formula of
//! GDAL's overview builder (`GDALRegenerateOverviews()`). As each level after the first is sampled
//! from the level above, it picks the pixels a sample of the full resolution picks only when the
//! sizes divide evenly (see `OVERVIEW_RESAMPLING` in `docs/formats.md`). Every other `OVERVIEW_RESAMPLING` method resamples as
//! `gdal_translate -outsize` of the level above does ([`crate::ops::translate::translate`]): its
//! rows are computed as its whole read computes them ([`SourceRead::read_rows`]), whatever the
//! strips.
//!
//! Reference: GDAL 3.12.2, the version the conformance checks run. The levels written are compared
//! with the levels terrio writes whole, not with GDAL's.

use crate::ops::vrt::SourceRead;
use crate::ops::{BandView, Resampling, convert_value};
use crate::raster::{DataType, RasterData};
use crate::{Error, Result};
use std::ops::Range;

/// How a level is computed from the level above it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Step {
    /// The size of the level above, as `(columns, rows)`.
    pub above: (usize, usize),
    /// The size of the level.
    pub size: (usize, usize),
    pub bands: usize,
    pub data_type: DataType,
    pub nodata: Option<f64>,
    pub resampling: Resampling,
}

impl Step {
    /// The source pixel nearest neighbour samples for pixel `i` of `out` pixels, of `size` in the
    /// level above.
    fn nearest(i: usize, size: usize, out: usize) -> usize {
        ((0.5 + i as f64 * (size as f64 / out as f64)) as usize).min(size - 1)
    }

    /// The read of band `values` (rows `row0..` of the level above) that resamples it.
    fn read<'a>(&self, values: BandView<'a>, valid: Option<&'a [bool]>, row0: usize) -> SourceRead<'a> {
        let (w, h) = self.above;
        let (ow, oh) = self.size;
        SourceRead {
            values,
            valid,
            width: w,
            height: h,
            row0,
            col0: 0,
            stride: w,
            src_type: self.data_type,
            src_rect: [0.0, 0.0, w as f64, h as f64],
            dst_rect: [0.0, 0.0, ow as f64, oh as f64],
            resampling: self.resampling,
            working_float: false,
            invalid_value: self.nodata,
            within_rects: false,
        }
    }

    /// The rows of the level above that rows `rows` of the level are computed from (`None`: none).
    pub fn needed(&self, rows: Range<usize>) -> Option<Range<usize>> {
        if rows.is_empty() {
            return None;
        }
        if self.resampling == Resampling::Nearest {
            let (h, oh) = (self.above.1, self.size.1);
            return Some(Self::nearest(rows.start, h, oh)..Self::nearest(rows.end - 1, h, oh) + 1);
        }
        self.read(BandView::F64(&[]), None, 0).source_rows(self.size.0, self.size.1, rows)
    }

    /// The height of the chunks the level is averaged in ([`SourceRead::chunk_rows`]), if it is: reads of
    /// whole chunk rows ([`Step::needed`]) do not read the rows of a chunk twice.
    pub fn chunk_rows(&self) -> Option<usize> {
        self.read(BandView::F64(&[]), None, 0).chunk_rows(self.size.0, self.size.1)
    }

    /// Rows `rows` of the level, every band (band after band, each row-major), from `held`: the
    /// rows `row0..` of the level above that [`Step::needed`] gives, every band.
    pub fn rows(&self, held: &RasterData, row0: usize, rows: Range<usize>) -> Result<RasterData> {
        let (w, ow) = (self.above.0, self.size.0);
        let held_rows = held.len() / (w * self.bands).max(1);
        if held.data_type() != self.data_type || held.len() != held_rows * w * self.bands {
            return Err(Error::InvalidArgument("the rows of the level above are not whole rows of its bands".into()));
        }
        let n = rows.len() * ow;
        let mut out = RasterData::new_filled(self.data_type, n * self.bands, convert_value(self.nodata.unwrap_or(0.0), self.data_type));
        let band = |b: usize| BandView::of_samples(held, b * w * held_rows..(b + 1) * w * held_rows);
        if self.resampling == Resampling::Nearest {
            let (h, oh) = (self.above.1, self.size.1);
            let xs: Vec<usize> = (0..ow).map(|i| Self::nearest(i, w, ow)).collect();
            macro_rules! pick {
                ($($v:ident),*) => {
                    match (&mut out, held) {
                        $((RasterData::$v(out), RasterData::$v(src)) => {
                            let mut k = 0;
                            for b in 0..self.bands {
                                for i in rows.clone() {
                                    let y = Self::nearest(i, h, oh);
                                    let Some(y) = y.checked_sub(row0).filter(|y| *y < held_rows) else {
                                        return Err(Error::InvalidArgument(format!("row {i} samples row {y}, which is not held")));
                                    };
                                    let row = &src[b * w * held_rows + y * w..][..w];
                                    for &x in &xs {
                                        out[k] = row[x];
                                        k += 1;
                                    }
                                }
                            }
                        })*
                        _ => unreachable!("the types are checked"),
                    }
                };
            }
            pick!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
            return Ok(out);
        }
        let (dt, oh) = (self.data_type, self.size.1);
        for b in 0..self.bands {
            let values = band(b);
            let valid: Option<Vec<bool>> = self.nodata.map(|nd| values.valid(nd));
            let read = self.read(values, valid.as_deref(), row0);
            crate::pixel::with_data!(&mut out, v => {
                read.read_rows(ow, oh, rows.clone(), &mut v[b * n..(b + 1) * n], |x| convert_value(x, dt) as _)?;
            });
        }
        Ok(out)
    }

    /// The whole level, from the whole level above.
    pub fn level(&self, above: &RasterData) -> Result<RasterData> {
        self.rows(above, 0, 0..self.size.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A level computed strip by strip, from the rows of the level above each strip needs, is the
    /// level computed whole, for every method and strip height; and the whole level is
    /// `gdal_translate -outsize` of the level above (but for nearest neighbour, which samples as
    /// GDAL's overview builder).
    #[test]
    fn levels_computed_by_strips_are_the_level_computed_whole() {
        let (w, h, bands) = (37usize, 29usize, 2usize);
        let values: Vec<f32> = (0..w * h * bands).map(|i| ((i * 7919) % 251) as f32 + if i % 13 == 0 { -999.0 } else { 0.0 }).collect();
        let above = RasterData::F32(values);
        for resampling in [
            Resampling::Nearest,
            Resampling::Bilinear,
            Resampling::Cubic,
            Resampling::CubicSpline,
            Resampling::Lanczos,
            Resampling::Average,
            Resampling::Rms,
            Resampling::Mode,
        ] {
            for nodata in [None, Some(-999.0)] {
                let step = Step { above: (w, h), size: (13, 10), bands, data_type: DataType::F32, nodata, resampling };
                let whole = step.level(&above).unwrap();
                for strip in [1, 2, 3, 4, 7] {
                    let mut by_strips = Vec::new();
                    for y in (0..10).step_by(strip) {
                        let rows = y..(y + strip).min(10);
                        let need = step.needed(rows.clone()).unwrap();
                        let held: Vec<f32> = (0..bands)
                            .flat_map(|b| {
                                let RasterData::F32(v) = &above else { unreachable!() };
                                v[b * w * h + need.start * w..b * w * h + need.end * w].to_vec()
                            })
                            .collect();
                        let part = step.rows(&RasterData::F32(held), need.start, rows.clone()).unwrap();
                        by_strips.push((rows, part));
                    }
                    // The strips' rows, band after band, as the whole level holds them.
                    let mut joined = vec![0f32; 13 * 10 * bands];
                    for (rows, part) in &by_strips {
                        let RasterData::F32(p) = part else { unreachable!() };
                        let n = rows.len() * 13;
                        for b in 0..bands {
                            joined[b * 130 + rows.start * 13..][..n].copy_from_slice(&p[b * n..(b + 1) * n]);
                        }
                    }
                    assert_eq!(RasterData::F32(joined).to_f64_vec(), whole.to_f64_vec(), "{resampling:?} {nodata:?} by {strip}");
                }
                if resampling != Resampling::Nearest {
                    let cfg = crate::RasterConfig {
                        cols: w,
                        rows: h,
                        bands,
                        cell_size: 1.0,
                        nodata: nodata.unwrap_or(f64::NAN),
                        data_type: DataType::F32,
                        ..Default::default()
                    };
                    let mut r = crate::Raster::new(cfg);
                    r.data = above.clone();
                    let ds = crate::RasterDataset::new(r, nodata.is_some());
                    let o = crate::ops::translate::TranslateOptions {
                        out_size: Some((crate::ops::translate::Size::Pixels(13), crate::ops::translate::Size::Pixels(10))),
                        resampling: Some(resampling),
                        ..Default::default()
                    };
                    let translated = crate::ops::translate::translate(&ds, &o).unwrap();
                    assert_eq!(translated.raster.data.to_f64_vec(), whole.to_f64_vec(), "{resampling:?} {nodata:?}: as gdal_translate");
                }
            }
        }
    }

    /// The half-size average of whole-number bands, written with or without a nodata value among the
    /// pixels, is each 2 x 2 block's average of its valid pixels rounded half up (the nodata value
    /// when none is valid), whichever of the average's code paths a window takes: a window of more
    /// than 1024 x 1024 pixels is cut in two chunks, of which only the first holds nodata.
    #[test]
    fn half_size_averages_of_integer_bands_are_those_of_each_block() {
        let (w, h) = (2100usize, 520usize);
        for (data_type, nodata) in [(DataType::U8, None), (DataType::U8, Some(0.0)), (DataType::U16, None), (DataType::U16, Some(0.0))] {
            for bands in [1usize, 4] {
                let top = if data_type == DataType::U8 { 251 } else { 60_000 };
                let mut v: Vec<u32> = (0..bands * w * h).map(|i| 1 + (i as u32).wrapping_mul(2_654_435_761) % top).collect();
                if nodata.is_some() {
                    // A lone pixel, a whole block, and a block with three of its four pixels, all in the first chunk.
                    for b in 0..bands {
                        for (x, y) in [(3, 3), (10, 8), (11, 8), (10, 9), (11, 9), (20, 4), (21, 4), (20, 5)] {
                            v[b * w * h + y * w + x] = 0;
                        }
                    }
                }
                let above = if data_type == DataType::U8 {
                    RasterData::U8(v.iter().map(|&x| x as u8).collect())
                } else {
                    RasterData::U16(v.iter().map(|&x| x as u16).collect())
                };
                let step = Step { above: (w, h), size: (w / 2, h / 2), bands, data_type, nodata, resampling: Resampling::Average };
                let level = step.level(&above).unwrap().to_f64_vec();
                let (ow, oh) = step.size;
                for b in 0..bands {
                    for y in 0..oh {
                        for x in 0..ow {
                            let block = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| v[b * w * h + (2 * y + dy) * w + 2 * x + dx]);
                            let valid: Vec<u32> = block.iter().copied().filter(|&p| nodata != Some(p as f64)).collect();
                            let want = if valid.is_empty() {
                                nodata.unwrap()
                            } else {
                                (valid.iter().sum::<u32>() as f64 / valid.len() as f64 + 0.5).floor()
                            };
                            assert_eq!(level[b * ow * oh + y * ow + x], want, "{data_type:?} {nodata:?} band {b} at ({x}, {y})");
                        }
                    }
                }
            }
        }
    }

    /// An average is computed in chunk rows of GDAL's (of about 1024 x 1024 source pixels), and the rows a
    /// chunk row reads are those of its chunks alone; another method has none.
    #[test]
    fn an_average_is_computed_in_chunk_rows_that_read_their_own_source_rows() {
        let step = |size: usize, resampling| Step {
            above: (2 * size, 2 * size),
            size: (size, size),
            bands: 2,
            data_type: DataType::U16,
            nodata: None,
            resampling,
        };
        assert_eq!(step(650, Resampling::Average).chunk_rows(), Some(325));
        assert_eq!(step(300, Resampling::Average).chunk_rows(), Some(300));
        assert_eq!(step(650, Resampling::Nearest).chunk_rows(), None);
        assert_eq!(step(650, Resampling::Bilinear).chunk_rows(), None);
        let s = step(650, Resampling::Average);
        let (first, second) = (s.needed(0..325).unwrap(), s.needed(325..650).unwrap());
        assert_eq!((first, second), (0..651, 650..1300), "the chunk rows share one source row");
        // A read of one row holds the source rows of its whole chunk row: no `per_read` bounds them.
        assert_eq!(s.needed(0..1).unwrap(), 0..651);
    }
}
