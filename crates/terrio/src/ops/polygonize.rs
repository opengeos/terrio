// Written to match the behavior of:
//   GDAL v3.13.3:
//     swig/python/gdal-utils/osgeo_utils/gdal_polygonize.py
//     alg/polygonize.cpp
// No code is translated from these sources.

//! Turning a raster band into polygons, the equivalent of `gdal_polygonize`.
//!
//! Each connected region of pixels with the same value becomes one polygon feature, with holes
//! where other regions lie inside it. Regions connect through pixel sides (4-connectedness) or
//! also through corners (8-connectedness). Pixels that are nodata, NaN, or zero or NaN in the
//! mask are left out. Polygon vertices lie on pixel corners; exterior rings run counter-clockwise
//! and holes clockwise, and only the corners where a boundary turns are kept.
//!
//! Regions are labelled over runs of equal pixels, in parallel strips (the private `rle_ccl` module), and
//! numbered by their first pixel in scan order; the band is read in its own type (no `f64` copy).

use super::BandView;
use super::rle_ccl::{self, NONE};
use crate::pixel::Pixel;
use crate::raster::DataType;
use crate::vector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, Ring};
use crate::{Error, RasterDataset, Result};

/// Options for [`polygonize`], named after `gdal_polygonize`'s.
#[derive(Debug, Clone)]
pub struct PolygonizeOptions {
    /// The band to polygonize (0-based).
    pub band: usize,
    /// The name of the field receiving the pixel values. `DN` by default.
    pub field_name: String,
    /// The output layer name.
    pub layer_name: String,
    /// Connect pixels through their corners too (8-connectedness).
    pub connectedness8: bool,
    /// `-nomask`: do not leave out nodata pixels.
    pub ignore_nodata: bool,
    /// `-mask`: leave out the pixels where the first band of this raster, on the same grid, is 0
    /// or NaN.
    pub mask: Option<RasterDataset>,
}

impl Default for PolygonizeOptions {
    fn default() -> Self {
        Self { band: 0, field_name: "DN".into(), layer_name: "polygonized".into(), connectedness8: false, ignore_nodata: false, mask: None }
    }
}

/// Directions of boundary edges between pixel corners, in a grid whose rows grow downwards.
const EAST: u8 = 1;
const NORTH: u8 = 2;
const WEST: u8 = 4;
const SOUTH: u8 = 8;

/// Clears the pixels of `out` where the mask `m` (a row of the mask band) is 0 or NaN.
fn and_nonzero(m: BandView<'_>, out: &mut [bool]) {
    macro_rules! nonzero {
        ($s:expr) => {
            for (o, &x) in out.iter_mut().zip($s) {
                let v = x.to_f64();
                *o &= !v.is_nan() && v != 0.0;
            }
        };
    }
    match m {
        BandView::U8(s) => nonzero!(s),
        BandView::I8(s) => nonzero!(s),
        BandView::U16(s) => nonzero!(s),
        BandView::I16(s) => nonzero!(s),
        BandView::U32(s) => nonzero!(s),
        BandView::I32(s) => nonzero!(s),
        BandView::U64(s) => nonzero!(s),
        BandView::I64(s) => nonzero!(s),
        BandView::F32(s) => nonzero!(s),
        BandView::F64(s) => nonzero!(s),
    }
}

/// The regions of a band of samples of type `T`, with the value of each (that of its first pixel).
/// Pixels connect when `key` gives them equal keys: keys compare as the samples compare as `f64`.
fn label_regions<T: Pixel, K: PartialEq + Copy + Send + Sync>(
    data: &[T],
    (w, h): (usize, usize),
    eight: bool,
    nodata: Option<f64>,
    mask: Option<BandView<'_>>,
    key: impl Fn(T) -> K + Copy + Sync + Send,
    value: impl Fn(K) -> f64,
) -> Result<rle_ccl::Regions<f64>> {
    let valid = |y: usize, out: &mut [bool]| {
        for (o, &x) in out.iter_mut().zip(&data[y * w..(y + 1) * w]) {
            let v = x.to_f64();
            *o = !v.is_nan() && nodata.is_none_or(|nd| v != nd);
        }
        if let Some(m) = mask {
            and_nonzero(m.slice(y * w..(y + 1) * w), out);
        }
    };
    let r = rle_ccl::label(w, h, eight, valid, |y, x| key(data[y * w + x]))?;
    let mut keys = Vec::new();
    keys.try_reserve_exact(r.key.len())
        .map_err(|_| Error::ResourceLimit(format!("cannot allocate {} region values to polygonize", r.key.len())))?;
    keys.extend(r.key.into_iter().map(value));
    Ok(rle_ccl::Regions { row_start: r.row_start, start: r.start, end: r.end, region: r.region, key: keys })
}

/// Polygonizes a raster band into a layer of polygons with the pixel value in a field.
pub fn polygonize(ds: &RasterDataset, options: &PolygonizeOptions) -> Result<Layer> {
    let r = &ds.raster;
    if options.band >= r.bands {
        return Err(Error::InvalidArgument(format!("band {} does not exist (the raster has {})", options.band + 1, r.bands)));
    }
    let (cols, rows) = (r.cols, r.rows);
    let nodata = if options.ignore_nodata { None } else { ds.band_nodata(options.band + 1) };
    let mask = match &options.mask {
        Some(m) if (m.raster.cols, m.raster.rows) != (cols, rows) || m.raster.bands == 0 => {
            return Err(Error::InvalidArgument("the mask raster must have the size of the input".into()));
        }
        Some(m) => Some(BandView::of(&m.raster, 0)),
        None => None,
    };
    // Corners are numbered in `u32` (one past the last column and row) and the label grid has a
    // border: refuse sizes whose grids cannot be addressed, before reading any pixel.
    if cols > u32::MAX as usize - 2 || rows > u32::MAX as usize - 2 {
        return Err(Error::ResourceLimit(format!("a {cols} x {rows} raster is too large to polygonize")));
    }
    let pw = cols + 2;
    let vcols = cols + 1;
    let (Some(label_cells), Some(corners)) = (pw.checked_mul(rows + 2), vcols.checked_mul(rows + 1)) else {
        return Err(Error::ResourceLimit(format!("a {cols} x {rows} raster is too large to polygonize")));
    };
    let eight = options.connectedness8;
    let size = (cols, rows);
    // Samples compare as they do as `f64`: natively, but for 64-bit integers, which `f64` rounds.
    let regions = match BandView::of(r, options.band) {
        BandView::U8(v) => label_regions(v, size, eight, nodata, mask, |x| x, |k| k as f64),
        BandView::I8(v) => label_regions(v, size, eight, nodata, mask, |x| x, |k| k as f64),
        BandView::U16(v) => label_regions(v, size, eight, nodata, mask, |x| x, |k| k as f64),
        BandView::I16(v) => label_regions(v, size, eight, nodata, mask, |x| x, |k| k as f64),
        BandView::U32(v) => label_regions(v, size, eight, nodata, mask, |x| x, |k| k as f64),
        BandView::I32(v) => label_regions(v, size, eight, nodata, mask, |x| x, |k| k as f64),
        BandView::U64(v) => label_regions(v, size, eight, nodata, mask, |x| x as f64, |k| k),
        BandView::I64(v) => label_regions(v, size, eight, nodata, mask, |x| x as f64, |k| k),
        BandView::F32(v) => label_regions(v, size, eight, nodata, mask, |x| x, |k| k as f64),
        BandView::F64(v) => label_regions(v, size, eight, nodata, mask, |x| x, |k| k),
    }?;

    // The region of each pixel, in a grid with a border of left-out pixels: pixel (row, col) is
    // at (row + 1) * pw + col + 1, and the four pixels around corner (col, row) are at
    // row * pw + col (north-west), + 1 (north-east), + pw (south-west) and + pw + 1 (south-east).
    let mut labels = filled(label_cells, NONE)?;
    crate::par::chunks_mut(&mut labels[pw..pw * (rows + 1)], pw, |y, row| regions.fill_row(y, &mut row[1..=cols]));
    let value_of = regions.key;
    let count = value_of.len();
    drop((regions.row_start, regions.start, regions.end, regions.region));

    // Boundary edges, oriented with their region on the left (in map coordinates, y up). Each
    // corner's edges depend on the four pixels around it alone.
    let mut edges = filled(corners, 0u8)?;
    {
        let labels = &labels;
        crate::par::chunks_mut(&mut edges, vcols, |row, out| {
            let (top, bottom) = (&labels[row * pw..(row + 1) * pw], &labels[(row + 1) * pw..(row + 2) * pw]);
            for (c, e) in out.iter_mut().enumerate() {
                let (nw, ne, sw, se) = (top[c], top[c + 1], bottom[c], bottom[c + 1]);
                let mut bits = 0;
                if sw != NONE && nw != sw {
                    bits |= WEST;
                }
                if ne != NONE && se != ne {
                    bits |= EAST;
                }
                if se != NONE && sw != se {
                    bits |= SOUTH;
                }
                if nw != NONE && ne != nw {
                    bits |= NORTH;
                }
                *e = bits;
            }
        });
    }
    // The region an edge leaving corner `v` (at (col, row)) in a direction bounds, given
    // `nw = v + row`, the pixel north-west of the corner in `labels`.
    let bounded = |nw: usize, dir: u8| -> u32 {
        match dir {
            SOUTH => labels[nw + pw + 1],
            EAST => labels[nw + 1],
            NORTH => labels[nw],
            _ => labels[nw + pw],
        }
    };
    // At a vertex where a region touches itself diagonally, turning left keeps the two pixels
    // apart (4-connectedness); turning right joins them (8-connectedness).
    let left = |d: u8| match d {
        SOUTH => EAST,
        EAST => NORTH,
        NORTH => WEST,
        _ => SOUTH,
    };
    let right = |d: u8| match d {
        SOUTH => WEST,
        WEST => NORTH,
        NORTH => EAST,
        _ => SOUTH,
    };

    let gt = ds.geo_transform();
    let georef = |col: u32, row: u32| {
        let (c, r) = (col as f64, row as f64);
        Coord::xy(gt[0] + c * gt[1] + r * gt[2], gt[3] + c * gt[4] + r * gt[5])
    };
    // A positive affine determinant reverses the winding expected below. Normalize before
    // classifying rings; otherwise a south-up exterior is mistaken for a hole.
    let flip = gt[1] * gt[5] - gt[2] * gt[4] > 0.0;
    // The rings traced, with their region, in the order they are found.
    let mut traced: Vec<(u32, Vec<Coord>)> = Vec::new();
    let mut ring: Vec<(u32, u32)> = Vec::new();
    let mut splitter = Splitter::default();
    for v0 in 0..edges.len() {
        while edges[v0] != 0 {
            let (col0, row0) = ((v0 % vcols) as u32, (v0 / vcols) as u32);
            let dir0 = edges[v0] & edges[v0].wrapping_neg();
            let label = bounded(v0 + row0 as usize, dir0);
            edges[v0] &= !dir0;
            ring.clear();
            ring.push((col0, row0));
            // Whether the ring met a corner it could leave two ways: only then can it pass a
            // corner twice.
            let mut pinched = false;
            let (mut col, mut row, mut v, mut dir) = (col0, row0, v0, dir0);
            loop {
                match dir {
                    EAST => (col, v) = (col + 1, v + 1),
                    WEST => (col, v) = (col - 1, v - 1),
                    NORTH => (row, v) = (row - 1, v - vcols),
                    _ => (row, v) = (row + 1, v + vcols),
                }
                let at_start = v == v0;
                let e = edges[v];
                // Away from the start, a corner left with one edge is left along the region: the
                // region's edges into and out of a corner are as many, and every visit took one
                // of each but this one.
                let next = if !at_start && e.count_ones() == 1 {
                    e
                } else {
                    // The edges leaving this vertex along the region; at the start, the first
                    // edge too.
                    let mut out = 0u8;
                    for d in [EAST, NORTH, WEST, SOUTH] {
                        if (e & d != 0 && bounded(v + row as usize, d) == label) || (at_start && d == dir0) {
                            out |= d;
                        }
                    }
                    match out.count_ones() {
                        0 => break,
                        1 => out,
                        _ => {
                            pinched = true;
                            if eight { right(dir) } else { left(dir) }
                        }
                    }
                };
                if at_start && next == dir0 {
                    break;
                }
                if next != dir {
                    ring.push((col, row));
                }
                edges[v] &= !next;
                dir = next;
            }
            let mut emit = |part: &[(u32, u32)]| {
                // The start corner may be in the middle of a straight run.
                let mut part = part;
                if part.len() > 2 {
                    let (a, b, c) = (part[part.len() - 1], part[0], part[1]);
                    if (a.0 == b.0 && b.0 == c.0) || (a.1 == b.1 && b.1 == c.1) {
                        part = &part[1..];
                    }
                }
                let mut coords: Vec<Coord> = Vec::with_capacity(part.len() + 1);
                coords.extend(part.iter().map(|&(c, r)| georef(c, r)));
                if let Some(first) = coords.first().cloned() {
                    coords.push(first);
                }
                if flip {
                    coords.reverse();
                }
                traced.push((label, coords));
            };
            // With 4-connectedness, a ring through the same corner twice is an exterior and a hole
            // (or two holes) touching there: split it, as GDAL does, so that rings are simple.
            if eight || !pinched {
                emit(&ring);
            } else {
                splitter.split(&ring, vcols, &mut emit);
            }
        }
    }
    drop((edges, labels));

    // The rings of each region, in the order they were found.
    let mut first = vec![0usize; count + 1];
    for (l, _) in &traced {
        first[*l as usize + 1] += 1;
    }
    for i in 0..count {
        first[i + 1] += first[i];
    }
    let mut slots: Vec<Vec<Coord>> = Vec::with_capacity(traced.len());
    slots.resize_with(traced.len(), Vec::new);
    {
        let mut next = first.clone();
        for (l, coords) in traced {
            slots[next[l as usize]] = coords;
            next[l as usize] += 1;
        }
    }

    let integer = !matches!(ds.raster.data_type, DataType::F32 | DataType::F64);
    let mut layer = Layer::new(options.layer_name.clone()).with_geom_type(GeometryType::Polygon);
    ds.crs().apply_to_layer(&mut layer);
    layer.schema.add_field(FieldDef::new(options.field_name.clone(), if integer { FieldType::Integer } else { FieldType::Float }));
    let mut slots = slots.into_iter();
    layer.features.reserve_exact(count);
    for (label, &v) in value_of.iter().enumerate() {
        let n = first[label + 1] - first[label];
        let mut exterior: Option<(Vec<Coord>, f64)> = None;
        let mut holes = Vec::new();
        for mut ring in slots.by_ref().take(n) {
            let area = signed_area(&ring);
            if area > 0.0 && exterior.as_ref().is_none_or(|e| e.1 < area) {
                if let Some((mut e, _)) = exterior.replace((ring, area)) {
                    e.reverse();
                    holes.push(e);
                }
            } else {
                if area > 0.0 {
                    ring.reverse();
                }
                holes.push(ring);
            }
        }
        let Some((mut exterior, area)) = exterior else { continue };
        // South-up grids flip the orientation: exteriors run counter-clockwise, holes clockwise.
        if area < 0.0 {
            exterior.reverse();
        }
        for h in &mut holes {
            if signed_area(h) > 0.0 {
                h.reverse();
            }
        }
        let value = if integer { FieldValue::Integer(v as i64) } else { FieldValue::Float(v) };
        let geometry = Geometry::Polygon { exterior: Ring(exterior), interiors: holes.into_iter().map(Ring).collect() };
        layer.features.push(Feature { fid: label as u64, geometry: Some(geometry), attributes: vec![value] });
    }
    Ok(layer)
}

/// Splits closed rings (without their closing vertex) that pass through a vertex more than once
/// into rings that do not, keeping its scratch from ring to ring.
#[derive(Default)]
struct Splitter {
    /// The corners of the ring met more than once, sorted.
    repeated: Vec<u64>,
    /// The position in the stack of each repeated corner, or `usize::MAX`.
    position: Vec<usize>,
    stack: Vec<(u32, u32)>,
}

impl Splitter {
    /// Calls `emit` with each simple ring of `ring`: each loop closed at a repeated corner as the
    /// corner comes back (innermost first), then what is left.
    fn split(&mut self, ring: &[(u32, u32)], vcols: usize, emit: &mut impl FnMut(&[(u32, u32)])) {
        let id = |(c, r): (u32, u32)| r as u64 * vcols as u64 + c as u64;
        self.repeated.clear();
        self.repeated.extend(ring.iter().map(|&p| id(p)));
        self.repeated.sort_unstable();
        // Keep one of each corner that comes more than once (each kept corner took two places,
        // so `kept` stays behind `i`).
        let (mut kept, mut i) = (0, 0);
        while i < self.repeated.len() {
            let v = self.repeated[i];
            let mut j = i + 1;
            while j < self.repeated.len() && self.repeated[j] == v {
                j += 1;
            }
            if j - i > 1 {
                self.repeated[kept] = v;
                kept += 1;
            }
            i = j;
        }
        self.repeated.truncate(kept);
        self.position.clear();
        self.position.resize(kept, usize::MAX);
        self.stack.clear();
        let Self { repeated, position, stack } = self;
        for &p in ring {
            if let Ok(k) = repeated.binary_search(&id(p)) {
                let at = position[k];
                if at != usize::MAX {
                    for &u in &stack[at + 1..] {
                        if let Ok(j) = repeated.binary_search(&id(u)) {
                            position[j] = usize::MAX;
                        }
                    }
                    emit(&stack[at..]);
                    stack.truncate(at);
                }
                position[k] = stack.len();
            }
            stack.push(p);
        }
        emit(stack);
    }
}

/// `n` copies of `v`, or [`Error::ResourceLimit`] when they cannot be allocated.
fn filled<T: Clone>(n: usize, v: T) -> Result<Vec<T>> {
    let mut out = Vec::new();
    out.try_reserve_exact(n).map_err(|_| Error::ResourceLimit(format!("cannot allocate {n} grid cells to polygonize")))?;
    out.resize(n, v);
    Ok(out)
}

/// Twice the signed area of a closed ring: positive when counter-clockwise.
fn signed_area(r: &[Coord]) -> f64 {
    let Some(origin) = r.first() else { return 0.0 };
    r.windows(2).map(|w| (w[0].x - origin.x) * (w[1].y - origin.y) - (w[1].x - origin.x) * (w[0].y - origin.y)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::{Raster, RasterConfig};

    fn raster(cols: usize, rows: usize, data: &[f64], nodata: Option<f64>) -> RasterDataset {
        let cfg = RasterConfig {
            cols,
            rows,
            x_min: 100.0,
            y_min: 200.0,
            cell_size: 10.0,
            nodata: nodata.unwrap_or(-9999.0),
            data_type: DataType::U8,
            ..Default::default()
        };
        RasterDataset::new(Raster::from_data(cfg, data.to_vec()).unwrap(), nodata.is_some())
    }

    fn polygons(l: &Layer) -> Vec<(i64, f64, usize)> {
        l.features
            .iter()
            .map(|f| {
                let Some(Geometry::Polygon { exterior, interiors }) = &f.geometry else { panic!() };
                let area = (signed_area(&exterior.0) + interiors.iter().map(|h| signed_area(&h.0)).sum::<f64>()) / 2.0;
                (f.attributes[0].as_i64().unwrap(), area, interiors.len())
            })
            .collect()
    }

    #[test]
    fn regions_with_holes_and_nodata() {
        #[rustfmt::skip]
        let data = [
            1.0, 1.0, 1.0, 1.0,
            1.0, 2.0, 2.0, 1.0,
            1.0, 2.0, 0.0, 1.0,
            1.0, 1.0, 1.0, 1.0,
        ];
        let ds = raster(4, 4, &data, Some(0.0));
        let l = polygonize(&ds, &Default::default()).unwrap();
        assert_eq!(polygons(&l), vec![(1, 1200.0, 1), (2, 300.0, 0)]);
        let Some(Geometry::Polygon { exterior, interiors }) = &l.features[0].geometry else { panic!() };
        // Only corners are kept, on pixel edges: the 4 corners of the square, closed.
        assert_eq!(exterior.0.len(), 5);
        assert!(exterior.0.iter().all(|c| [100.0, 140.0].contains(&c.x) && [200.0, 240.0].contains(&c.y)));
        assert!(signed_area(&exterior.0) > 0.0 && signed_area(&interiors[0].0) < 0.0);
        // The hole is the L of 2s plus the nodata pixel.
        assert_eq!(interiors[0].0.len(), 5);
        // No spare room, which would double the memory of a layer of small polygons.
        assert_eq!((exterior.0.capacity(), interiors[0].0.capacity()), (5, 5));

        let o = PolygonizeOptions { ignore_nodata: true, ..Default::default() };
        assert_eq!(polygonize(&ds, &o).unwrap().len(), 3);
    }

    #[test]
    fn south_up_and_large_origin_grids_keep_exteriors_and_holes() {
        let data = [1.0, 1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0];
        for gt in [[100.0, 10.0, 0.0, 200.0, 0.0, 10.0], [100.0, 10.0, 2.0, 200.0, 1.0, 10.0], [1e9, 1.0, 0.0, 1e9, 0.0, -1.0]] {
            let mut ds = raster(3, 3, &data, Some(0.0));
            ds.set_geo_transform(gt);
            let out = polygonize(&ds, &Default::default()).unwrap();
            let pixel_area = (gt[1] * gt[5] - gt[2] * gt[4]).abs();
            assert_eq!(polygons(&out), vec![(1, 8.0 * pixel_area, 1)], "{gt:?}");
            let Some(Geometry::Polygon { exterior, interiors }) = &out.features[0].geometry else { panic!() };
            assert!(signed_area(&exterior.0) > 0.0);
            assert!(signed_area(&interiors[0].0) < 0.0);
        }
    }

    #[test]
    fn connectedness() {
        #[rustfmt::skip]
        let data = [
            5.0, 0.0, 5.0,
            0.0, 5.0, 0.0,
            5.0, 0.0, 5.0,
        ];
        let ds = raster(3, 3, &data, None);
        let four = polygonize(&ds, &Default::default()).unwrap();
        assert_eq!(four.len(), 9);
        let eight = polygonize(&ds, &PolygonizeOptions { connectedness8: true, ..Default::default() }).unwrap();
        let p = polygons(&eight);
        assert_eq!(p.len(), 2);
        assert_eq!(p.iter().map(|x| x.1).sum::<f64>(), 900.0);
        // The diagonal of 5s joins; so do the 0s, around the centre pixel, which is their hole.
        assert_eq!(p, vec![(5, 500.0, 0), (0, 400.0, 1)]);
    }

    /// The implementation before run-length labelling, unchanged, kept to check that the output
    /// does not change by a bit.
    mod reference {
        use super::super::{EAST, NORTH, PolygonizeOptions, SOUTH, WEST, signed_area};
        use crate::raster::DataType;
        use crate::vector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, Ring};
        use crate::{Error, RasterDataset, Result};

        /// Polygonizes a raster band into a layer of polygons with the pixel value in a field.
        pub fn polygonize(ds: &RasterDataset, options: &PolygonizeOptions) -> Result<Layer> {
            let r = &ds.raster;
            if options.band >= r.bands {
                return Err(Error::InvalidArgument(format!("band {} does not exist (the raster has {})", options.band + 1, r.bands)));
            }
            let (cols, rows) = (r.cols, r.rows);
            let values = r.band_to_vec_f64(options.band);
            let nodata = if options.ignore_nodata { None } else { ds.band_nodata(options.band + 1) };
            let mask = match &options.mask {
                Some(m) if (m.raster.cols, m.raster.rows) != (cols, rows) || m.raster.bands == 0 => {
                    return Err(Error::InvalidArgument("the mask raster must have the size of the input".into()));
                }
                Some(m) => Some(m.raster.band_to_vec_f64(0)),
                None => None,
            };
            let valid = |i: usize| {
                let v = values[i];
                !v.is_nan() && nodata.is_none_or(|nd| v != nd) && mask.as_ref().is_none_or(|m| !m[i].is_nan() && m[i] != 0.0)
            };

            // Label connected regions with a union-find over equal, valid neighbours.
            const NONE: u32 = u32::MAX;
            let mut labels = vec![NONE; cols * rows];
            let mut parent: Vec<u32> = Vec::new();
            fn find(parent: &mut [u32], mut a: u32) -> u32 {
                while parent[a as usize] != a {
                    parent[a as usize] = parent[parent[a as usize] as usize];
                    a = parent[a as usize];
                }
                a
            }
            for row in 0..rows {
                for col in 0..cols {
                    let i = row * cols + col;
                    if !valid(i) {
                        continue;
                    }
                    let mut neighbours = [usize::MAX; 4];
                    if col > 0 {
                        neighbours[0] = i - 1;
                    }
                    if row > 0 {
                        neighbours[1] = i - cols;
                        if options.connectedness8 && col > 0 {
                            neighbours[2] = i - cols - 1;
                        }
                        if options.connectedness8 && col + 1 < cols {
                            neighbours[3] = i - cols + 1;
                        }
                    }
                    let mut label = NONE;
                    for j in neighbours.into_iter().filter(|&j| j != usize::MAX) {
                        if labels[j] == NONE || values[j] != values[i] {
                            continue;
                        }
                        let lj = find(&mut parent, labels[j]);
                        if label == NONE {
                            label = lj;
                        } else if lj != label {
                            let (a, b) = (label.min(lj), label.max(lj));
                            parent[b as usize] = a;
                            label = a;
                        }
                    }
                    if label == NONE {
                        label = parent.len() as u32;
                        parent.push(label);
                    }
                    labels[i] = label;
                }
            }
            // Final labels, numbered by first pixel in scan order.
            let mut number = vec![NONE; parent.len()];
            let mut count = 0u32;
            for l in labels.iter_mut().filter(|l| **l != NONE) {
                let root = find(&mut parent, *l) as usize;
                if number[root] == NONE {
                    number[root] = count;
                    count += 1;
                }
                *l = number[root];
            }
            drop(parent);
            drop(number);
            let mut value_of = vec![f64::NAN; count as usize];
            for (i, l) in labels.iter().enumerate() {
                if *l != NONE && value_of[*l as usize].is_nan() {
                    value_of[*l as usize] = values[i];
                }
            }
            drop(values);
            drop(mask);

            // Boundary edges, oriented with their region on the left (in map coordinates, y up).
            let vcols = cols + 1;
            let mut edges = vec![0u8; vcols * (rows + 1)];
            let label_at = |row: isize, col: isize| -> u32 {
                if row < 0 || col < 0 || row >= rows as isize || col >= cols as isize {
                    NONE
                } else {
                    labels[row as usize * cols + col as usize]
                }
            };
            for row in 0..rows {
                for col in 0..cols {
                    let l = labels[row * cols + col];
                    if l == NONE {
                        continue;
                    }
                    let (ri, ci) = (row as isize, col as isize);
                    if label_at(ri - 1, ci) != l {
                        edges[row * vcols + col + 1] |= WEST;
                    }
                    if label_at(ri + 1, ci) != l {
                        edges[(row + 1) * vcols + col] |= EAST;
                    }
                    if label_at(ri, ci - 1) != l {
                        edges[row * vcols + col] |= SOUTH;
                    }
                    if label_at(ri, ci + 1) != l {
                        edges[(row + 1) * vcols + col + 1] |= NORTH;
                    }
                }
            }
            // The pixel an edge leaving vertex (col, row) in a direction bounds.
            let bounded = |col: usize, row: usize, dir: u8| -> u32 {
                let (c, r) = (col as isize, row as isize);
                match dir {
                    SOUTH => label_at(r, c),
                    EAST => label_at(r - 1, c),
                    NORTH => label_at(r - 1, c - 1),
                    _ => label_at(r, c - 1),
                }
            };
            let step = |col: usize, row: usize, dir: u8| match dir {
                EAST => (col + 1, row),
                WEST => (col - 1, row),
                NORTH => (col, row - 1),
                _ => (col, row + 1),
            };
            // At a vertex where a region touches itself diagonally, turning left keeps the two pixels
            // apart (4-connectedness); turning right joins them (8-connectedness).
            let left = |d: u8| match d {
                SOUTH => EAST,
                EAST => NORTH,
                NORTH => WEST,
                _ => SOUTH,
            };
            let right = |d: u8| match d {
                SOUTH => WEST,
                WEST => NORTH,
                NORTH => EAST,
                _ => SOUTH,
            };

            let gt = ds.geo_transform();
            let georef = |col: usize, row: usize| {
                let (c, r) = (col as f64, row as f64);
                Coord::xy(gt[0] + c * gt[1] + r * gt[2], gt[3] + c * gt[4] + r * gt[5])
            };
            let mut rings: Vec<Vec<Vec<Coord>>> = vec![Vec::new(); count as usize];
            for v0 in 0..edges.len() {
                while edges[v0] != 0 {
                    let (col0, row0) = (v0 % vcols, v0 / vcols);
                    let dir0 = edges[v0] & edges[v0].wrapping_neg();
                    let label = bounded(col0, row0, dir0);
                    edges[v0] &= !dir0;
                    let mut ring = vec![(col0, row0)];
                    let (mut col, mut row, mut dir) = (col0, row0, dir0);
                    loop {
                        (col, row) = step(col, row, dir);
                        let v = row * vcols + col;
                        let at_start = (col, row) == (col0, row0);
                        // The edges leaving this vertex along the region; at the start, the first edge too.
                        let mut out = 0u8;
                        for d in [EAST, NORTH, WEST, SOUTH] {
                            if (edges[v] & d != 0 && bounded(col, row, d) == label) || (at_start && d == dir0) {
                                out |= d;
                            }
                        }
                        let next = match out.count_ones() {
                            0 => break,
                            1 => out,
                            _ if options.connectedness8 => right(dir),
                            _ => left(dir),
                        };
                        if at_start && next == dir0 {
                            break;
                        }
                        if next != dir {
                            ring.push((col, row));
                        }
                        edges[v] &= !next;
                        dir = next;
                    }
                    // With 4-connectedness, a ring through the same corner twice is an exterior and a hole
                    // (or two holes) touching there: split it, as GDAL does, so that rings are simple.
                    let parts = if options.connectedness8 { vec![ring] } else { split_at_repeats(ring) };
                    for mut part in parts {
                        // The start corner may be in the middle of a straight run.
                        if part.len() > 2 {
                            let (a, b, c) = (part[part.len() - 1], part[0], part[1]);
                            if (a.0 == b.0 && b.0 == c.0) || (a.1 == b.1 && b.1 == c.1) {
                                part.remove(0);
                            }
                        }
                        // Room for the closing vertex: pushing it into a full vector would double its size.
                        let mut coords: Vec<Coord> = Vec::with_capacity(part.len() + 1);
                        coords.extend(part.iter().map(|&(c, r)| georef(c, r)));
                        if let Some(first) = coords.first().cloned() {
                            coords.push(first);
                        }
                        // A positive affine determinant reverses the winding expected below. Normalize
                        // before classifying rings; otherwise a south-up exterior is mistaken for a hole.
                        if gt[1] * gt[5] - gt[2] * gt[4] > 0.0 {
                            coords.reverse();
                        }
                        rings[label as usize].push(coords);
                    }
                }
            }

            drop(edges);
            drop(labels);

            let integer = !matches!(ds.raster.data_type, DataType::F32 | DataType::F64);
            let mut layer = Layer::new(options.layer_name.clone()).with_geom_type(GeometryType::Polygon);
            ds.crs().apply_to_layer(&mut layer);
            layer.schema.add_field(FieldDef::new(options.field_name.clone(), if integer { FieldType::Integer } else { FieldType::Float }));
            layer.features.reserve_exact(count as usize);
            for (label, region) in rings.into_iter().enumerate() {
                let mut exterior: Option<Vec<Coord>> = None;
                let mut holes = Vec::new();
                for mut ring in region {
                    let area = signed_area(&ring);
                    if area > 0.0 && exterior.as_ref().is_none_or(|e| signed_area(e) < area) {
                        if let Some(mut e) = exterior.replace(ring) {
                            e.reverse();
                            holes.push(e);
                        }
                    } else {
                        if area > 0.0 {
                            ring.reverse();
                        }
                        holes.push(ring);
                    }
                }
                let Some(mut exterior) = exterior else { continue };
                // South-up grids flip the orientation: exteriors run counter-clockwise, holes clockwise.
                if signed_area(&exterior) < 0.0 {
                    exterior.reverse();
                }
                for h in &mut holes {
                    if signed_area(h) > 0.0 {
                        h.reverse();
                    }
                }
                let v = value_of[label];
                let value = if integer { FieldValue::Integer(v as i64) } else { FieldValue::Float(v) };
                let geometry = Geometry::Polygon { exterior: Ring(exterior), interiors: holes.into_iter().map(Ring).collect() };
                layer.features.push(Feature { fid: label as u64, geometry: Some(geometry), attributes: vec![value] });
            }
            Ok(layer)
        }

        /// Splits a closed ring (without its closing vertex) that passes through a vertex more than once
        /// into rings that do not.
        fn split_at_repeats(ring: Vec<(usize, usize)>) -> Vec<Vec<(usize, usize)>> {
            let mut out = Vec::new();
            let mut stack: Vec<(usize, usize)> = Vec::with_capacity(ring.len());
            let mut position = std::collections::HashMap::new();
            for v in ring {
                if let Some(&p) = position.get(&v) {
                    let sub: Vec<_> = stack.drain(p..).collect();
                    for u in &sub[1..] {
                        position.remove(u);
                    }
                    out.push(sub);
                }
                position.insert(v, stack.len());
                stack.push(v);
            }
            out.push(stack);
            out
        }
    }

    #[test]
    fn same_output_as_pixel_labelling() {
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
        let mut state = 0x9017_6015u64;
        let mut cases = 0;
        for round in 0..12 {
            for &dt in &types {
                for &(w, h) in &sizes {
                    let (ds, mask) = crate::ops::rle_ccl::testing::random_dataset(&mut state, dt, w, h);
                    for eight in [false, true] {
                        let o = PolygonizeOptions {
                            connectedness8: eight,
                            ignore_nodata: round % 5 == 4,
                            mask: mask.clone(),
                            ..Default::default()
                        };
                        let want = reference::polygonize(&ds, &o).unwrap();
                        let got = polygonize(&ds, &o).unwrap();
                        assert_eq!(format!("{:?}", got.schema), format!("{:?}", want.schema));
                        assert_eq!(format!("{:?}", got.features), format!("{:?}", want.features), "{dt:?} {w}x{h} eight={eight}");
                        let one = crate::par::with_thread_limit(1, || polygonize(&ds, &o).unwrap());
                        assert_eq!(format!("{:?}", one.features), format!("{:?}", got.features), "1T vs NT {dt:?} {w}x{h}");
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 12 * 10 * 8 * 2);
    }

    #[test]
    fn pinch_points_and_checkerboards() {
        // Corners where a region touches itself diagonally, holes touching the exterior or one
        // another there, and checkerboards where every pixel is a region of its own.
        #[rustfmt::skip]
        let rasters: [(usize, usize, Vec<f64>); 4] = [
            (4, 4, vec![
                1.0, 1.0, 1.0, 1.0,
                1.0, 2.0, 1.0, 1.0,
                1.0, 1.0, 2.0, 1.0,
                1.0, 1.0, 1.0, 1.0,
            ]),
            (5, 5, vec![
                1.0, 1.0, 1.0, 1.0, 1.0,
                1.0, 2.0, 1.0, 2.0, 1.0,
                1.0, 1.0, 2.0, 1.0, 1.0,
                1.0, 2.0, 1.0, 2.0, 1.0,
                1.0, 1.0, 1.0, 1.0, 1.0,
            ]),
            (3, 3, vec![
                1.0, 2.0, 1.0,
                2.0, 1.0, 2.0,
                1.0, 2.0, 0.0,
            ]),
            (33, 29, (0..33 * 29).map(|i| ((i / 33 + i % 33) % 2) as f64 + 1.0).collect()),
        ];
        for (w, h, data) in rasters {
            for nodata in [None, Some(0.0)] {
                let ds = raster(w, h, &data, nodata);
                for eight in [false, true] {
                    let o = PolygonizeOptions { connectedness8: eight, ..Default::default() };
                    let want = reference::polygonize(&ds, &o).unwrap();
                    let got = polygonize(&ds, &o).unwrap();
                    assert_eq!(format!("{:?}", got.features), format!("{:?}", want.features), "{w}x{h} eight={eight}");
                }
            }
        }
    }

    #[test]
    fn empty_and_single_value_rasters() {
        for (w, h) in [(1, 1), (3, 1), (1, 3), (16, 16)] {
            for v in [0.0, 7.0] {
                let ds = raster(w, h, &vec![v; w * h], Some(0.0));
                let got = polygonize(&ds, &Default::default()).unwrap();
                assert_eq!(
                    format!("{:?}", got.features),
                    format!("{:?}", reference::polygonize(&ds, &Default::default()).unwrap().features)
                );
                assert_eq!(got.len(), (v != 0.0) as usize);
            }
        }
    }

    #[test]
    fn zero_sized_rasters() {
        for (w, h) in [(0, 0), (0, 5), (5, 0)] {
            let ds = raster(w, h, &[], Some(0.0));
            for eight in [false, true] {
                let o = PolygonizeOptions { connectedness8: eight, ..Default::default() };
                let (got, want) = (polygonize(&ds, &o), reference::polygonize(&ds, &o));
                match (&got, &want) {
                    (Ok(g), Ok(r)) => {
                        assert_eq!(format!("{:?}", g.features), format!("{:?}", r.features), "{w}x{h}");
                        assert_eq!(g.len(), 0);
                    }
                    _ => assert_eq!(format!("{got:?}"), format!("{want:?}"), "{w}x{h}"),
                }
            }
        }
    }

    #[test]
    fn signaling_nans_and_infinities() {
        let (snan, neg_snan) = (f32::from_bits(0x7f80_0001), f32::from_bits(0xff80_0001));
        #[rustfmt::skip]
        let v = vec![
            1.0, snan, snan, f32::INFINITY,
            neg_snan, f32::NAN, 2.0, f32::INFINITY,
            f32::NEG_INFINITY, f32::NEG_INFINITY, 2.0, 1.0,
        ];
        for nodata in [None, Some(f64::NAN), Some(1.0)] {
            let cfg = RasterConfig {
                cols: 4,
                rows: 3,
                x_min: 100.0,
                y_min: 200.0,
                cell_size: 10.0,
                nodata: nodata.unwrap_or(-9999.0),
                data_type: DataType::F32,
                ..Default::default()
            };
            let raster = Raster::from_data_native(cfg, crate::raster::RasterData::F32(v.clone())).unwrap();
            let ds = RasterDataset::new(raster, nodata.is_some());
            for eight in [false, true] {
                for ignore_nodata in [false, true] {
                    let o = PolygonizeOptions { connectedness8: eight, ignore_nodata, ..Default::default() };
                    let want = reference::polygonize(&ds, &o).unwrap();
                    let got = polygonize(&ds, &o).unwrap();
                    assert_eq!(format!("{:?}", got.features), format!("{:?}", want.features), "{nodata:?} eight={eight}");
                }
            }
        }
    }

    #[test]
    fn nan_mask_cells_are_omitted() {
        let ds = raster(2, 2, &[1.0, 2.0, 3.0, 4.0], None);
        for dt in [DataType::F32, DataType::F64] {
            let cfg = RasterConfig { cols: 2, rows: 2, bands: 1, data_type: dt, ..Default::default() };
            let data = match dt {
                DataType::F32 => crate::raster::RasterData::F32(vec![1.0, f32::NAN, 0.0, 1.0]),
                DataType::F64 => crate::raster::RasterData::F64(vec![1.0, f64::NAN, 0.0, 1.0]),
                _ => unreachable!(),
            };
            let mask = RasterDataset::new(Raster::from_data_native(cfg, data).unwrap(), false);
            let o = PolygonizeOptions { mask: Some(mask), ..Default::default() };
            let got = polygonize(&ds, &o).unwrap();
            let mut vals: Vec<i64> = got.features.iter().map(|f| f.attributes[0].as_i64().unwrap()).collect();
            vals.sort_unstable();
            assert_eq!(vals, vec![1, 4], "{dt:?}");
        }
    }
}
