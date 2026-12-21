//! Zone membership on one raster grid, computed once and shared by every band of every raster on
//! that grid: each zone's pixels as row spans, with their coverage fractions.

use super::super::rasterize::{Grid, RasterizeOptions, rasterize};
use super::{Statistic, ZonalOptions};
use crate::crs::{SpatialRef, Transformer};
use crate::vector::Ring;
use crate::{DataType, Error, Feature, Geometry, Layer, LazyRaster, Result};

/// A raster grid: zones computed for one grid apply to any raster with an equal key.
#[derive(Debug, Clone)]
pub(super) struct GridKey {
    pub cols: usize,
    pub rows: usize,
    pub geo_transform: [f64; 6],
    pub crs: SpatialRef,
}

impl GridKey {
    pub fn of(raster: &LazyRaster) -> Self {
        Self { cols: raster.width(), rows: raster.height(), geo_transform: raster.geo_transform(), crs: raster.crs() }
    }

    /// Same dimensions, geotransform and CRS (or both CRSs unknown).
    pub fn same(&self, other: &Self) -> bool {
        self.cols == other.cols
            && self.rows == other.rows
            && self.geo_transform == other.geo_transform
            && ((self.crs.is_unknown() && other.crs.is_unknown()) || self.crs.same_as(&other.crs))
    }
}

/// `len` pixels of one row from column `col`, each covered by the fraction `coverage` (1 in
/// binary modes). Fractional partial cells are spans of one pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Span {
    pub row: u32,
    pub col: u32,
    pub len: u32,
    pub coverage: f64,
}

/// One feature's pixels: spans in row-major order within rows `row_start..row_end`.
#[derive(Debug, Clone)]
pub(super) struct Zone {
    pub feature: usize,
    pub row_start: usize,
    pub row_end: usize,
    pub spans: Vec<Span>,
    /// The coverage of the whole zone, with the part outside the grid. Only
    /// [`Statistic::ValidFraction`] needs it: without, that of its pixels ([`Zone::coverage`]).
    pub size: f64,
}

impl Zone {
    /// The zone's pixel count, in 64 bits: a zone can cover more than 2^32 pixels of a 32-bit
    /// target's grid.
    pub fn pixels(&self) -> u64 {
        self.spans.iter().map(|s| u64::from(s.len)).sum()
    }

    /// The coverage of the zone's pixels: their count in binary modes.
    pub fn coverage(&self) -> f64 {
        self.spans.iter().map(|s| f64::from(s.len) * s.coverage).sum()
    }
}

/// The zones of a layer on one grid, sorted by first row. Features with null or empty geometry,
/// or no pixel in the grid, have no zone.
#[derive(Debug)]
pub(super) struct ZoneIndex {
    pub zones: Vec<Zone>,
}

/// The most pixels rasterized to count those of a zone across the grid's edge, a byte each; a
/// larger zone's size is its area, whose boundary pixels then hardly matter.
const COUNTED_PIXELS: f64 = if cfg!(test) { 1024.0 } else { 16_777_216.0 };

/// Builds the zones of `layer` on `grid`, transforming boundaries from the layer's CRS, for the
/// pixel rules and statistics of `options`.
pub(super) fn build(layer: &Layer, grid: &GridKey, options: &ZonalOptions) -> Result<ZoneIndex> {
    #[cfg(not(feature = "vector-ops"))]
    if options.fractional {
        return Err(Error::disabled("vector-ops"));
    }
    let src = SpatialRef::from_layer(layer);
    let needs_transform = match (src.is_unknown(), grid.crs.is_unknown()) {
        (true, true) => false,
        (true, false) | (false, true) => {
            return Err(Error::Crs("zones and raster must both declare a CRS, or both have no CRS".into()));
        }
        _ => !src.same_as(&grid.crs),
    };
    if needs_transform {
        Transformer::new(&src, &grid.crs)?;
    }
    // Spans hold rows and columns as u32.
    if grid.cols > u32::MAX as usize || grid.rows > u32::MAX as usize {
        return Err(Error::InvalidArgument(format!("zonal statistics take grids of at most {} rows and columns", u32::MAX)));
    }
    let inv = super::super::invert_gt(&grid.geo_transform).ok_or_else(|| Error::InvalidArgument("cannot invert the raster grid".into()))?;
    let indices: Vec<usize> = (0..layer.features.len()).collect();
    let zones = crate::par::map_init(
        &indices,
        || needs_transform.then(|| Transformer::new(&src, &grid.crs)).transpose(),
        |transform, &i| -> Result<Option<Zone>> {
            let transform = transform.as_ref().map_err(|e| Error::Crs(e.to_string()))?.as_ref();
            let f = &layer.features[i];
            zone(f, i, grid, &inv, transform, options).map_err(|e| Error::InvalidArgument(format!("zone {}: {e}", f.fid)))
        },
    );
    let mut zones: Vec<Zone> = zones.into_iter().filter_map(Result::transpose).collect::<Result<_>>()?;
    zones.sort_by_key(|z| (z.row_start, z.feature));
    Ok(ZoneIndex { zones })
}

fn zone(
    f: &Feature,
    feature: usize,
    grid: &GridKey,
    inv: &[f64; 6],
    transform: Option<&Transformer>,
    options: &ZonalOptions,
) -> Result<Option<Zone>> {
    let &ZonalOptions { all_touched, fractional, .. } = options;
    let Some(geometry) = f.geometry.as_ref().filter(|g| !g.is_empty()) else { return Ok(None) };
    let mut geometry = geometry.clone();
    crate::vector::map_coords(&mut geometry, &mut |c| {
        let (x, y) = match transform {
            Some(t) => t.transform(c.x, c.y)?,
            None => (c.x, c.y),
        };
        let (col, row) = super::super::apply_gt(inv, x, y);
        if !col.is_finite() || !row.is_finite() {
            return Err(Error::Crs("zone boundary could not be projected into the raster grid".into()));
        }
        c.x = col;
        c.y = -row;
        Ok(())
    })?;
    #[cfg(feature = "vector-ops")]
    if fractional {
        super::super::topology::require_valid(&geometry, f.fid)?;
    }
    let Some(bbox) = geometry.bbox() else { return Ok(None) };
    let col = (bbox.min_x.floor() - 1.0).clamp(0.0, grid.cols as f64) as usize;
    let row = ((-bbox.max_y).floor() - 1.0).clamp(0.0, grid.rows as f64) as usize;
    let end_col = (bbox.max_x.ceil() + 1.0).clamp(0.0, grid.cols as f64) as usize;
    let end_row = ((-bbox.min_y).ceil() + 1.0).clamp(0.0, grid.rows as f64) as usize;
    if col >= end_col || row >= end_row {
        return Ok(None);
    }
    let (cols, rows) = (end_col - col, end_row - row);
    let crosses = bbox.min_x < 0.0 || bbox.max_x > grid.cols as f64 || -bbox.max_y < 0.0 || -bbox.min_y > grid.rows as f64;
    let whole = if crosses && options.stats.contains(&Statistic::ValidFraction) {
        // Its window, without the grid's edges.
        let (col, row) = (bbox.min_x.floor() - 1.0, (-bbox.max_y).floor() - 1.0);
        let (cols, rows) = (bbox.max_x.ceil() + 1.0 - col, (-bbox.min_y).ceil() + 1.0 - row);
        if fractional || cols * rows > COUNTED_PIXELS {
            area(&geometry)
        } else {
            mask(geometry.clone(), (col, row), (cols as usize, rows as usize), all_touched)?.iter().map(|&p| f64::from(p)).sum()
        }
    } else {
        0.0
    };
    // A pixel mask becomes spans as it is: a byte per pixel of the zone's bounding box.
    let spans = if fractional {
        #[cfg(feature = "vector-ops")]
        {
            spans(&super::fractional::coverage(&geometry, col, row, cols, rows), col, row, cols)
        }
        #[cfg(not(feature = "vector-ops"))]
        {
            return Err(Error::disabled("vector-ops"));
        }
    } else {
        spans(&mask(geometry, (col as f64, row as f64), (cols, rows), all_touched)?, col, row, cols)
    };
    if spans.is_empty() {
        return Ok(None);
    }
    let row_start = spans[0].row as usize;
    let row_end = spans.last().map_or(row_start, |s| s.row as usize + 1);
    let mut zone = Zone { feature, row_start, row_end, spans, size: 0.0 };
    zone.size = zone.coverage().max(whole);
    Ok(Some(zone))
}

/// The pixels of `geometry` (1, else 0) in the window of `cols` by `rows` pixels at (`col`, `row`).
fn mask(geometry: Geometry, (col, row): (f64, f64), (cols, rows): (usize, usize), all_touched: bool) -> Result<Vec<u8>> {
    let mut layer = Layer::new("zone");
    layer.features.push(Feature { fid: 1, geometry: Some(geometry), attributes: Vec::new() });
    let options = RasterizeOptions {
        burn_values: vec![1.0],
        data_type: Some(DataType::U8),
        all_touched,
        grid: Some(Grid { cols, rows, geo_transform: [col, 1.0, 0.0, -row, 0.0, -1.0], crs: SpatialRef::default() }),
        ..Default::default()
    };
    let crate::raster::RasterData::U8(pixels) = rasterize(&[layer], &options)?.raster.data else { unreachable!() };
    Ok(pixels)
}

/// The planar area of a polygon or multipolygon, holes left out.
fn area(geometry: &Geometry) -> f64 {
    let polygon = |exterior: &Ring, holes: &[Ring]| exterior.signed_area().abs() - holes.iter().map(|h| h.signed_area().abs()).sum::<f64>();
    match geometry {
        Geometry::Polygon { exterior, interiors } => polygon(exterior, interiors),
        Geometry::MultiPolygon(parts) => parts.iter().map(|(exterior, holes)| polygon(exterior, holes)).sum(),
        _ => 0.0,
    }
}

/// Row-major spans of a cropped coverage window at (`col`, `row`): runs of full coverage merged,
/// each partial cell alone, uncovered cells left out.
fn spans<T: Copy + Into<f64>>(coverage: &[T], col: usize, row: usize, cols: usize) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    for (r, line) in coverage.chunks(cols).enumerate() {
        for (c, v) in line.iter().enumerate() {
            let v: f64 = (*v).into();
            if v == 0.0 {
                continue;
            }
            let (row, col) = ((row + r) as u32, (col + c) as u32);
            if let Some(last) = spans.last_mut().filter(|s| v == 1.0 && s.coverage == 1.0 && s.row == row && s.col + s.len == col) {
                last.len += 1;
            } else {
                spans.push(Span { row, col, len: 1, coverage: v });
            }
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::{GridKey, Span, Statistic, ZonalOptions, build, spans};
    use crate::crs::SpatialRef;
    use crate::{Feature, Geometry, Layer};

    /// The size of a zone across the edge: its pixels, or its area past `COUNTED_PIXELS`; without
    /// `valid_fraction`, its pixels on the grid.
    #[test]
    fn size_of_a_zone_across_the_edge() {
        let grid = GridKey { cols: 10, rows: 10, geo_transform: [0.0, 1.0, 0.0, 10.0, 0.0, -1.0], crs: SpatialRef::default() };
        let size = |wkt: &str, stats: Vec<Statistic>| {
            let mut layer = Layer::new("zones");
            layer.features.push(Feature { fid: 1, geometry: Some(Geometry::from_wkt(wkt).unwrap()), attributes: vec![] });
            build(&layer, &grid, &ZonalOptions { stats, ..Default::default() }).unwrap().zones[0].size
        };
        let (small, large) = ("POLYGON ((-6 1, 4.6 1, 4.6 5, -6 5, -6 1))", "POLYGON ((-600 1, 4.6 1, 4.6 5, -600 5, -600 1))");
        assert_eq!(size(small, vec![Statistic::ValidFraction]), 44.0, "11 pixel centres by 4");
        assert_eq!(size(small, vec![Statistic::Count]), 20.0);
        assert!((size(large, vec![Statistic::ValidFraction]) - 604.6 * 4.0).abs() < 1e-9);
    }

    #[test]
    fn spans_merge_full_runs_and_keep_partial_cells_alone() {
        let coverage = [0., 1., 1., 0.5, 1., 1., 0., 0., 0.25];
        let got = spans(&coverage, 10, 20, 3);
        let s = |row, col, len, coverage| Span { row, col, len, coverage };
        assert_eq!(got, [s(20, 11, 2, 1.), s(21, 10, 1, 0.5), s(21, 11, 2, 1.), s(22, 12, 1, 0.25)]);
    }
}
