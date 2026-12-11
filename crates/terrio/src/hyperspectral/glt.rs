// SPDX-FileCopyrightText: Copyright (c) 2024 Erik Bolch <ebolch@contractor.usgs.gov>
// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: Apache-2.0 AND MIT
//
// GLT orthorectification and EMIT mask unpacking adapted from nasa/EMIT-Data-Resources
// (Apache-2.0) and opengeos/HyperCoast (emit.py, MIT).

//! Pure-Rust Geometry Lookup Table (GLT) orthorectification and EMIT mask helpers.

use crate::dataset::fallible;
use crate::raster::CrsInfo;
use crate::{Error, Result};

/// A Geometry Lookup Table (GLT) mapping output grid pixels `(ortho_y, ortho_x)` to 1-based
/// source swath indices `(glt_y, glt_x)`.
///
/// Entries equal to `0` (or negative) mark nodata pixels in the orthorectified grid.
#[derive(Debug, Clone)]
pub struct Glt {
    /// Number of rows (`ortho_y`) in the orthorectified grid.
    pub rows: usize,
    /// Number of columns (`ortho_x`) in the orthorectified grid.
    pub cols: usize,
    /// 1-based source column (`crosstrack`) index per output pixel, row-major (`rows * cols`).
    pub glt_x: Vec<i32>,
    /// 1-based source row (`downtrack`) index per output pixel, row-major (`rows * cols`).
    pub glt_y: Vec<i32>,
    /// GDAL-style affine geotransform `[x0, dx, rx, y0, ry, dy]` of the orthorectified grid.
    pub geo_transform: [f64; 6],
    /// Coordinate reference system of the orthorectified grid.
    pub crs: CrsInfo,
}

impl Glt {
    /// Constructs a validated [`Glt`].
    pub fn new(rows: usize, cols: usize, glt_x: Vec<i32>, glt_y: Vec<i32>, geo_transform: [f64; 6], crs: CrsInfo) -> Result<Self> {
        let len = fallible::len(&[rows, cols], "a GLT grid")?;
        if glt_x.len() != len || glt_y.len() != len {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral: GLT array lengths ({}, {}) do not match grid {}x{}",
                glt_x.len(),
                glt_y.len(),
                rows,
                cols
            )));
        }
        Ok(Self { rows, cols, glt_x, glt_y, geo_transform, crs })
    }

    /// Computes pixel-center `(x_coords, y_coords)` vectors for the orthorectified grid.
    pub fn coord_vectors(&self) -> (Vec<f64>, Vec<f64>) {
        let gt = self.geo_transform;
        let xs = (0..self.cols).map(|c| (gt[0] + 0.5 * gt[1]) + (c as f64) * gt[1]).collect();
        let ys = (0..self.rows).map(|r| (gt[3] + 0.5 * gt[5]) + (r as f64) * gt[5]).collect();
        (xs, ys)
    }

    /// Returns the bounding 0-based source window `(row_start, row_end, col_start, col_end)`
    /// (half-open) referenced by all valid GLT entries, or `None` if all entries are nodata.
    pub fn source_bounds(&self, src_rows: usize, src_cols: usize) -> Option<(usize, usize, usize, usize)> {
        let mut r_min = usize::MAX;
        let mut r_max = 0usize;
        let mut c_min = usize::MAX;
        let mut c_max = 0usize;
        for (&gx, &gy) in self.glt_x.iter().zip(&self.glt_y) {
            if gx <= 0 || gy <= 0 {
                continue;
            }
            let r = (gy - 1) as usize;
            let c = (gx - 1) as usize;
            if r < src_rows && c < src_cols {
                r_min = r_min.min(r);
                r_max = r_max.max(r + 1);
                c_min = c_min.min(c);
                c_max = c_max.max(c + 1);
            }
        }
        (r_min < r_max && c_min < c_max).then_some((r_min, r_max, c_min, c_max))
    }

    /// Crops the GLT grid to a bounding box `[xmin, ymin, xmax, ymax]` in the GLT's CRS without
    /// modifying the underlying 1-based source indices.
    pub fn crop_bbox(&self, xmin: f64, ymin: f64, xmax: f64, ymax: f64) -> Result<Self> {
        let gt = self.geo_transform;
        if gt[1] == 0.0 || gt[5] == 0.0 || gt[2] != 0.0 || gt[4] != 0.0 {
            return Err(Error::Unsupported("hyperspectral: GLT crop_bbox requires a north-up/south-up unrotated geotransform".into()));
        }
        const EPS: f64 = 1e-9;
        let (x0, x1) = (xmin.min(xmax), xmin.max(xmax));
        let (y0, y1) = (ymin.min(ymax), ymin.max(ymax));

        let (c_lo, c_hi) =
            if gt[1] > 0.0 { ((x0 - gt[0]) / gt[1], (x1 - gt[0]) / gt[1]) } else { ((x1 - gt[0]) / gt[1], (x0 - gt[0]) / gt[1]) };
        let c_start = (c_lo + EPS).floor().clamp(0.0, self.cols as f64) as usize;
        let c_end = (c_hi - EPS).ceil().clamp(0.0, self.cols as f64) as usize;

        let (r_lo, r_hi) =
            if gt[5] < 0.0 { ((y1 - gt[3]) / gt[5], (y0 - gt[3]) / gt[5]) } else { ((y0 - gt[3]) / gt[5], (y1 - gt[3]) / gt[5]) };
        let r_start = (r_lo + EPS).floor().clamp(0.0, self.rows as f64) as usize;
        let r_end = (r_hi - EPS).ceil().clamp(0.0, self.rows as f64) as usize;

        if r_start >= r_end || c_start >= c_end {
            return Err(Error::InvalidArgument("hyperspectral: crop bounding box does not intersect the GLT grid".into()));
        }
        let new_rows = r_end - r_start;
        let new_cols = c_end - c_start;
        let new_len = fallible::len(&[new_rows, new_cols], "a cropped GLT grid")?;
        let mut glt_x = Vec::with_capacity(new_len);
        let mut glt_y = Vec::with_capacity(new_len);
        for r in r_start..r_end {
            let row_off = r * self.cols;
            glt_x.extend_from_slice(&self.glt_x[row_off + c_start..row_off + c_end]);
            glt_y.extend_from_slice(&self.glt_y[row_off + c_start..row_off + c_end]);
        }
        let new_gt = [gt[0] + (c_start as f64) * gt[1], gt[1], 0.0, gt[3] + (r_start as f64) * gt[5], 0.0, gt[5]];
        Ok(Self { rows: new_rows, cols: new_cols, glt_x, glt_y, geo_transform: new_gt, crs: self.crs.clone() })
    }

    /// Applies the GLT to a band-major `[bands, src_rows, src_cols]` `f32` source buffer (which
    /// may represent a sub-window starting at `(src_row_off, src_col_off)` in the full source
    /// swath) and produces a band-major `[bands, self.rows, self.cols]` `f32` orthorectified grid.
    ///
    /// Nodata GLT entries and source pixels equal to `fill_value` become `f32::NAN`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_f32(
        &self,
        src: &[f32],
        bands: usize,
        src_rows: usize,
        src_cols: usize,
        src_row_off: usize,
        src_col_off: usize,
        fill_value: Option<f32>,
    ) -> Result<Vec<f32>> {
        let src_plane = fallible::len(&[src_rows, src_cols], "a GLT source plane")?;
        let expected_src = fallible::len(&[bands, src_plane], "a GLT source buffer")?;
        if src.len() != expected_src {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral: GLT source buffer length {} does not match {}x{}x{}",
                src.len(),
                bands,
                src_rows,
                src_cols
            )));
        }
        let dst_plane = fallible::len(&[self.rows, self.cols], "a GLT output plane")?;
        let dst_len = fallible::len(&[bands, dst_plane], "a GLT output buffer")?;
        let mut out = fallible::filled(dst_len, f32::NAN, "a GLT orthorectified cube")?;

        // Precompute valid (dst_idx, src_idx) pairs once so multi-band orthorectification is a
        // tight cache-friendly scatter/gather across bands.
        let mut mapping: Vec<(usize, usize)> = Vec::new();
        for (dst_idx, (&gx, &gy)) in self.glt_x.iter().zip(&self.glt_y).enumerate() {
            if gx <= 0 || gy <= 0 {
                continue;
            }
            let r = (gy - 1) as usize;
            let c = (gx - 1) as usize;
            if r >= src_row_off && r < src_row_off + src_rows && c >= src_col_off && c < src_col_off + src_cols {
                let src_idx = (r - src_row_off) * src_cols + (c - src_col_off);
                mapping.push((dst_idx, src_idx));
            }
        }

        for b in 0..bands {
            let s_band = &src[b * src_plane..(b + 1) * src_plane];
            let d_band = &mut out[b * dst_plane..(b + 1) * dst_plane];
            if let Some(fv) = fill_value {
                for &(dst_idx, src_idx) in &mapping {
                    let v = s_band[src_idx];
                    if v != fv && !v.is_nan() {
                        d_band[dst_idx] = v;
                    }
                }
            } else {
                for &(dst_idx, src_idx) in &mapping {
                    d_band[dst_idx] = s_band[src_idx];
                }
            }
        }
        Ok(out)
    }

    /// Applies the GLT to a single 2-D `[src_rows, src_cols]` array (for example EMIT `elev`).
    pub fn apply_2d_f32(&self, src: &[f32], src_rows: usize, src_cols: usize, fill_value: Option<f32>) -> Result<Vec<f32>> {
        self.apply_f32(src, 1, src_rows, src_cols, 0, 0, fill_value)
    }

    /// Looks up the 0-based source `(row, col)` corresponding to orthorectified pixel `(ortho_row, ortho_col)`.
    pub fn lookup(&self, ortho_row: usize, ortho_col: usize) -> Option<(usize, usize)> {
        if ortho_row >= self.rows || ortho_col >= self.cols {
            return None;
        }
        let idx = ortho_row * self.cols + ortho_col;
        let gx = self.glt_x[idx];
        let gy = self.glt_y[idx];
        if gx <= 0 || gy <= 0 { None } else { Some(((gy - 1) as usize, (gx - 1) as usize)) }
    }
}

/// Unpacks an EMIT L2A bit-packed `band_mask` array (`[rows, cols, packed_bands]` of `u8`) into
/// `[rows, cols, out_bands]` `0`/`1` flags using MSB-first bit ordering (matching `numpy.unpackbits`).
pub fn unpack_emit_band_mask(packed: &[u8], rows: usize, cols: usize, packed_bands: usize, out_bands: usize) -> Result<Vec<u8>> {
    let pixels = fallible::len(&[rows, cols], "an EMIT band mask")?;
    let expected = fallible::len(&[pixels, packed_bands], "a packed EMIT band mask")?;
    if packed.len() != expected {
        return Err(Error::InvalidArgument(format!(
            "hyperspectral: packed band mask length {} does not match {}x{}x{}",
            packed.len(),
            rows,
            cols,
            packed_bands
        )));
    }
    if out_bands > packed_bands.saturating_mul(8) {
        return Err(Error::InvalidArgument(format!(
            "hyperspectral: requested {out_bands} unpacked bands exceeds {} available bits",
            packed_bands.saturating_mul(8)
        )));
    }
    let out_len = fallible::len(&[pixels, out_bands], "an unpacked EMIT band mask")?;
    let mut out = fallible::filled(out_len, 0u8, "an unpacked EMIT band mask")?;
    for px in 0..pixels {
        let src_row = &packed[px * packed_bands..(px + 1) * packed_bands];
        let dst_row = &mut out[px * out_bands..(px + 1) * out_bands];
        for (b, slot) in dst_row.iter_mut().enumerate() {
            let byte = src_row[b / 8];
            let bit = 7 - (b % 8);
            *slot = (byte >> bit) & 1;
        }
    }
    Ok(out)
}

/// Combines selected binary flag bands from an EMIT L2A `mask` array
/// (`[rows, cols, total_bands]`) into a single `[rows, cols]` `0`/`1` quality mask.
///
/// A pixel is flagged (`1`) when any selected band is strictly positive (`> 0.0`). Fill values
/// (such as `-9999.0` or `NaN`) in one selected band neither set nor clear a flag set in another;
/// a pixel whose selected bands are all `0.0` or fill is left unflagged (`0`). Data bands
/// 5 and 6 are rejected as in HyperCoast.
pub fn build_emit_quality_mask(mask: &[f32], rows: usize, cols: usize, total_bands: usize, quality_bands: &[usize]) -> Result<Vec<u8>> {
    if quality_bands.iter().any(|&b| b == 5 || b == 6) {
        return Err(Error::InvalidArgument(
            "hyperspectral: selected EMIT quality flags include a data band (5 or 6) rather than flag bands".into(),
        ));
    }
    if quality_bands.iter().any(|&b| b >= total_bands) {
        return Err(Error::InvalidArgument(format!("hyperspectral: EMIT quality flag band index out of range for {total_bands} bands")));
    }
    let pixels = fallible::len(&[rows, cols], "an EMIT quality mask")?;
    let expected = fallible::len(&[pixels, total_bands], "an EMIT mask array")?;
    if mask.len() != expected {
        return Err(Error::InvalidArgument(format!(
            "hyperspectral: EMIT mask length {} does not match {}x{}x{}",
            mask.len(),
            rows,
            cols,
            total_bands
        )));
    }
    let mut out = fallible::filled(pixels, 0u8, "an EMIT quality mask")?;
    for (px, slot) in out.iter_mut().enumerate().take(pixels) {
        let base = px * total_bands;
        if quality_bands.iter().any(|&b| mask[base + b] > 0.0) {
            *slot = 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glt_orthorectifies_and_crops_with_1_based_indices() {
        // Source swath 2x2, 2 bands (band-major).
        // Band 0: [[10, 20], [30, -9999]], Band 1: [[100, 200], [300, 400]]
        let src = vec![10.0, 20.0, 30.0, -9999.0, 100.0, 200.0, 300.0, 400.0];
        // Ortho grid 2x3:
        // (0,0)=nodata, (0,1)->src(0,0), (0,2)->src(0,1)
        // (1,0)->src(1,0), (1,1)->src(1,1), (1,2)=nodata
        let glt_x = vec![0, 1, 2, 1, 2, 0];
        let glt_y = vec![0, 1, 1, 2, 2, 0];
        let gt = [10.0, 1.0, 0.0, 20.0, 0.0, -1.0];
        let glt = Glt::new(2, 3, glt_x, glt_y, gt, CrsInfo::from_epsg(4326)).unwrap();

        let (xs, ys) = glt.coord_vectors();
        assert_eq!(xs, vec![10.5, 11.5, 12.5]);
        assert_eq!(ys, vec![19.5, 18.5]);

        let out = glt.apply_f32(&src, 2, 2, 2, 0, 0, Some(-9999.0)).unwrap();
        assert_eq!(out.len(), 2 * 6);
        assert!(out[0].is_nan());
        assert_eq!(out[1], 10.0);
        assert_eq!(out[2], 20.0);
        assert_eq!(out[3], 30.0);
        assert!(out[4].is_nan()); // fill value masked
        assert!(out[5].is_nan());
        assert_eq!(out[6 + 4], 400.0);

        // Crop to x=[11, 13], y=[19, 20] -> row 0, cols 1..3
        let cropped = glt.crop_bbox(11.0, 19.0, 13.0, 20.0).unwrap();
        assert_eq!((cropped.rows, cropped.cols), (1, 2));
        assert_eq!(cropped.geo_transform, [11.0, 1.0, 0.0, 20.0, 0.0, -1.0]);
        assert_eq!(cropped.source_bounds(2, 2), Some((0, 1, 0, 2)));
        // Apply cropped GLT using only the 1x2 source sub-window!
        let sub_src = vec![10.0, 20.0, 100.0, 200.0];
        let sub_out = cropped.apply_f32(&sub_src, 2, 1, 2, 0, 0, Some(-9999.0)).unwrap();
        assert_eq!(sub_out, vec![10.0, 20.0, 100.0, 200.0]);
    }

    #[test]
    fn unpacks_emit_band_mask_and_builds_quality_mask() {
        // 1x1 pixel, 2 packed bytes = 0b1010_0000, 0b0000_0001 -> first 10 bits: 1,0,1,0,0,0,0,0,0,0
        let unpacked = unpack_emit_band_mask(&[0b1010_0000, 0b0000_0001], 1, 1, 2, 10).unwrap();
        assert_eq!(unpacked, vec![1, 0, 1, 0, 0, 0, 0, 0, 0, 0]);

        let mask = vec![0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let q = build_emit_quality_mask(&mask, 1, 2, 7, &[0, 1, 2]).unwrap();
        assert_eq!(q, vec![1, 0]);
        assert!(build_emit_quality_mask(&mask, 1, 2, 7, &[5]).is_err());
    }

    #[test]
    fn emit_quality_mask_preserves_set_flags_when_other_selected_bands_are_fill() {
        // 1x7 cube with 8 bands; select flags 0, 1, 2 (cloud, cirrus, water):
        // px 0: single flag set
        // px 1: flag set + raw -9999 fill
        // px 2: flag set + NaN fill
        // px 3: two flags set
        // px 4: all selected bands 0
        // px 5: all selected bands raw -9999 fill
        // px 6: all selected bands NaN fill
        // px 7: positive non-binary value (2.0) + raw -9999 fill stays flagged
        let mut mask = vec![0.0f32; 8 * 8];
        mask[0] = 1.0;

        mask[8] = 1.0;
        mask[8 + 1] = -9999.0;

        mask[2 * 8] = 1.0;
        mask[2 * 8 + 2] = f32::NAN;

        mask[3 * 8] = 1.0;
        mask[3 * 8 + 2] = 1.0;

        // px 4 stays all zeros

        mask[5 * 8] = -9999.0;
        mask[5 * 8 + 1] = -9999.0;
        mask[5 * 8 + 2] = -9999.0;

        mask[6 * 8] = f32::NAN;
        mask[6 * 8 + 1] = f32::NAN;
        mask[6 * 8 + 2] = f32::NAN;

        mask[7 * 8] = 2.0;
        mask[7 * 8 + 1] = -9999.0;

        let q = build_emit_quality_mask(&mask, 1, 8, 8, &[0, 1, 2]).unwrap();
        assert_eq!(q, vec![1, 1, 1, 1, 0, 0, 0, 1]);
    }
}
