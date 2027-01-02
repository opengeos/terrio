//! Window/overview-preserving band and crop views used between pipeline steps.
use crate::cog::{StreamedSource, WindowSource};
use crate::ops::{
    Grid, Resampling,
    overview::OverviewSelection,
    warp::{WarpOptions, WarpSource, WarpSourceInfo},
};
use crate::raster::{DataType, RasterData};
use crate::{Error, LazyRaster, RasterDataset, Result, Window, WindowOptions};
use std::sync::Mutex;

pub(super) fn clear_statistics(dataset: &mut RasterDataset) {
    dataset.raster.metadata.retain(|(key, _)| !key.starts_with("STATISTICS_"));
    for band in &mut dataset.band_metadata {
        band.items.retain(|(key, _)| !key.starts_with("STATISTICS_"));
    }
}

struct View {
    referenced: bool,
    source: Mutex<LazyRaster>,
    bands: Vec<usize>,
    crop: Window,
    full_size: (usize, usize),
    overviews: Vec<(usize, usize)>,
    /// Per overview, the overviews of the source's band of it (see `level_band_overviews`).
    level_overviews: Vec<Vec<usize>>,
    block: Option<(usize, usize)>,
    mask: bool,
    alpha: Option<usize>,
    band_types: Vec<DataType>,
}
impl View {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, LazyRaster>> {
        self.source.lock().map_err(|_| Error::InvalidData("pipeline raster lock poisoned".into()))
    }
    fn map_bands(&self, bands: &[usize]) -> Result<Vec<usize>> {
        bands
            .iter()
            .map(|b| {
                b.checked_sub(1)
                    .and_then(|i| self.bands.get(i))
                    .copied()
                    .ok_or_else(|| Error::InvalidArgument("invalid pipeline view band".into()))
            })
            .collect()
    }
    /// The source level's columns and rows a crop's level samples for a window of it: of each of
    /// its pixels, the source level's pixel holding its centre (nearest sampling). The crop's level
    /// is the crop's extent at the level's size (the scaled crop's transform); its centres are
    /// mapped to the source level by the ratio of their sizes or, of a level the source places
    /// apart from that scaled transform (a GeoZarr multiscales level's own `spatial:transform`),
    /// through ground coordinates onto its own grid, the level's edge pixels standing for centres
    /// past them.
    fn overview_coordinates(&self, source: &LazyRaster, level: usize, window: Window) -> Result<(Vec<usize>, Vec<usize>)> {
        let &(sw, sh) = source.overviews().get(level - 1).ok_or_else(|| Error::InvalidArgument("invalid source overview".into()))?;
        let &(vw, vh) = self.overviews.get(level - 1).ok_or_else(|| Error::InvalidArgument("invalid view overview".into()))?;
        let placed = source.placed_level_pixel_map(None, level - 1);
        // A level placed apart maps centres through its affine map; another by the ratio of the
        // sizes, multiplied before it is divided (`centre * (3 / 5)` floors otherwise than
        // `centre * 3 / 5`).
        let axis =
            |offset: usize, length: usize, start: usize, count: usize, view: usize, map: Option<(f64, f64)>, full: usize, source: usize| {
                (start..start + count)
                    .map(|i| {
                        let centre = offset as f64 + (i as f64 + 0.5) * length as f64 / view as f64;
                        let at = match map {
                            Some((a, b)) => centre * a + b,
                            None => centre * source as f64 / full as f64,
                        };
                        (at.floor().max(0.0) as usize).min(source - 1)
                    })
                    .collect()
            };
        Ok((
            axis(self.crop.x, self.crop.width, window.x, window.width, vw, placed.map(|[a, b, _, _]| (a, b)), self.full_size.0, sw),
            axis(self.crop.y, self.crop.height, window.y, window.height, vh, placed.map(|[_, _, a, b]| (a, b)), self.full_size.1, sh),
        ))
    }
    fn read_data(&self, level: usize, window: Window, bands: &[usize], cancel: Option<&crate::cancel::Cancellation>) -> Result<RasterData> {
        if let Some(c) = cancel {
            c.check()?;
        }
        let selected = self.map_bands(bands)?;
        let mut source = self.lock()?;
        if window.width == 0 || window.height == 0 {
            return Ok(RasterData::new_filled(source.data_type(), 0, 0.));
        }
        if self.crop == Window::full(self.full_size.0, self.full_size.1) || level == 0 {
            let window = Window::new(
                window.x + if level == 0 { self.crop.x } else { 0 },
                window.y + if level == 0 { self.crop.y } else { 0 },
                window.width,
                window.height,
            );
            return Ok(source
                .read_window_with_cancel(window, &WindowOptions { bands: selected, overview: level.checked_sub(1) }, cancel)?
                .raster
                .data);
        }
        let (cols, rows) = self.overview_coordinates(&source, level, window)?;
        let options = WindowOptions { bands: selected.clone(), overview: Some(level - 1) };
        if let Some(data) = source.read_sampled_with_cancel(&cols, &rows, &options, cancel)? {
            return Ok(data);
        }
        let bounds = sample_bounds(&cols, &rows);
        let data = source.read_window_with_cancel(bounds, &options, cancel)?.raster.data;
        macro_rules! gather { ($($kind:ident),*) => { match data { $(RasterData::$kind(values) => RasterData::$kind(gather_values(&values, bounds, &cols, &rows, selected.len())),)* } }; }
        Ok(gather!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64))
    }
}
fn sample_bounds(cols: &[usize], rows: &[usize]) -> Window {
    Window::new(cols[0], rows[0], cols[cols.len() - 1] - cols[0] + 1, rows[rows.len() - 1] - rows[0] + 1)
}
fn gather_values<T: Copy>(values: &[T], bounds: Window, cols: &[usize], rows: &[usize], bands: usize) -> Vec<T> {
    let mut output = Vec::with_capacity(cols.len() * rows.len() * bands);
    for band in 0..bands {
        for row in rows {
            for col in cols {
                output.push(values[band * bounds.width * bounds.height + (row - bounds.y) * bounds.width + col - bounds.x]);
            }
        }
    }
    output
}

impl WindowSource for View {
    fn geotransform_present(&self) -> Option<bool> {
        Some(self.referenced)
    }
    fn band_data_type(&self, band: usize) -> Option<DataType> {
        band.checked_sub(1).and_then(|b| self.band_types.get(b)).copied()
    }
    fn alpha_band(&self) -> Option<usize> {
        self.alpha
    }
    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }
    fn overviews(&self) -> Vec<(usize, usize)> {
        self.overviews.clone()
    }
    /// A view of the whole source reads its levels whole (`read_data`), so they keep the source's
    /// own geotransform. A crop's level is the crop's extent at the level's size, the scaled
    /// crop's transform (`None`), whose pixels sample the source's level where their centres are
    /// (`overview_coordinates`), also of a level the source places apart from its scaled full
    /// resolution. A poisoned lock gives `None` here, and fails the level's read itself.
    fn overview_geo_transform(&self, overview: usize) -> Option<[f64; 6]> {
        if self.crop != Window::full(self.full_size.0, self.full_size.1) {
            return None;
        }
        self.lock().ok()?.level_geo_transform(Some(overview)).ok()
    }
    fn level_band_overviews(&self, level: usize) -> Vec<usize> {
        level.checked_sub(1).and_then(|i| self.level_overviews.get(i).cloned()).unwrap_or_default()
    }
    fn level_resampling(&mut self, overview: usize) -> Option<String> {
        self.lock().ok()?.level_resampling(overview)
    }
    fn block_size(&self) -> Option<(usize, usize)> {
        self.block
    }
    /// A view's block grid may be offset from its source's by the crop, so its cells do not merge.
    fn native_blocks_within_read_limit(&mut self) -> bool {
        false
    }
    fn has_mask(&self) -> bool {
        self.mask
    }
    fn input_paths(&self) -> Result<Vec<String>> {
        self.lock()?.input_paths()
    }
    fn primary_input_paths(&self) -> Result<Vec<String>> {
        self.lock()?.primary_input_paths()
    }
    fn streamed(&self) -> Option<&dyn StreamedSource> {
        Some(self)
    }
    fn reads_by_window(&self) -> bool {
        self.lock().is_ok_and(|source| source.reads_by_window())
    }
    fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        self.read_data(level, window, bands, None)
    }
    fn read_with_cancel(
        &mut self,
        level: usize,
        window: Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        self.read_data(level, window, bands, cancel)
    }
    fn read_for_resampling_with_cancel(
        &mut self,
        level: usize,
        window: Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        self.read_data(level, window, bands, cancel)
    }
    fn read_mask(&mut self, level: usize, window: Window) -> Result<Option<Vec<u8>>> {
        if !self.mask {
            return Ok(None);
        }
        if window.width == 0 || window.height == 0 {
            return Ok(Some(vec![]));
        }
        if level == 0 || self.crop == Window::full(self.full_size.0, self.full_size.1) {
            let window = Window::new(
                window.x + if level == 0 { self.crop.x } else { 0 },
                window.y + if level == 0 { self.crop.y } else { 0 },
                window.width,
                window.height,
            );
            return self.lock()?.read_mask(window, level.checked_sub(1));
        }
        let mut source = self.lock()?;
        let (cols, rows) = self.overview_coordinates(&source, level, window)?;
        let bounds = sample_bounds(&cols, &rows);
        Ok(source.read_mask(bounds, Some(level - 1))?.map(|values| gather_values(&values, bounds, &cols, &rows, 1)))
    }
    fn read_sampled(&mut self, level: usize, cols: &[usize], rows: &[usize], bands: &[usize]) -> Result<Option<RasterData>> {
        self.read_sampled_with_cancel(level, cols, rows, bands, None)
    }
    fn read_sampled_with_cancel(
        &mut self,
        level: usize,
        cols: &[usize],
        rows: &[usize],
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<Option<RasterData>> {
        if let Some(c) = cancel {
            c.check()?;
        }
        if level > 0 && self.crop != Window::full(self.full_size.0, self.full_size.1) {
            return Ok(None);
        }
        let cols: Vec<_> = cols.iter().map(|x| x + if level == 0 { self.crop.x } else { 0 }).collect();
        let rows: Vec<_> = rows.iter().map(|y| y + if level == 0 { self.crop.y } else { 0 }).collect();
        self.lock()?.read_sampled_with_cancel(
            &cols,
            &rows,
            &WindowOptions { bands: self.map_bands(bands)?, overview: level.checked_sub(1) },
            cancel,
        )
    }
}
impl StreamedSource for View {
    fn inputs(&self) -> Vec<String> {
        self.checked_inputs().unwrap_or_default()
    }
    fn checked_inputs(&self) -> Result<Vec<String>> {
        self.lock()?.input_paths()
    }
    fn read_rows(&self, window: Window, bands: &[usize]) -> Result<RasterData> {
        self.read_data(0, window, bands, None)
    }
}

pub(super) fn preserve_reference(source: LazyRaster, referenced: bool) -> Result<LazyRaster> {
    if referenced { Ok(source) } else { view_inner(source, vec![], None, Some(false)) }
}
pub(super) fn view(source: LazyRaster, bands: Vec<usize>, crop: Option<Window>) -> Result<LazyRaster> {
    view_inner(source, bands, crop, None)
}
fn view_inner(source: LazyRaster, bands: Vec<usize>, crop: Option<Window>, reference: Option<bool>) -> Result<LazyRaster> {
    let referenced = reference.unwrap_or_else(|| source.geotransform_present());
    let full_size = (source.width(), source.height());
    let crop = crop.unwrap_or_else(|| Window::full(full_size.0, full_size.1));
    if !crop.fits(full_size.0, full_size.1) || crop.width == 0 || crop.height == 0 {
        return Err(Error::InvalidArgument("pipeline crop is outside source dimensions".into()));
    }
    let bands = if bands.is_empty() { (1..=source.band_count()).collect() } else { bands };
    if bands.iter().any(|b| *b == 0 || *b > source.band_count()) {
        return Err(Error::InvalidArgument("pipeline band is out of range".into()));
    }
    if source.is_complex() {
        return Err(Error::Unsupported("pipeline band/crop views of complex rasters are not supported".into()));
    }
    let source_alpha = source.alpha_band();
    let alpha = source_alpha.and_then(|a| bands.iter().position(|b| *b == a).map(|i| i + 1));
    let mask = source.has_mask();
    let block = source.block_size();
    let original = source.header();
    let mut header = original.clone();
    header.raster.cols = crop.width;
    header.raster.rows = crop.height;
    header.raster.bands = bands.len();
    header.raster.data = RasterData::new_filled(source.data_type(), 0, 0.);
    let gt = source.level_geo_transform(None)?;
    header.set_geo_transform([
        gt[0] + crop.x as f64 * gt[1] + crop.y as f64 * gt[2],
        gt[1],
        gt[2],
        gt[3] + crop.x as f64 * gt[4] + crop.y as f64 * gt[5],
        gt[4],
        gt[5],
    ]);
    header.gcps = original
        .gcps
        .iter()
        .cloned()
        .map(|mut g| {
            g.pixel -= crop.x as f64;
            g.line -= crop.y as f64;
            g
        })
        .collect();
    if let Some(geolocation) = &mut header.geolocation {
        geolocation.pixel_offset -= crop.x as f64;
        geolocation.line_offset -= crop.y as f64;
    }
    header.band_metadata = bands
        .iter()
        .map(|b| {
            let mut metadata = original.band_metadata.get(b - 1).cloned().unwrap_or_default();
            let color = original.band_color_interp(*b);
            metadata.color_interp = Some(if bands.len() == 1 && color == "Undefined" { "Gray" } else { color }.to_string());
            metadata
        })
        .collect();
    header.raster.metadata = crate::ops::translate::select_band_items(&original.raster.metadata, &bands);
    header.band_nodata = bands.iter().map(|b| source.band_nodata(*b)).collect();
    header.band_integer_nodata = bands.iter().map(|b| source.band_integer_nodata(*b, None)).collect();
    header.integer_nodata = header.band_integer_nodata.first().copied().flatten();
    header.has_nodata = header.band_nodata.first().copied().flatten().is_some();
    header.raster.nodata = header.band_nodata.first().copied().flatten().unwrap_or(-9999.);
    if bands != [1] {
        header.color_table.clear();
    }
    if crop != Window::full(full_size.0, full_size.1) {
        clear_statistics(&mut header);
    }
    let band_types = bands.iter().map(|b| source.band_data_type(*b)).collect();
    let overviews = source
        .overviews()
        .into_iter()
        .map(|(w, h)| {
            (
                ((crop.width as u128 * w as u128).div_ceil(full_size.0 as u128) as usize).max(1),
                ((crop.height as u128 * h as u128).div_ceil(full_size.1 as u128) as usize).max(1),
            )
        })
        .collect();
    // The view keeps each overview's nested overviews (an external `.ovr`'s images): the same
    // overviews, numbered the same, as the source's.
    let level_overviews: Vec<Vec<usize>> = (0..source.overviews().len()).map(|i| source.level_overviews(Some(i))).collect();
    let reader =
        View { referenced, source: Mutex::new(source), bands, crop, full_size, overviews, level_overviews, block, mask, alpha, band_types };
    Ok(LazyRaster::from_source(header, Box::new(reader)))
}

struct MaskSource {
    source: Mutex<LazyRaster>,
    overviews: Vec<(usize, usize)>,
}
impl WindowSource for MaskSource {
    fn overviews(&self) -> Vec<(usize, usize)> {
        self.overviews.clone()
    }
    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }
    /// The mask of a level is placed where the level is (a GeoZarr multiscales level's own
    /// `spatial:transform`). A poisoned lock gives `None` here, and fails the level's read itself.
    fn overview_geo_transform(&self, overview: usize) -> Option<[f64; 6]> {
        self.source.lock().ok()?.level_geo_transform(Some(overview)).ok()
    }
    fn read(&mut self, level: usize, window: Window, _bands: &[usize]) -> Result<RasterData> {
        let source = self.source.get_mut().map_err(|_| Error::InvalidData("pipeline mask lock poisoned".into()))?;
        Ok(RasterData::U8(source.read_mask(window, level.checked_sub(1))?.unwrap_or_else(|| vec![255; window.width * window.height])))
    }
}
fn mask_source(source: &mut LazyRaster) -> Result<LazyRaster> {
    let full = source.header();
    let header = crate::ops::raster_header(
        Grid { width: source.width(), height: source.height(), geo_transform: full.geo_transform() },
        DataType::U8,
        1,
        None,
        &full.crs(),
    )?;
    let overviews = source.overviews();
    let source = source.shared();
    Ok(LazyRaster::from_source(header, Box::new(MaskSource { source: Mutex::new(source), overviews })))
}

pub(super) fn warp(source: &mut LazyRaster, options: &WarpOptions) -> Result<LazyRaster> {
    warp_inner(source, options, true)
}
pub(super) fn resize(source: &mut LazyRaster, options: &WarpOptions) -> Result<LazyRaster> {
    // Resize samples raw pixels and the validity plane independently, like GDAL
    // Translate; reprojection instead excludes masked pixels from interpolation.
    warp_inner(source, options, false)
}
/// A raster warped by its raw pixels, whatever its dataset mask says.
struct RawPixels<'a>(&'a mut LazyRaster);
impl WarpSource for RawPixels<'_> {
    fn with_dataset(&self, visit: &mut dyn FnMut(&RasterDataset)) -> Result<bool> {
        self.0.with_dataset(visit)
    }
    fn info(&mut self) -> Result<WarpSourceInfo> {
        self.0.info()
    }
    fn overview_geo_transform(&mut self, overview: usize) -> Option<[f64; 6]> {
        WarpSource::overview_geo_transform(self.0, overview)
    }
    fn has_mask(&mut self) -> Result<bool> {
        Ok(false)
    }
    fn read_window(&mut self, window: Window, options: &WindowOptions) -> Result<RasterDataset> {
        self.0.read_window(window, options)
    }
}
fn warp_inner(source: &mut LazyRaster, options: &WarpOptions, mask_pixels: bool) -> Result<LazyRaster> {
    let referenced = source.geotransform_present() || options.dst_srs.is_some();
    let original = source.header();
    let mut output = if mask_pixels {
        crate::ops::warp::warp_lazy(source, options)?
    } else {
        let raw_options =
            WarpOptions { src_alpha: crate::ops::warp::AlphaBand::None, dst_alpha: crate::ops::warp::AlphaBand::None, ..options.clone() };
        crate::ops::warp::warp_sources(&mut [&mut RawPixels(source)], &raw_options)?
    };
    // Independent source metadata survives changes of grid; derived statistics do not.
    // Unlike multi-source `warp::copies_item`, a single-source pipeline step preserves
    // band layout and keeps dataset/band items (including netCDF `BAND_<n>#` and `TERRIO#`
    // packing) as `read ! write` does, dropping only stale statistics and, on reproject,
    // source `.prj` text.
    output.raster.metadata = original.raster.metadata.clone();
    if options.dst_srs.is_some() {
        // The text of the source's `.prj` is not the output's CRS (see `LazyRaster::assign_crs`).
        output.raster.metadata.retain(|(k, _)| !k.ends_with("_prj_text"));
    }
    if output.raster.bands == original.raster.bands {
        output.band_metadata = original.band_metadata.clone();
    }
    clear_statistics(&mut output);
    output.color_table = original.color_table.clone();
    if !mask_pixels && LazyRaster::has_mask(source) {
        let mut mask = mask_source(source)?;
        let mut mask_options = options.clone();
        mask_options.output_type = Some(DataType::U8);
        mask_options.resampling = Resampling::Nearest;
        mask_options.overview = OverviewSelection::Auto;
        mask_options.src_nodata = crate::ops::warp::Nodata::None;
        mask_options.dst_nodata = crate::ops::warp::Nodata::None;
        let mask = crate::ops::warp::warp_lazy(&mut mask, &mask_options)?
            .raster
            .data
            .to_f64_vec()
            .into_iter()
            .map(|v| if v == 0. { 0 } else { 255 })
            .collect();
        preserve_reference(LazyRaster::from_masked_dataset(output, mask)?, referenced)
    } else {
        preserve_reference(LazyRaster::from(output), referenced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source with two overviews, whose band of the first has the second as its own overview,
    /// as an external `.ovr`'s first image does.
    struct NestedSource;
    impl WindowSource for NestedSource {
        fn overviews(&self) -> Vec<(usize, usize)> {
            vec![(512, 512), (256, 256)]
        }
        fn level_band_overviews(&self, level: usize) -> Vec<usize> {
            if level == 1 { vec![1] } else { Vec::new() }
        }
        fn read(&mut self, _level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
            Ok(RasterData::U8(vec![0; window.width * window.height * bands.len()]))
        }
    }

    /// A crop of an unreferenced raster (a plain PNG's layout) reports no geotransform through
    /// either accessor, although the view's header holds the crop's unit-pixel grid.
    #[test]
    fn view_of_an_unreferenced_raster_has_no_geotransform() {
        let cfg = crate::RasterConfig { cols: 8, rows: 6, bands: 1, data_type: DataType::U8, ..Default::default() };
        let mut ds = RasterDataset::new(crate::Raster::from_data(cfg, vec![1.0; 48]).unwrap(), false);
        ds.geotransform_present = Some(false);
        let source = LazyRaster::from(ds);
        assert!(!source.geotransform_present() && !source.has_geo_transform());
        let cropped = view(source, vec![], Some(Window { x: 2, y: 1, width: 4, height: 3 })).unwrap();
        assert!(!cropped.geotransform_present(), "geotransform_present");
        assert!(!cropped.has_geo_transform(), "has_geo_transform");
        // A source that does not say (`NestedSource`) takes its header's flag.
        let mut header = cropped.header();
        header.geotransform_present = Some(false);
        let unsaid = LazyRaster::from_source(header, Box::new(NestedSource));
        assert!(!unsaid.geotransform_present() && !unsaid.has_geo_transform(), "a source without its own flag");
    }

    /// A source whose one overview is placed apart from its scaled full resolution.
    struct PlacedSource;
    impl WindowSource for PlacedSource {
        fn overviews(&self) -> Vec<(usize, usize)> {
            vec![(4, 3)]
        }
        fn overview_geo_transform(&self, overview: usize) -> Option<[f64; 6]> {
            (overview == 0).then_some([105.0, 20.0, 0.0, 195.0, 0.0, -20.0])
        }
        fn read(&mut self, _level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
            Ok(RasterData::U8(vec![0; window.width * window.height * bands.len()]))
        }
    }

    /// The mask of a level placed apart from its scaled full resolution is placed where the level
    /// is, and so is the level of a whole view; a crop's level keeps the scaled crop's, sampling
    /// the placed level where its pixels' centres are.
    #[test]
    fn masks_and_views_of_a_placed_level_keep_its_transform() {
        let cfg = crate::RasterConfig {
            cols: 8,
            rows: 6,
            bands: 1,
            data_type: DataType::U8,
            x_min: 100.0,
            y_min: 140.0,
            cell_size: 10.0,
            ..Default::default()
        };
        let memory = LazyRaster::from(RasterDataset::new(crate::Raster::from_data(cfg, vec![1.0; 48]).unwrap(), false));
        let mut source = LazyRaster::from_source(memory.header(), Box::new(PlacedSource));
        assert_eq!(source.geo_transform(), [100.0, 10.0, 0.0, 200.0, 0.0, -10.0]);
        let placed = [105.0, 20.0, 0.0, 195.0, 0.0, -20.0];
        assert_eq!(source.level_geo_transform(Some(0)).unwrap(), placed);
        assert_eq!(mask_source(&mut source).unwrap().level_geo_transform(Some(0)).unwrap(), placed);
        let whole = view(source.shared(), vec![], None).unwrap();
        assert_eq!(whole.level_geo_transform(Some(0)).unwrap(), placed);
        let crop = view(source.shared(), vec![], Some(Window { x: 2, y: 2, width: 4, height: 4 })).unwrap();
        // The crop's 2x2 level is the crop's extent, (120, 180) to (160, 140), in 20-unit pixels,
        // whose centres the placed level's pixels holding them stand for
        // (`crops_of_offset_multiscales_levels_sample_the_level_where_their_pixels_are` in
        // `tests/stac_geozarr.rs` checks the values).
        assert_eq!(crop.overviews(), vec![(2, 2)]);
        assert_eq!(crop.level_geo_transform(Some(0)).unwrap(), [120.0, 20.0, 0.0, 180.0, 0.0, -20.0]);
    }

    #[test]
    fn pipeline_view_keeps_nested_overviews_of_its_source() {
        let cfg = crate::raster::RasterConfig { cols: 1024, rows: 1024, bands: 2, data_type: DataType::U8, ..Default::default() };
        let ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![7; 2 * 1024 * 1024])).unwrap(), false);
        let memory = LazyRaster::from(ds);
        let source = LazyRaster::from_source(memory.header(), Box::new(NestedSource));
        let pipeline = view(source, vec![1], None).unwrap();
        assert_eq!(pipeline.level_overviews(Some(0)), vec![1]);
        assert!(pipeline.level_overviews(Some(1)).is_empty());
    }
}
