// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Connected regions of equal pixel values, labelled over runs: the maximal spans of a row whose
//! pixels are valid and have the same key. Shared by [`super::polygonize`] and [`super::sieve`].
//!
//! Rows are split into strips labelled in parallel (a union-find over the strip's runs), then the
//! strips are joined along their seams. Every union keeps the lower run index as the root, so the
//! root of a region is its first run in scan order, and regions are numbered in the order of their
//! first pixel in scan order (row by row, left to right): the numbering of a pixel-by-pixel
//! labelling, whatever the strips (the result does not depend on the number of threads).

use crate::{Error, Result};

/// No region: a pixel left out.
pub(crate) const NONE: u32 = u32::MAX;

/// The runs of a band and their regions.
pub(crate) struct Regions<K> {
    /// The runs of row `y` are `row_start[y]..row_start[y + 1]`, left to right.
    pub(crate) row_start: Vec<usize>,
    /// The first column of each run.
    pub(crate) start: Vec<u32>,
    /// The column after the last of each run.
    pub(crate) end: Vec<u32>,
    /// The region of each run.
    pub(crate) region: Vec<u32>,
    /// The key of each region (that of its first pixel in scan order).
    pub(crate) key: Vec<K>,
}

impl<K> Regions<K> {
    /// The number of regions.
    pub(crate) fn count(&self) -> usize {
        self.key.len()
    }

    /// The runs of row `y`.
    #[inline]
    pub(crate) fn row(&self, y: usize) -> std::ops::Range<usize> {
        self.row_start[y]..self.row_start[y + 1]
    }

    /// Writes the region of each pixel of row `y` into `out` ([`NONE`] where left out).
    pub(crate) fn fill_row(&self, y: usize, out: &mut [u32]) {
        out.fill(NONE);
        for i in self.row(y) {
            out[self.start[i] as usize..self.end[i] as usize].fill(self.region[i]);
        }
    }
}

/// The runs of a strip of rows, with a union-find over them (indices local to the strip).
struct Strip<K> {
    counts: Vec<u32>,
    start: Vec<u32>,
    end: Vec<u32>,
    key: Vec<K>,
    parent: Vec<u32>,
}

#[inline]
fn find(parent: &mut [u32], mut a: u32) -> u32 {
    while parent[a as usize] != a {
        let up = parent[parent[a as usize] as usize];
        parent[a as usize] = up;
        a = up;
    }
    a
}

/// Joins the sets of `a` and `b`, keeping the lower root.
#[inline]
fn union(parent: &mut [u32], a: u32, b: u32) {
    let (ra, rb) = (find(parent, a), find(parent, b));
    if ra < rb {
        parent[rb as usize] = ra;
    } else if rb < ra {
        parent[ra as usize] = rb;
    }
}

/// Joins the runs `below` (of a row) to the runs `above` (of the row above) that they touch and
/// share their key with.
fn join_rows<K: PartialEq>(
    start: &[u32],
    end: &[u32],
    key: &[K],
    parent: &mut [u32],
    above: std::ops::Range<usize>,
    below: std::ops::Range<usize>,
    eight: bool,
) {
    let ext = eight as u32;
    let mut j = above.start;
    for i in below {
        let (s, e) = (start[i], end[i]);
        // Runs above that end before this one's reach can touch no later run either.
        while j < above.end && end[j] + ext <= s {
            j += 1;
        }
        let mut k = j;
        while k < above.end && start[k] < e + ext {
            if key[k] == key[i] {
                union(parent, i as u32, k as u32);
            }
            k += 1;
        }
    }
}

/// Labels the regions of a `w` x `h` band. `valid(y, out)` writes into `out` which pixels of row
/// `y` take part; `key(y, x)` gives the key of a valid pixel: pixels connect when their keys are
/// equal, through their sides, and through their corners too when `eight`.
pub(crate) fn label<K: PartialEq + Copy + Send + Sync>(
    w: usize,
    h: usize,
    eight: bool,
    valid: impl Fn(usize, &mut [bool]) + Sync + Send,
    key: impl Fn(usize, usize) -> K + Sync + Send,
) -> Result<Regions<K>> {
    // One strip on one thread: its runs are the band's, without a copy.
    let rows_per = if crate::par::threads() == 1 { h.max(1) } else { crate::par::chunk_len(h, 8) };
    label_in_strips(w, h, eight, rows_per, valid, key)
}

/// An empty vector with room for `n` items, or `err()` when it cannot be allocated.
fn reserve<T>(n: usize, err: impl FnOnce() -> Error) -> Result<Vec<T>> {
    let mut out = Vec::new();
    out.try_reserve_exact(n).map_err(|_| err())?;
    Ok(out)
}

/// Appends `x` to `out`, returning `err()` if growing the vector fails.
#[inline]
fn try_push<T>(out: &mut Vec<T>, x: T, err: impl FnOnce() -> Error) -> Result<()> {
    if out.len() == out.capacity() {
        out.try_reserve(1).map_err(|_| err())?;
    }
    out.push(x);
    Ok(())
}

/// [`label`] with strips of `rows_per` rows (the result does not depend on it).
fn label_in_strips<K: PartialEq + Copy + Send + Sync>(
    w: usize,
    h: usize,
    eight: bool,
    rows_per: usize,
    valid: impl Fn(usize, &mut [bool]) + Sync + Send,
    key: impl Fn(usize, usize) -> K + Sync + Send,
) -> Result<Regions<K>> {
    // Columns and rows are numbered in `u32`, with room for one past the end and a border.
    let too_large = || Error::ResourceLimit(format!("a {w} x {h} band is too large to label"));
    if w > u32::MAX as usize - 2 || h > u32::MAX as usize - 2 {
        return Err(too_large());
    }
    let too_many = |n: usize| Error::ResourceLimit(format!("{n} runs are too many to label"));
    let rows_per = rows_per.max(1);
    let strips = h.div_ceil(rows_per);
    let parts: Vec<Result<Strip<K>>> = crate::par::map_range(strips, |c| {
        let (y0, y1) = (c * rows_per, ((c + 1) * rows_per).min(h));
        let counts = reserve(y1 - y0, too_large)?;
        let mut s = Strip { counts, start: Vec::new(), end: Vec::new(), key: Vec::new(), parent: Vec::new() };
        let mut ok = reserve(w, too_large)?;
        ok.resize(w, false);
        let mut prev = 0..0;
        for y in y0..y1 {
            valid(y, &mut ok);
            let first = s.start.len();
            let mut x = 0;
            while x < w {
                if !ok[x] {
                    x += 1;
                    continue;
                }
                let k = key(y, x);
                let x0 = x;
                x += 1;
                while x < w && ok[x] && key(y, x) == k {
                    x += 1;
                }
                // Run indices are `u32`, below `NONE`.
                let id = s.start.len();
                if id >= NONE as usize {
                    return Err(too_many(id));
                }
                let next = id + 1;
                try_push(&mut s.parent, id as u32, || too_many(next))?;
                try_push(&mut s.start, x0 as u32, || too_many(next))?;
                try_push(&mut s.end, x as u32, || too_many(next))?;
                try_push(&mut s.key, k, || too_many(next))?;
            }
            let row = first..s.start.len();
            join_rows(&s.start, &s.end, &s.key, &mut s.parent, prev, row.clone(), eight);
            s.counts.push(row.len() as u32);
            prev = row;
        }
        Ok(s)
    });
    let parts = parts.into_iter().collect::<Result<Vec<_>>>()?;
    let total = parts.iter().try_fold(0usize, |n, p| n.checked_add(p.start.len())).unwrap_or(usize::MAX);
    if total >= NONE as usize {
        return Err(too_many(total));
    }
    let mut row_start = reserve(h + 1, too_large)?;
    row_start.push(0);
    for p in &parts {
        for &c in &p.counts {
            row_start.push(row_start.last().unwrap() + c as usize);
        }
    }
    let (mut start, mut end, mut key, mut parent);
    let mut parts = parts.into_iter();
    if strips == 1 {
        let p = parts.next().unwrap();
        (start, end, key, parent) = (p.start, p.end, p.key, p.parent);
    } else {
        (start, end, key, parent) = (
            reserve(total, || too_many(total))?,
            reserve(total, || too_many(total))?,
            reserve(total, || too_many(total))?,
            reserve(total, || too_many(total))?,
        );
        for p in parts {
            let offset = start.len() as u32;
            start.extend_from_slice(&p.start);
            end.extend_from_slice(&p.end);
            key.extend_from_slice(&p.key);
            parent.extend(p.parent.iter().map(|q| q + offset));
        }
    }
    // Join each strip's first row to the row above it, in the strip before.
    for y in (1..strips).map(|c| c * rows_per) {
        join_rows(&start, &end, &key, &mut parent, row_start[y - 1]..row_start[y], row_start[y]..row_start[y + 1], eight);
    }
    // Number the regions by their roots, which come first: a run's parent has a lower index and
    // is numbered already (the parent array is overwritten with the numbers as it goes).
    let mut keys = Vec::new();
    for i in 0..total {
        let p = parent[i] as usize;
        if p == i {
            let id = keys.len();
            try_push(&mut keys, key[i], || too_many(id + 1))?;
            parent[i] = id as u32;
        } else {
            parent[i] = parent[p];
        }
    }
    Ok(Regions { row_start, start, end, region: parent, key: keys })
}

/// Random categorical rasters for the tests of the users of this module.
#[cfg(test)]
pub(crate) mod testing {
    use crate::RasterDataset;
    use crate::raster::DataType;

    pub(crate) fn splitmix(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Classes in a pattern: random, blocky, a checkerboard, diagonal stripes.
    fn pattern(kind: u64, w: usize, h: usize, classes: u64, state: &mut u64) -> Vec<u64> {
        let block = 1 + (splitmix(state) % 4) as usize;
        let mut lattice = Vec::new();
        for _ in 0..(w / block + 1) * (h / block + 1) {
            lattice.push(splitmix(state) % classes);
        }
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                match kind {
                    0 => splitmix(state) % classes,
                    1 => {
                        let v = lattice[(y / block) * (w / block + 1) + x / block];
                        if splitmix(state).is_multiple_of(10) { splitmix(state) % classes } else { v }
                    }
                    2 => ((x + y) % 2) as u64,
                    _ => ((x + 2 * y) / 2 % classes as usize) as u64,
                }
            })
            .collect()
    }

    fn typed(dt: DataType, v: Vec<f64>) -> crate::raster::RasterData {
        use crate::raster::RasterData as D;
        match dt {
            DataType::U8 => D::U8(v.iter().map(|x| *x as u8).collect()),
            DataType::I8 => D::I8(v.iter().map(|x| *x as i8).collect()),
            DataType::U16 => D::U16(v.iter().map(|x| *x as u16).collect()),
            DataType::I16 => D::I16(v.iter().map(|x| *x as i16).collect()),
            DataType::U32 => D::U32(v.iter().map(|x| *x as u32).collect()),
            DataType::I32 => D::I32(v.iter().map(|x| *x as i32).collect()),
            // Values near 2^60, where `f64` cannot tell neighbouring integers apart.
            DataType::U64 => D::U64(v.iter().map(|x| (1u64 << 60) + *x as u64).collect()),
            DataType::I64 => D::I64(v.iter().map(|x| -(1i64 << 60) - *x as i64).collect()),
            DataType::F32 => D::F32(v.iter().map(|x| *x as f32).collect()),
            DataType::F64 => D::F64(v),
        }
    }

    pub(crate) fn random_dataset(state: &mut u64, dt: DataType, w: usize, h: usize) -> (RasterDataset, Option<RasterDataset>) {
        let kind = splitmix(state) % 4;
        let classes = 2 + splitmix(state) % 3;
        let mut v: Vec<f64> = pattern(kind, w, h, classes, state).into_iter().map(|c| c as f64 + 1.0).collect();
        let float = matches!(dt, DataType::F32 | DataType::F64);
        // Nodata islands, NaN (floats), and signed zeros that compare equal.
        let nodata = match splitmix(state) % 3 {
            0 => None,
            _ => Some(if float && splitmix(state).is_multiple_of(2) { f64::NAN } else { 9.0 }),
        };
        for x in &mut v {
            match splitmix(state) % 16 {
                0 if nodata.is_some() => *x = nodata.unwrap(),
                1 if float => *x = f64::NAN,
                2 if float => *x = if splitmix(state).is_multiple_of(2) { 0.0 } else { -0.0 },
                3 if float => *x += 0.5,
                4 if float => *x = if splitmix(state).is_multiple_of(2) { f64::INFINITY } else { f64::NEG_INFINITY },
                _ => {}
            }
        }
        if matches!(dt, DataType::U64 | DataType::I64) {
            // Distinct 64-bit samples that are one `f64` (they connect, as before).
            for x in &mut v {
                if splitmix(state).is_multiple_of(8) {
                    *x += 1.0;
                }
            }
        }
        let cfg = crate::raster::RasterConfig {
            cols: w,
            rows: h,
            bands: 1,
            data_type: dt,
            nodata: nodata.unwrap_or(-9999.0),
            x_min: 100.0,
            y_min: 200.0,
            cell_size: 10.0,
            ..Default::default()
        };
        let mut data = typed(dt, v);
        // Signaling NaNs of both signs, which conversions through `f64` quiet.
        match &mut data {
            crate::raster::RasterData::F32(d) => {
                for x in d.iter_mut() {
                    match splitmix(state) % 24 {
                        0 => *x = f32::from_bits(0x7f80_0001),
                        1 => *x = f32::from_bits(0xff80_0001),
                        _ => {}
                    }
                }
            }
            crate::raster::RasterData::F64(d) => {
                for x in d.iter_mut() {
                    if splitmix(state).is_multiple_of(24) {
                        *x = f64::from_bits(0x7ff0_0000_0000_0001);
                    }
                }
            }
            _ => {}
        }
        let raster = crate::raster::Raster::from_data_native(cfg, data).unwrap();
        let mut ds = RasterDataset::new(raster, nodata.is_some());
        let gts = [[100.0, 10.0, 0.0, 200.0, 0.0, -10.0], [100.0, 10.0, 0.0, 200.0, 0.0, 10.0], [5.0, 2.0, 0.5, 9.0, 0.25, -3.0]];
        ds.set_geo_transform(gts[(splitmix(state) % 3) as usize]);
        let mask = splitmix(state).is_multiple_of(3).then(|| {
            let (mdt, values): (DataType, Vec<f64>) = if splitmix(state).is_multiple_of(2) {
                (DataType::U8, (0..w * h).map(|_| (!splitmix(state).is_multiple_of(6)) as u8 as f64).collect())
            } else {
                let choices = [0.0, 1.0, f64::NAN, 0.4, -0.0, 2.5];
                (DataType::F32, (0..w * h).map(|_| choices[(splitmix(state) % 6) as usize]).collect())
            };
            let cfg = crate::raster::RasterConfig { cols: w, rows: h, bands: 1, data_type: mdt, ..Default::default() };
            RasterDataset::new(crate::raster::Raster::from_data_native(cfg, typed(mdt, values)).unwrap(), false)
        });
        (ds, mask)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Labels a grid of small integers (`0` left out) in strips of `rows_per` rows.
    fn regions(w: usize, h: usize, v: &[u8], eight: bool, rows_per: usize) -> Regions<u8> {
        let valid = |y: usize, out: &mut [bool]| {
            for (o, x) in out.iter_mut().zip(&v[y * w..(y + 1) * w]) {
                *o = *x != 0;
            }
        };
        label_in_strips(w, h, eight, rows_per, valid, |y, x| v[y * w + x]).unwrap()
    }

    /// The region of each pixel, row by row.
    fn pixels(r: &Regions<u8>, w: usize, h: usize) -> Vec<u32> {
        let mut out = vec![NONE; w * h];
        for y in 0..h {
            r.fill_row(y, &mut out[y * w..(y + 1) * w]);
        }
        out
    }

    #[test]
    fn empty_and_single_pixel_bands() {
        for (w, h) in [(0, 0), (0, 5), (5, 0)] {
            for rows_per in [1, 3, 8] {
                let r = regions(w, h, &[], false, rows_per);
                assert_eq!((r.count(), r.start.len(), r.row_start.len()), (0, 0, h + 1));
            }
        }
        let r = regions(1, 1, &[7], true, 1);
        assert_eq!((r.count(), r.key.as_slice(), pixels(&r, 1, 1)), (1, &[7u8][..], vec![0]));
        let r = regions(1, 1, &[0], true, 1);
        assert_eq!((r.count(), pixels(&r, 1, 1)), (0, vec![NONE]));
    }

    #[test]
    fn numbering_by_first_pixel_and_connectedness() {
        #[rustfmt::skip]
        let v = [
            2, 0, 1, 1,
            0, 2, 0, 1,
            1, 0, 2, 1,
        ];
        let four = regions(4, 3, &v, false, 1);
        assert_eq!(pixels(&four, 4, 3), vec![0, NONE, 1, 1, NONE, 2, NONE, 1, 3, NONE, 4, 1]);
        assert_eq!(four.key, vec![2, 1, 2, 1, 2]);
        let eight = regions(4, 3, &v, true, 2);
        assert_eq!(pixels(&eight, 4, 3), vec![0, NONE, 1, 1, NONE, 0, NONE, 1, 2, NONE, 0, 1]);
        assert_eq!(eight.key, vec![2, 1, 1]);
    }

    #[test]
    fn strips_of_any_height_give_the_same_regions() {
        let mut state = 0x5EA7_u64;
        for (w, h) in [(1, 17), (9, 1), (13, 29), (40, 33)] {
            for classes in [2u64, 3, 5] {
                let v: Vec<u8> = (0..w * h).map(|_| (testing::splitmix(&mut state) % classes) as u8).collect();
                for eight in [false, true] {
                    let whole = regions(w, h, &v, eight, h);
                    let want = (pixels(&whole, w, h), whole.key.clone(), whole.start.clone(), whole.end.clone());
                    for rows_per in 1..=h + 1 {
                        let r = regions(w, h, &v, eight, rows_per);
                        assert_eq!((pixels(&r, w, h), r.key.clone(), r.start.clone(), r.end.clone()), want, "{w}x{h} strips of {rows_per}");
                    }
                    let r = label(
                        w,
                        h,
                        eight,
                        |y, out: &mut [bool]| out.iter_mut().zip(&v[y * w..]).for_each(|(o, x)| *o = *x != 0),
                        |y, x| v[y * w + x],
                    )
                    .unwrap();
                    assert_eq!(pixels(&r, w, h), want.0);
                }
            }
        }
    }

    #[test]
    fn bands_too_large_are_refused_before_any_work() {
        let never = |_: usize, _: &mut [bool]| unreachable!();
        for (w, h) in [(u32::MAX as usize - 1, 1), (1, u32::MAX as usize - 1), (usize::MAX, usize::MAX)] {
            let e = label_in_strips(w, h, false, 1, never, |_, _| 0u8).err().expect("refused");
            assert!(matches!(e, Error::ResourceLimit(_)), "{e:?}");
        }
    }

    #[test]
    fn impossible_reservation_returns_resource_limit() {
        let e = reserve::<u32>(usize::MAX / 2, || Error::ResourceLimit("too large".into())).expect_err("refused");
        assert!(matches!(e, Error::ResourceLimit(_)), "{e:?}");
    }
}
