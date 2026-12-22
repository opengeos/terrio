// SPDX-FileCopyrightText: Copyright (c) 2008, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2009-2011, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     alg/gdalsievefilter.cpp

//! Removal of small raster polygons: an equivalent of `gdal_sieve.py` (GDAL's
//! `GDALSieveFilter()`).
//!
//! Connected areas of pixels with the same value (4- or 8-connected) smaller than a threshold
//! take the value of their largest neighbouring area, following chains of small areas to a large
//! enough one, as GDAL does: neighbours are compared in the same scan order, so that ties
//! between equally large neighbours are broken the same way. Masked pixels (the band's nodata
//! by default) are left unchanged and neither merge nor take part in merges.
//!
//! Areas are labelled over runs of equal pixels (the private `rle_ccl` module) read in the band's own type,
//! and their neighbours are compared run by run, at the pixel where GDAL's scan first meets each
//! pair of runs: the outcome is GDAL's, in a few bytes per pixel.

use super::rle_ccl::{self, NONE, Regions};
use super::{BandView, Grid, build_raster_data, convert_value};
use crate::pixel::Pixel;
use crate::raster::{DataType, RasterData};
use crate::{Error, RasterDataset, Result};

/// Which pixels take part in the sieve.
#[derive(Debug, Clone, Default)]
pub enum SieveMask<'a> {
    /// The band's own mask: pixels equal to its nodata value are excluded (the default).
    #[default]
    Default,
    /// All pixels take part (`-nomask`).
    None,
    /// Pixels where band 1 of this raster is 0 are excluded (`-mask`).
    Raster(&'a RasterDataset),
}

/// Options for [`sieve`], named after `gdal_sieve.py`'s.
#[derive(Debug, Clone)]
pub struct SieveOptions<'a> {
    /// The band to sieve, from 1.
    pub band: usize,
    /// Areas smaller than this many pixels are merged (`-st`).
    pub threshold: usize,
    /// Connect diagonal pixels too (`-8`).
    pub eight_connected: bool,
    /// The pixels taking part.
    pub mask: SieveMask<'a>,
}

impl Default for SieveOptions<'_> {
    fn default() -> Self {
        Self { band: 1, threshold: 2, eight_connected: false, mask: SieveMask::Default }
    }
}

/// Which pixels of the band take part.
#[derive(Clone, Copy)]
enum Valid<'a> {
    All,
    /// Those that are not the nodata value of a band of this type.
    Nodata(f64, DataType),
    /// Those where this band (read as GDAL reads it into bytes; `Float32` or not) is not 0.
    Mask(BandView<'a>, bool),
}

impl Valid<'_> {
    fn row<T: Pixel>(self, values: &[T], y: usize, w: usize, out: &mut [bool]) {
        use super::proximity::{float_to_int, store};
        match self {
            Valid::All => out.fill(true),
            Valid::Nodata(nd, dt) => {
                for (o, &x) in out.iter_mut().zip(&values[y * w..(y + 1) * w]) {
                    *o = super::gdal_nodata_valid(x.to_f64(), nd, dt);
                }
            }
            Valid::Mask(m, single) => {
                let m = m.slice(y * w..(y + 1) * w);
                for (x, o) in out.iter_mut().enumerate() {
                    let v = m.get(x);
                    *o = if single { store(v as f32, DataType::U8) } else { float_to_int(v, DataType::U8) } != 0.0;
                }
            }
        }
    }
}

/// Merges areas smaller than a threshold into their largest neighbours, as `gdal_sieve.py`
/// does. The output has the source's type, georeferencing and nodata value.
pub fn sieve(ds: &RasterDataset, o: &SieveOptions) -> Result<RasterDataset> {
    let r = &ds.raster;
    if o.band == 0 || o.band > r.bands {
        return Err(Error::InvalidArgument(format!("the raster has no band {}", o.band)));
    }
    let (w, h) = (r.cols, r.rows);
    let valid = match &o.mask {
        SieveMask::None => Valid::All,
        SieveMask::Raster(m) => {
            if (m.raster.cols, m.raster.rows) != (w, h) || m.raster.bands == 0 {
                return Err(Error::InvalidArgument("the mask's size differs from the raster's".into()));
            }
            Valid::Mask(BandView::of(&m.raster, 0), m.raster.data_type == DataType::F32)
        }
        SieveMask::Default => match ds.band_nodata(o.band) {
            None => Valid::All,
            Some(nd) => Valid::Nodata(nd, r.data_type),
        },
    };
    use super::proximity::{float_to_int, store};
    // Areas are of equal values as GDAL reads them into 64-bit integers: natively for types up
    // to 32 bits (which it reads exactly).
    let wide = |v: f64| float_to_int(v, DataType::I64) as i64;
    let s = Sieve { ds, o, valid };
    let data = match BandView::of(r, o.band - 1) {
        BandView::U8(v) => RasterData::U8(s.run(v, |x| x, |k| k as i64)?),
        BandView::I8(v) => RasterData::I8(s.run(v, |x| x, |k| k as i64)?),
        BandView::U16(v) => RasterData::U16(s.run(v, |x| x, |k| k as i64)?),
        BandView::I16(v) => RasterData::I16(s.run(v, |x| x, |k| k as i64)?),
        BandView::U32(v) => RasterData::U32(s.run(v, |x| x, |k| k as i64)?),
        BandView::I32(v) => RasterData::I32(s.run(v, |x| x, |k| k as i64)?),
        BandView::U64(v) => RasterData::U64(s.run(v, |x| wide(x as f64), |k| k)?),
        BandView::I64(v) => RasterData::I64(s.run(v, |x| wide(x as f64), |k| k)?),
        BandView::F32(v) => RasterData::F32(quiet(s.run(v, |x| store(x, DataType::I64) as i64, |k| k)?)),
        BandView::F64(v) => RasterData::F64(s.run(v, wide, |k| k)?),
    };
    Ok(build_raster_data(Grid::of(r), data, 1, ds.band_nodata(o.band), &ds.crs())?.unreferenced_as(ds))
}

/// Quiets signaling NaNs, as the conversions of `Float32` samples through `f64` and back did (so
/// that unmerged pixels keep the bits they had): the quiet bit is set, sign and payload kept.
fn quiet(mut values: Vec<f32>) -> Vec<f32> {
    let len = crate::par::chunk_len(values.len(), 1 << 16);
    crate::par::chunks_mut(&mut values, len, |_, chunk| {
        for x in chunk.iter_mut().filter(|x| x.is_nan()) {
            *x = f32::from_bits(x.to_bits() | 0x0040_0000);
        }
    });
    values
}

struct Sieve<'a> {
    ds: &'a RasterDataset,
    o: &'a SieveOptions<'a>,
    valid: Valid<'a>,
}

impl Sieve<'_> {
    /// Sieves `values` (the band), whose areas are of equal `key`s; `value` gives the integer
    /// value of a key, which the pixels of a merged area take.
    fn run<T: Pixel, K: PartialEq + Copy + Send + Sync>(
        &self,
        values: &[T],
        key: impl Fn(T) -> K + Sync + Send,
        value: impl Fn(K) -> i64 + Sync + Send,
    ) -> Result<Vec<T>> {
        let (w, h) = (self.ds.raster.cols, self.ds.raster.rows);
        let valid = self.valid;
        let regions = rle_ccl::label(w, h, self.o.eight_connected, |y, out| valid.row(values, y, w, out), |y, x| key(values[y * w + x]))?;
        let dest = merges(&regions, w, h, self.o.eight_connected, self.o.threshold)?;
        let Regions { row_start, start, end, region, key: keys } = regions;
        let dt = self.ds.raster.data_type;
        // Unmerged pixels keep their samples, as converted through `f64` and back (which 64-bit
        // integers do not survive exactly). Merged ones take their new area's integer value
        // (matching GDAL 3.13's GDALSieveFilter).
        let mut out = values.to_vec();
        let lossy = matches!(dt, DataType::U64 | DataType::I64);
        let merged = dest.iter().any(|d| *d != NONE);
        if w > 0 && (lossy || merged) {
            crate::par::chunks_mut(&mut out, w, |y, row| {
                if lossy {
                    for x in row.iter_mut() {
                        *x = T::from_f64(convert_value(x.to_f64(), dt));
                    }
                }
                for i in (row_start[y]..row_start[y + 1]).filter(|_| merged) {
                    let d = dest[region[i] as usize];
                    if d != NONE {
                        let v = T::from_f64(convert_value(value(keys[d as usize]) as f64, dt));
                        row[start[i] as usize..end[i] as usize].fill(v);
                    }
                }
            });
        }
        Ok(out)
    }
}

/// The area each area merges into ([`NONE`] for those that stay): areas smaller than `threshold`
/// follow their largest neighbours (the first met in GDAL's scan among equally large ones) to the
/// first area large enough, unless the chain ends or loops before one.
fn merges<K>(regions: &Regions<K>, w: usize, h: usize, eight: bool, threshold: usize) -> Result<Vec<u32>> {
    let n = regions.count();
    // Walk marks, beside area numbers.
    const UNSEEN: u32 = NONE - 1;
    const WALKING: u32 = NONE - 2;
    if n >= WALKING as usize {
        return Err(Error::ResourceLimit(format!("{n} areas are too many to sieve")));
    }
    let (start, end, region) = (&regions.start, &regions.end, &regions.region);
    // Sizes saturate as GDAL's 32-bit counts do.
    let mut sizes = vec![0u32; n];
    for i in 0..start.len() {
        let s = &mut sizes[region[i] as usize];
        *s = (*s as u64 + (end[i] - start[i]) as u64).min(i32::MAX as u64) as u32;
    }
    let threshold = threshold.min(i64::MAX as usize) as u64;
    let large = |a: u32| sizes[a as usize] as u64 >= threshold;
    // Without small areas, nothing merges: their neighbours do not matter.
    if (0..n as u32).all(large) {
        return Ok(vec![NONE; n]);
    }
    // The largest neighbour of each area. GDAL compares each pixel with its neighbours above
    // (up, up-left, up-right) then left, keeping a neighbour only when strictly larger: the first
    // largest met wins, so comparing each pair of touching runs once, where the scan first meets
    // it and in the scan's order, gives the same neighbours (a pair met again changes nothing).
    let mut big = vec![NONE; n];
    let mut compare = |a: u32, b: u32| {
        if a == b {
            return;
        }
        let (a, b) = (a as usize, b as usize);
        if big[a] == NONE || sizes[big[a] as usize] < sizes[b] {
            big[a] = b as u32;
        }
        if big[b] == NONE || sizes[big[b] as usize] < sizes[a] {
            big[b] = a as u32;
        }
    };
    for y in 0..h {
        let row = regions.row(y);
        let above = if y > 0 { regions.row(y - 1) } else { row.start..row.start };
        let mut j = above.start;
        for i in row.clone() {
            let (s, e, a) = (start[i], end[i], region[i]);
            // Runs above that end before this run's reach touch neither it nor the next runs.
            let reach = if eight { s.saturating_sub(1) } else { s };
            while j < above.end && end[j] <= reach {
                j += 1;
            }
            let containing = |c: u32| {
                let mut k = j;
                while k < above.end && end[k] <= c {
                    k += 1;
                }
                (k < above.end && start[k] <= c).then_some(k)
            };
            // The run's first pixel: up, up-left, up-right, then left.
            if let Some(k) = containing(s) {
                compare(a, region[k]);
            }
            if eight {
                if s > 0
                    && let Some(k) = containing(s - 1)
                {
                    compare(a, region[k]);
                }
                if (s as usize) + 1 < w
                    && let Some(k) = containing(s + 1)
                {
                    compare(a, region[k]);
                }
            }
            if i > row.start && end[i - 1] == s {
                compare(a, region[i - 1]);
            }
            // The runs above met later along the run: first up-right of the pixel before them
            // (8-connectedness), or up of their first pixel.
            let (from, to) = if eight { (s + 2, e + 1) } else { (s + 1, e) };
            let mut k = j;
            while k < above.end && start[k] < to {
                if start[k] >= from {
                    compare(a, region[k]);
                }
                k += 1;
            }
        }
    }
    // Follow the chains: each small area reaches the first large enough area on its chain, or
    // none. The answer is shared by every area walked through, so each is walked once.
    let mut dest = vec![UNSEEN; n];
    let mut path = Vec::new();
    for i in 0..n as u32 {
        if dest[i as usize] != UNSEEN {
            continue;
        }
        if large(i) || big[i as usize] == NONE {
            dest[i as usize] = NONE;
            continue;
        }
        path.clear();
        let mut cur = i;
        let found = loop {
            dest[cur as usize] = WALKING;
            path.push(cur);
            let next = big[cur as usize];
            if next == NONE {
                break NONE;
            }
            if large(next) {
                break next;
            }
            match dest[next as usize] {
                UNSEEN => cur = next,
                WALKING => break NONE,
                d => break d,
            }
        };
        for &p in &path {
            dest[p as usize] = found;
        }
    }
    Ok(dest)
}

/// GDAL's nodata mask: pixels equal to the nodata value (NaN matching NaN; floats compared with
/// GDAL's tolerance). The sieve reads its mask from the band in its own type
/// ([`nodata_mask_view`]); this one serves the tests' references.
#[cfg(test)]
pub(crate) fn nodata_mask(values: &[f64], nd: f64, dt: DataType) -> Vec<bool> {
    values.iter().map(|v| super::gdal_nodata_valid(*v, nd, dt)).collect()
}

/// Typed mask without allocating a widened f64 copy of the band.
pub(crate) fn nodata_mask_view(view: super::BandView<'_>, nd: f64, dt: DataType) -> Vec<bool> {
    let mut out = vec![false; view.len()];
    let len = crate::par::chunk_len(out.len(), 1 << 16);
    crate::par::chunks_mut(&mut out, len, |i, chunk| {
        let base = i * len;
        for (k, slot) in chunk.iter_mut().enumerate() {
            *slot = super::gdal_nodata_valid(view.get(base + k), nd, dt);
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::super::build_raster;
    use super::*;

    fn ds(values: Vec<f64>, w: usize, h: usize, nodata: Option<f64>) -> RasterDataset {
        let grid = Grid { width: w, height: h, geo_transform: [0.0, 1.0, 0.0, h as f64, 0.0, -1.0] };
        build_raster(grid, vec![values], DataType::U8, nodata, &crate::crs::SpatialRef::default(), super::super::convert_value).unwrap()
    }

    #[test]
    fn removes_small_areas() {
        #[rustfmt::skip]
        let v = vec![
            1.0, 1.0, 1.0, 2.0, 2.0,
            1.0, 3.0, 1.0, 2.0, 2.0,
            1.0, 1.0, 1.0, 2.0, 4.0,
        ];
        let src = ds(v, 5, 3, None);
        let out = sieve(&src, &SieveOptions { threshold: 2, ..Default::default() }).unwrap();
        assert_eq!(out.raster.get(0, 1, 1), 1.0);
        assert_eq!(out.raster.get(0, 2, 4), 2.0);
        assert_eq!(out.raster.get(0, 0, 3), 2.0);
        // The nodata value is masked out: the single 4 stays.
        let src = ds(vec![1.0, 1.0, 4.0, 1.0, 1.0, 1.0], 3, 2, Some(4.0));
        let out = sieve(&src, &SieveOptions::default()).unwrap();
        assert_eq!(out.raster.get(0, 0, 2), 4.0);
        assert_eq!(out.nodata(), Some(4.0));
        let out = sieve(&src, &SieveOptions { mask: SieveMask::None, ..Default::default() }).unwrap();
        assert_eq!(out.raster.get(0, 0, 2), 1.0);
    }

    #[test]
    fn connectivity() {
        #[rustfmt::skip]
        let v = vec![
            5.0, 0.0, 0.0,
            0.0, 5.0, 0.0,
            0.0, 0.0, 0.0,
        ];
        let four = sieve(&ds(v.clone(), 3, 3, None), &SieveOptions { threshold: 2, ..Default::default() }).unwrap();
        assert_eq!(four.raster.get(0, 1, 1), 0.0);
        let eight = sieve(&ds(v, 3, 3, None), &SieveOptions { threshold: 2, eight_connected: true, ..Default::default() }).unwrap();
        assert_eq!(eight.raster.get(0, 1, 1), 5.0);
    }

    /// The implementation before run-length labelling, unchanged, kept to check that the output
    /// does not change by a bit.
    mod reference {
        use super::super::super::{Grid, build_raster};
        use super::super::{SieveMask, SieveOptions, nodata_mask};
        use crate::raster::DataType;
        use crate::{Error, RasterDataset, Result};

        fn find(parent: &mut [u32], mut i: u32) -> u32 {
            while parent[i as usize] != i {
                parent[i as usize] = parent[parent[i as usize] as usize];
                i = parent[i as usize];
            }
            i
        }

        /// The connected areas of a band: an area id per pixel (`u32::MAX` for masked pixels) and the
        /// number of areas.
        fn label(values: &[i64], valid: &[bool], w: usize, h: usize, eight: bool) -> (Vec<u32>, usize) {
            const NONE: u32 = u32::MAX;
            let mut ids = vec![NONE; w * h];
            let mut parent: Vec<u32> = Vec::new();
            for y in 0..h {
                for x in 0..w {
                    let p = y * w + x;
                    if !valid[p] {
                        continue;
                    }
                    let v = values[p];
                    let mut neighbours = [NONE; 4];
                    let mut k = 0;
                    let mut look = |q: usize, nb: &mut [u32; 4]| {
                        if valid[q] && values[q] == v {
                            nb[k] = ids[q];
                            k += 1;
                        }
                    };
                    if x > 0 {
                        look(p - 1, &mut neighbours);
                    }
                    if y > 0 {
                        look(p - w, &mut neighbours);
                        if eight && x > 0 {
                            look(p - w - 1, &mut neighbours);
                        }
                        if eight && x + 1 < w {
                            look(p - w + 1, &mut neighbours);
                        }
                    }
                    let mut id = NONE;
                    for &n in neighbours.iter().filter(|n| **n != NONE) {
                        let r = find(&mut parent, n);
                        if id == NONE {
                            id = r;
                        } else if r != id {
                            let (a, b) = (id.min(r), id.max(r));
                            parent[b as usize] = a;
                            id = a;
                        }
                    }
                    if id == NONE {
                        id = parent.len() as u32;
                        parent.push(id);
                    }
                    ids[p] = id;
                }
            }
            // Number the areas compactly.
            let mut compact = vec![NONE; parent.len()];
            let mut n = 0usize;
            for i in 0..parent.len() as u32 {
                let r = find(&mut parent, i);
                if compact[r as usize] == NONE {
                    compact[r as usize] = n as u32;
                    n += 1;
                }
                compact[i as usize] = compact[r as usize];
            }
            for id in ids.iter_mut().filter(|i| **i != NONE) {
                *id = compact[*id as usize];
            }
            (ids, n)
        }

        /// Merges areas smaller than a threshold into their largest neighbours, as `gdal_sieve.py`
        /// does. The output has the source's type, georeferencing and nodata value.
        pub fn sieve(ds: &RasterDataset, o: &SieveOptions) -> Result<RasterDataset> {
            let r = &ds.raster;
            if o.band == 0 || o.band > r.bands {
                return Err(Error::InvalidArgument(format!("the raster has no band {}", o.band)));
            }
            let (w, h) = (r.cols, r.rows);
            let raw = super::super::super::band_f64(r, o.band - 1);
            let values: Vec<i64> =
                super::super::super::proximity::read_ints(ds, o.band, DataType::I64).into_iter().map(|v| v as i64).collect();
            let valid: Vec<bool> = match &o.mask {
                SieveMask::None => vec![true; w * h],
                SieveMask::Raster(m) => {
                    if (m.raster.cols, m.raster.rows) != (w, h) || m.raster.bands == 0 {
                        return Err(Error::InvalidArgument("the mask's size differs from the raster's".into()));
                    }
                    super::super::super::proximity::read_ints(m, 1, DataType::U8).into_iter().map(|v| v != 0.0).collect()
                }
                SieveMask::Default => match ds.band_nodata(o.band) {
                    None => vec![true; w * h],
                    Some(nd) => nodata_mask(&raw, nd, r.data_type),
                },
            };
            let (ids, n) = label(&values, &valid, w, h, o.eight_connected);
            let mut sizes = vec![0usize; n];
            let mut value_of = vec![0i64; n];
            for (p, id) in ids.iter().enumerate() {
                if *id != u32::MAX {
                    sizes[*id as usize] += 1;
                    value_of[*id as usize] = values[p];
                }
            }
            let sizes: Vec<i64> = sizes.into_iter().map(|s| s.min(i32::MAX as usize) as i64).collect();
            // The largest neighbour of each area, compared in GDAL's scan order.
            let mut big = vec![-1i64; n];
            let mut compare = |a: u32, b: u32| {
                if a == u32::MAX || b == u32::MAX || a == b {
                    return;
                }
                let (a, b) = (a as usize, b as usize);
                if big[a] == -1 || sizes[big[a] as usize] < sizes[b] {
                    big[a] = b as i64;
                }
                if big[b] == -1 || sizes[big[b] as usize] < sizes[a] {
                    big[b] = a as i64;
                }
            };
            for y in 0..h {
                for x in 0..w {
                    let p = y * w + x;
                    if y > 0 {
                        compare(ids[p], ids[p - w]);
                        if x > 0 && o.eight_connected {
                            compare(ids[p], ids[p - w - 1]);
                        }
                        if x + 1 < w && o.eight_connected {
                            compare(ids[p], ids[p - w + 1]);
                        }
                    }
                    if x > 0 {
                        compare(ids[p], ids[p - 1]);
                    }
                }
            }
            let threshold = o.threshold.min(i64::MAX as usize) as i64;
            for i in 0..n {
                if sizes[i] >= threshold {
                    big[i] = -1;
                    continue;
                }
                if big[i] == -1 {
                    continue;
                }
                let mut visited = std::collections::HashSet::from([i as i64]);
                let mut fin = i as i64;
                let mut found = false;
                loop {
                    fin = big[fin as usize];
                    if fin < 0 {
                        break;
                    }
                    if sizes[fin as usize] >= threshold {
                        found = true;
                        break;
                    }
                    if !visited.insert(fin) {
                        break;
                    }
                }
                if !found {
                    big[i] = -1;
                    continue;
                }
                let mut cur = i as i64;
                while big[cur as usize] != fin {
                    let next = big[cur as usize];
                    big[cur as usize] = fin;
                    cur = next;
                }
            }
            // Pixels of merged areas take their new area's integer label (matching GDAL 3.13's
            // GDALSieveFilter); unmerged and masked pixels keep their original source samples
            // (preserving NaN nodata and float precision).
            let out: Vec<f64> = (0..w * h)
                .map(|p| {
                    let id = ids[p];
                    if id != u32::MAX && big[id as usize] != -1 { value_of[big[id as usize] as usize] as f64 } else { raw[p] }
                })
                .collect();
            build_raster(Grid::of(r), vec![out], r.data_type, ds.band_nodata(o.band), &ds.crs(), super::super::super::convert_value)
        }
    }

    /// The samples' bits.
    fn bits(d: &RasterData) -> Vec<u64> {
        match d {
            RasterData::U8(v) => v.iter().map(|x| *x as u64).collect(),
            RasterData::I8(v) => v.iter().map(|x| *x as u8 as u64).collect(),
            RasterData::U16(v) => v.iter().map(|x| *x as u64).collect(),
            RasterData::I16(v) => v.iter().map(|x| *x as u16 as u64).collect(),
            RasterData::U32(v) => v.iter().map(|x| *x as u64).collect(),
            RasterData::I32(v) => v.iter().map(|x| *x as u32 as u64).collect(),
            RasterData::U64(v) => v.clone(),
            RasterData::I64(v) => v.iter().map(|x| *x as u64).collect(),
            RasterData::F32(v) => v.iter().map(|x| x.to_bits() as u64).collect(),
            RasterData::F64(v) => v.iter().map(|x| x.to_bits()).collect(),
        }
    }

    /// Whether two rasters are the same to the bit: type, nodata, samples and georeferencing.
    fn same(a: &RasterDataset, b: &RasterDataset) -> bool {
        a.raster.data_type == b.raster.data_type
            && (a.raster.cols, a.raster.rows, a.raster.bands) == (b.raster.cols, b.raster.rows, b.raster.bands)
            && a.nodata().map(f64::to_bits) == b.nodata().map(f64::to_bits)
            && bits(&a.raster.data) == bits(&b.raster.data)
            && a.geo_transform().map(f64::to_bits) == b.geo_transform().map(f64::to_bits)
    }

    #[test]
    fn same_output_as_pixel_labelling() {
        use crate::ops::rle_ccl::testing::{random_dataset, splitmix};
        let types = [
            DataType::U8,
            DataType::I8,
            DataType::U16,
            DataType::I16,
            DataType::U32,
            DataType::I32,
            DataType::U64,
            DataType::I64,
            DataType::F32,
            DataType::F64,
        ];
        let sizes = [(1, 1), (1, 9), (9, 1), (2, 2), (5, 4), (13, 11), (40, 37), (64, 70)];
        let mut state = 0x51E7_E000u64;
        let mut cases = 0;
        for _ in 0..12 {
            for &dt in &types {
                for &(w, h) in &sizes {
                    let (mut ds, mask) = random_dataset(&mut state, dt, w, h);
                    // Sieved rasters are north-up.
                    ds.set_geo_transform([100.0, 10.0, 0.0, 200.0, 0.0, -10.0]);
                    let masks = [SieveMask::Default, SieveMask::None];
                    for m in masks.iter().cloned().chain(mask.as_ref().map(SieveMask::Raster)) {
                        for eight in [false, true] {
                            let thresholds = [0, 1, 2, 3, 5, 12, 400, i32::MAX as usize + 1, usize::MAX];
                            let threshold = thresholds[(splitmix(&mut state) % thresholds.len() as u64) as usize];
                            let o = SieveOptions { threshold, eight_connected: eight, mask: m.clone(), ..Default::default() };
                            let want = reference::sieve(&ds, &o).unwrap();
                            let got = sieve(&ds, &o).unwrap();
                            assert!(same(&got, &want), "{dt:?} {w}x{h} eight={eight} threshold={threshold}");
                            let one = crate::par::with_thread_limit(1, || sieve(&ds, &o).unwrap());
                            assert!(same(&one, &got), "1T vs NT {dt:?} {w}x{h}");
                            cases += 1;
                        }
                    }
                }
            }
        }
        assert!(cases > 12 * 10 * 8 * 4);
    }

    #[test]
    fn ties_chains_and_checkerboards() {
        // Equally large neighbours (the first in GDAL's scan wins), chains of small areas, loops
        // of small areas with no large one, and checkerboards where every pixel is an area.
        #[rustfmt::skip]
        let rasters: [(usize, usize, Vec<f64>); 5] = [
            (3, 3, vec![
                1.0, 2.0, 2.0,
                3.0, 9.0, 4.0,
                3.0, 5.0, 4.0,
            ]),
            (4, 3, vec![
                1.0, 1.0, 2.0, 2.0,
                3.0, 7.0, 8.0, 2.0,
                3.0, 3.0, 4.0, 4.0,
            ]),
            (5, 1, vec![1.0, 2.0, 3.0, 4.0, 5.0]),
            (32, 31, (0..32 * 31).map(|i| ((i / 32 + i % 32) % 2) as f64 + 1.0).collect()),
            (17, 9, (0..17 * 9).map(|i| ((i % 17) * 7 % 5 + (i / 17) % 3) as f64).collect()),
        ];
        for (w, h, v) in rasters {
            for nodata in [None, Some(0.0), Some(4.0)] {
                let src = ds(v.clone(), w, h, nodata);
                for eight in [false, true] {
                    for threshold in [1, 2, 3, 4, 7, 50] {
                        let o = SieveOptions { threshold, eight_connected: eight, ..Default::default() };
                        assert!(same(&sieve(&src, &o).unwrap(), &reference::sieve(&src, &o).unwrap()), "{w}x{h} {eight} {threshold}");
                    }
                }
            }
        }
    }

    #[test]
    fn empty_bands() {
        for (w, h) in [(0, 0), (0, 5), (5, 0)] {
            let src = ds(Vec::new(), w, h, Some(0.0));
            for eight in [false, true] {
                let o = SieveOptions { threshold: 3, eight_connected: eight, ..Default::default() };
                let (got, want) = (sieve(&src, &o), reference::sieve(&src, &o));
                match (&got, &want) {
                    (Ok(g), Ok(r)) => assert!(same(g, r), "{w}x{h}"),
                    _ => assert_eq!(format!("{got:?}"), format!("{want:?}"), "{w}x{h}"),
                }
            }
        }
    }

    /// A one-band `Float32` raster.
    fn f32_ds(values: Vec<f32>, w: usize, h: usize, nodata: Option<f64>) -> RasterDataset {
        let cfg = crate::raster::RasterConfig {
            cols: w,
            rows: h,
            bands: 1,
            data_type: DataType::F32,
            nodata: nodata.unwrap_or(-9999.0),
            ..Default::default()
        };
        let mut d = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::F32(values)).unwrap(), nodata.is_some());
        d.set_geo_transform([0.0, 1.0, 0.0, h as f64, 0.0, -1.0]);
        d
    }

    #[test]
    fn signaling_nans_are_quieted_and_infinities_kept() {
        let (snan, neg_snan) = (f32::from_bits(0x7f80_0001), f32::from_bits(0xff80_0001));
        #[rustfmt::skip]
        let v = vec![
            1.0, 1.0, snan, f32::INFINITY,
            1.0, neg_snan, 2.0, f32::NEG_INFINITY,
            1.0, 1.0, 1.0, 3.5,
        ];
        for nodata in [None, Some(f64::NAN), Some(1.0)] {
            for threshold in [0, 2, 5, usize::MAX] {
                for mask in [SieveMask::Default, SieveMask::None] {
                    let src = f32_ds(v.clone(), 4, 3, nodata);
                    let o = SieveOptions { threshold, mask, ..Default::default() };
                    let got = sieve(&src, &o).unwrap();
                    assert!(same(&got, &reference::sieve(&src, &o).unwrap()), "{nodata:?} {threshold}");
                    if threshold == 0 {
                        // Nothing merges: every sample stays, signaling NaNs quieted.
                        let RasterData::F32(out) = &got.raster.data else { panic!() };
                        assert_eq!((out[2].to_bits(), out[5].to_bits()), (0x7fc0_0001, 0xffc0_0001));
                        assert_eq!((out[3], out[7], out[11]), (f32::INFINITY, f32::NEG_INFINITY, 3.5));
                    }
                }
            }
        }
    }

    #[test]
    fn cycles_and_deep_chains_of_small_areas() {
        let check = |v: Vec<f64>, w: usize, threshold: usize, expect: &[f64]| {
            let src = ds(v, w, 1, None);
            let o = SieveOptions { threshold, ..Default::default() };
            let got = sieve(&src, &o).unwrap();
            assert!(same(&got, &reference::sieve(&src, &o).unwrap()));
            assert_eq!(got.raster.band_to_vec_f64(0), expect);
        };
        // A <-> B: each is the other's largest neighbour, and neither is large: both stay.
        check(vec![1.0, 2.0], 2, 5, &[1.0, 2.0]);
        // A -> B -> C -> B: a chain into a loop, no large area: all stay.
        let rho = vec![1.0, 2.0, 2.0, 3.0, 3.0];
        check(rho.clone(), 5, 3, &rho);
        // A -> B -> C with C alone large enough: A and B follow the chain into C.
        check(vec![1.0, 2.0, 2.0, 3.0, 3.0, 3.0], 6, 3, &[3.0; 6]);
        // 100 000 one-pixel areas, each following its left neighbour (met first among equals),
        // down to a large area on the left: all merge into it.
        let n = 100_000;
        let mut v = vec![9.0; 20];
        v.extend((0..n).map(|i| (i % 2 + 1) as f64));
        check(v.clone(), n + 20, 2, &vec![9.0; n + 20]);
        // The large area on the right instead: the chains end in the loop of the first two areas,
        // and only the area next to the large one merges (a larger neighbour met later).
        v.rotate_left(20);
        let mut expect = v.clone();
        expect[n - 1] = 9.0;
        check(v, n + 20, 2, &expect);
    }
}
