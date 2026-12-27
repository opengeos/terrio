//! The processing operations, as the command line and Python offer them: `warp`, `translate`,
//! `rasterize`, `polygonize`, `dem`, `calc`, `mosaic`, `proximity`, `sieve`, `neighbors`,
//! `nearblack`, `cleanCollar` and `enhance`.
//!
//! Inputs are `Dataset`s, or the bytes of a file (a `Uint8Array`, or `{ bytes, filename }` when
//! the format cannot be told from the bytes); vector inputs may also be GeoJSON (an object or a
//! string). Outputs are `Dataset`s, written to bytes with `toBytes`. Options are objects with
//! camelCase names after the command-line options (`tSrs`, `srcNodata`, `cropToCutline`...).

use crate::pixel::NodataValue;
use crate::{Dataset, Inner, OverviewArg, js_err, parse_options};
use serde::Deserialize;
use std::cell::RefCell;
use terrio::crs::SpatialRef;
use terrio::formats::VectorDriver;
use terrio::ops::Resampling;
use terrio::ops::calc::{CalcExtent, CalcInput, CalcNodata, CalcOptions};
use terrio::ops::dem::{ColorMap, ColorSelection, DemOptions, DemProduct, GradientAlg, Shading, TriAlg};
use terrio::ops::mosaic::{MosaicOptions, MosaicSource, ResolutionStrategy};
use terrio::ops::parse_data_type;
use terrio::ops::polygonize::PolygonizeOptions;
use terrio::ops::proximity::{ProximityOptions, parse_values};
use terrio::ops::rasterize::{Grid, MergeAlg, RasterizeOptions};
use terrio::ops::sieve::{SieveMask, SieveOptions};
use terrio::ops::translate::{Scale, Size, TranslateOptions};
use terrio::ops::vector_filter::VectorTranslateOptions;
use terrio::ops::warp::{AlphaBand, Cutline, Nodata, ProgressCallback, WarpOptions};
use terrio::{Layer, RasterDataset};
use wasm_bindgen::prelude::*;

pub(crate) fn invalid(msg: impl std::fmt::Display) -> JsError {
    JsError::new(&msg.to_string())
}

/// The bytes of a file given as a `Uint8Array` or `{ bytes, filename }`, with its file name.
pub(crate) fn file_bytes(v: &JsValue) -> Option<(Vec<u8>, String)> {
    if let Some(a) = v.dyn_ref::<js_sys::Uint8Array>() {
        return Some((a.to_vec(), "data".into()));
    }
    if v.is_object() && !js_sys::Array::is_array(v) {
        let bytes = js_sys::Reflect::get(v, &JsValue::from_str("bytes")).ok()?;
        let a = bytes.dyn_ref::<js_sys::Uint8Array>()?;
        let name = js_sys::Reflect::get(v, &JsValue::from_str("filename")).ok()?.as_string().unwrap_or_else(|| "data".into());
        return Some((a.to_vec(), name));
    }
    None
}

/// A raster given to an operation: a `Dataset`, or a file's bytes.
pub(crate) fn input_raster(v: &JsValue) -> Result<RasterDataset, JsError> {
    if let Some(inner) = Dataset::lookup(v) {
        return match &mut *inner.borrow_mut() {
            Inner::Raster(r) => r.read().map_err(js_err),
            Inner::Vector(..) => Err(invalid("expected a raster, got a vector dataset")),
        };
    }
    if let Some((bytes, name)) = file_bytes(v) {
        return terrio::memory::open_raster_bytes(bytes, &name).map_err(js_err);
    }
    Err(invalid("expected a raster: a Dataset, a Uint8Array or { bytes, filename }"))
}

/// A raster given to an operation, read lazily: a `Dataset` (sharing its reader) or a file's bytes.
pub(crate) fn input_lazy_raster(v: &JsValue) -> Result<terrio::LazyRaster, JsError> {
    if let Some(inner) = Dataset::lookup(v) {
        return match &mut *inner.borrow_mut() {
            Inner::Raster(r) => Ok(r.shared()),
            Inner::Vector(..) => Err(invalid("expected a raster, got a vector dataset")),
        };
    }
    if let Some((bytes, name)) = file_bytes(v) {
        return terrio::memory::open_raster_lazy_bytes(bytes, &name).map_err(js_err);
    }
    Err(invalid("expected a raster: a Dataset, a Uint8Array or { bytes, filename }"))
}

/// Rasters given to an operation: one, or an array of them.
pub(crate) fn input_rasters(v: &JsValue) -> Result<Vec<RasterDataset>, JsError> {
    let out: Vec<RasterDataset> = if js_sys::Array::is_array(v) {
        js_sys::Array::from(v).iter().map(|i| input_raster(&i)).collect::<Result<_, _>>()?
    } else {
        vec![input_raster(v)?]
    };
    if out.is_empty() {
        return Err(invalid("no input rasters"));
    }
    Ok(out)
}

/// Vector layers given to an operation: a `Dataset`, a file's bytes, or geometries as
/// [`crate::from_geojson`] takes them (GeoJSON, an array of geometries, bounds or WKT).
pub(crate) fn input_layers(v: &JsValue) -> Result<Vec<Layer>, JsError> {
    if let Some(inner) = Dataset::lookup(v) {
        return match &*inner.borrow() {
            Inner::Vector(layers, _) => match Dataset::lookup_style_table(v) {
                Some(table) => Ok(crate::resolve_styles(layers.clone(), &table)),
                None => Ok(layers.clone()),
            },
            Inner::Raster(_) => Err(invalid("expected a vector dataset, got a raster")),
        };
    }
    if let Some((bytes, name)) = file_bytes(v) {
        return terrio::memory::open_vector_bytes(bytes, &name, &Default::default()).map(|d| d.into_resolved_layers()).map_err(js_err);
    }
    if v.is_object() || v.is_string() {
        let ds = crate::from_geojson(v.clone(), None, None)?;
        let inner = ds.inner.borrow();
        if let Inner::Vector(layers, _) = &*inner {
            return Ok(layers.clone());
        }
    }
    Err(invalid("expected vector data: a Dataset, a Uint8Array, { bytes, filename }, GeoJSON, WKT or bounds"))
}

/// Select file layers while their source name and complete inventory are still available.
pub(crate) fn selected_input_layers(v: &JsValue, names: &[String]) -> Result<Vec<Layer>, JsError> {
    if let Some((bytes, name)) = file_bytes(v) {
        let options = terrio::VectorOpenOptions { layers: names.to_vec(), ..Default::default() };
        return terrio::memory::open_vector_bytes(bytes, &name, &options).map(|d| d.into_resolved_layers()).map_err(js_err);
    }
    terrio::ops::vector_filter::select_layers(input_layers(v)?, names).map_err(js_err)
}

/// Takes the options that are JavaScript values (datasets) out of an options object, returning
/// them and a copy of the object without them, for the others to be parsed.
pub(crate) fn split_options(options: &JsValue, keys: &[&str]) -> Result<(JsValue, Vec<Option<JsValue>>), JsError> {
    if options.is_undefined() || options.is_null() {
        return Ok((JsValue::UNDEFINED, vec![None; keys.len()]));
    }
    if !options.is_object() {
        return Err(invalid("options must be an object"));
    }
    let copy = js_sys::Object::assign(&js_sys::Object::new(), &js_sys::Object::from(options.clone()));
    let mut taken = Vec::with_capacity(keys.len());
    for k in keys {
        let key = JsValue::from_str(k);
        let v = js_sys::Reflect::get(&copy, &key).unwrap_or(JsValue::UNDEFINED);
        let _ = js_sys::Reflect::delete_property(&copy, &key);
        taken.push((!v.is_undefined() && !v.is_null()).then_some(v));
    }
    Ok((copy.into(), taken))
}

pub(crate) fn srs(s: Option<&str>) -> Result<Option<SpatialRef>, JsError> {
    s.map(SpatialRef::parse_literal).transpose().map_err(js_err)
}

/// A number, a list of numbers, or a word (`"none"`, or `"nan"`, `"inf"`, `"-inf"`, which a list
/// may also hold).
#[derive(Deserialize, Clone)]
#[serde(untagged)]
enum NumberOrList {
    Number(f64),
    List(#[serde(deserialize_with = "crate::pixel::nodata_field::array")] Vec<f64>),
    Word(String),
}

fn nodata_arg(v: Option<NumberOrList>) -> Result<Nodata, JsError> {
    Ok(match v {
        None => Nodata::Auto,
        Some(NumberOrList::Number(x)) => Nodata::Values(vec![x]),
        Some(NumberOrList::List(v)) => Nodata::Values(v),
        Some(NumberOrList::Word(s)) => Nodata::parse(&s).map_err(js_err)?,
    })
}

fn numbers(v: Option<NumberOrList>) -> Result<Vec<f64>, JsError> {
    match v {
        None => Ok(Vec::new()),
        Some(NumberOrList::Number(x)) => Ok(vec![x]),
        Some(NumberOrList::List(v)) => Ok(v),
        Some(NumberOrList::Word(s)) => {
            NodataValue::parse(&s).map(|x| vec![x]).map_err(|_| invalid(format!("expected a number or a list of numbers, got '{s}'")))
        }
    }
}

fn tuple2(v: Option<[f64; 2]>) -> Option<(f64, f64)> {
    v.map(|[a, b]| (a, b))
}

fn tuple4(v: Option<[f64; 4]>) -> Option<(f64, f64, f64, f64)> {
    v.map(|[a, b, c, d]| (a, b, c, d))
}

/// A file or a shared dataset, borrowed only for each metadata/window request.
pub(crate) enum WarpInput {
    File(Box<terrio::LazyRaster>),
    Shared(std::rc::Rc<std::cell::RefCell<Inner>>),
}

impl terrio::ops::warp::WarpSource for WarpInput {
    fn has_mask(&mut self) -> terrio::Result<bool> {
        match self {
            Self::File(reader) => Ok(reader.has_mask()),
            Self::Shared(inner) => {
                let inner = inner.try_borrow().map_err(|_| terrio::Error::InvalidArgument("raster is already in use".into()))?;
                match &*inner {
                    Inner::Raster(reader) => Ok(reader.has_mask()),
                    _ => Err(terrio::Error::InvalidArgument("expected a raster".into())),
                }
            }
        }
    }
    fn read_mask(&mut self, window: terrio::Window, overview: Option<usize>) -> terrio::Result<Option<Vec<u8>>> {
        match self {
            Self::File(reader) => reader.read_mask(window, overview),
            Self::Shared(inner) => {
                let mut inner = inner.try_borrow_mut().map_err(|_| terrio::Error::InvalidArgument("raster is already in use".into()))?;
                match &mut *inner {
                    Inner::Raster(reader) => reader.read_mask(window, overview),
                    _ => Err(terrio::Error::InvalidArgument("expected a raster".into())),
                }
            }
        }
    }
    fn with_dataset(&self, visit: &mut dyn FnMut(&terrio::RasterDataset)) -> terrio::Result<bool> {
        match self {
            Self::File(reader) => terrio::ops::warp::WarpSource::with_dataset(reader.as_ref(), visit),
            Self::Shared(inner) => {
                // Keep only an Arc to the loaded pixels while visiting. Progress callbacks
                // may inspect or reuse the source Dataset, so no RefCell borrow may span visit.
                let shared = {
                    let inner = inner.try_borrow().map_err(|_| terrio::Error::InvalidArgument("raster is already in use".into()))?;
                    match &*inner {
                        Inner::Raster(reader) => reader.shared_dataset(),
                        _ => return Err(terrio::Error::InvalidArgument("expected a raster".into())),
                    }
                };
                let Some(dataset) = shared else { return Ok(false) };
                visit(&dataset);
                Ok(true)
            }
        }
    }
    fn info(&mut self) -> terrio::Result<terrio::ops::warp::WarpSourceInfo> {
        match self {
            Self::File(r) => terrio::ops::warp::WarpSource::info(r.as_mut()),
            Self::Shared(inner) => {
                let mut inner = inner.try_borrow_mut().map_err(|_| terrio::Error::InvalidArgument("raster is already in use".into()))?;
                match &mut *inner {
                    Inner::Raster(r) => terrio::ops::warp::WarpSource::info(r),
                    _ => Err(terrio::Error::InvalidArgument("expected a raster".into())),
                }
            }
        }
    }
    fn overview_geo_transform(&mut self, overview: usize) -> Option<[f64; 6]> {
        match self {
            Self::File(r) => terrio::ops::warp::WarpSource::overview_geo_transform(r.as_mut(), overview),
            // A raster in use here is in use for the window reads that follow, which refuse it:
            // the warp fails rather than read the scaled level.
            Self::Shared(inner) => match &mut *inner.try_borrow_mut().ok()? {
                Inner::Raster(r) => terrio::ops::warp::WarpSource::overview_geo_transform(r, overview),
                _ => None,
            },
        }
    }
    fn read_window(&mut self, window: terrio::Window, options: &terrio::WindowOptions) -> terrio::Result<RasterDataset> {
        match self {
            Self::File(r) => r.read_window(window, options),
            Self::Shared(inner) => {
                let mut inner = inner.try_borrow_mut().map_err(|_| terrio::Error::InvalidArgument("raster is already in use".into()))?;
                match &mut *inner {
                    Inner::Raster(r) => r.read_window(window, options),
                    _ => Err(terrio::Error::InvalidArgument("expected a raster".into())),
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AlphaArg {
    Bool(bool),
    Band(usize),
    Text(String),
}

fn alpha_arg(v: Option<AlphaArg>) -> Result<AlphaBand, JsError> {
    match v {
        None => Ok(AlphaBand::Auto),
        Some(AlphaArg::Bool(b)) => Ok(if b { AlphaBand::Last } else { AlphaBand::None }),
        Some(AlphaArg::Band(0)) => Ok(AlphaBand::None),
        Some(AlphaArg::Band(b)) => Ok(AlphaBand::Band(b)),
        Some(AlphaArg::Text(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(AlphaBand::Auto),
            "none" => Ok(AlphaBand::None),
            "last" => Ok(AlphaBand::Last),
            _ => Err(invalid(format!("invalid alpha band option '{s}'; expected 'auto', 'none', 'last', boolean, or band index"))),
        },
    }
}

/// Options of [`warp`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct WarpArgs {
    allow_ballpark: Option<bool>,
    only_best: bool,
    kernel_version: Option<String>,
    grid_invariant: Option<bool>,
    periodic_longitude: Option<bool>,
    copy_metadata: Option<bool>,
    geoloc: bool,
    s_srs: Option<String>,
    t_srs: Option<String>,
    tr: Option<[f64; 2]>,
    te: Option<[f64; 4]>,
    te_srs: Option<String>,
    ts: Option<[usize; 2]>,
    tap: bool,
    resampling: Option<String>,
    overview: Option<OverviewArg>,
    src_nodata: Option<NumberOrList>,
    dst_nodata: Option<NumberOrList>,
    src_alpha: Option<AlphaArg>,
    dst_alpha: Option<AlphaArg>,
    ot: Option<String>,
    cutline_all_touched: bool,
    crop_to_cutline: bool,
    et: Option<f64>,
    wm: Option<f64>,
}

// Warp reports progress on the calling thread, even when the kernels use workers.
// Keep JS handles on that thread while the core holds a Send + Sync trampoline.
struct WarpProgress {
    function: js_sys::Function,
    thrown: Option<JsValue>,
}

thread_local! {
    static WARP_PROGRESS: RefCell<Vec<WarpProgress>> = const { RefCell::new(Vec::new()) };
}

struct WarpProgressScope;

impl WarpProgressScope {
    fn enter(function: js_sys::Function) -> Self {
        WARP_PROGRESS.with_borrow_mut(|stack| stack.push(WarpProgress { function, thrown: None }));
        Self
    }

    fn report(fraction: f64) -> bool {
        // A callback can run another warp. Release the borrow before calling JavaScript.
        let function = WARP_PROGRESS.with_borrow(|stack| stack.last().map(|frame| frame.function.clone()));
        let Some(function) = function else { return false };
        match function.call1(&JsValue::UNDEFINED, &JsValue::from_f64(fraction)) {
            Ok(value) => value.as_bool() != Some(false),
            Err(thrown) => {
                WARP_PROGRESS.with_borrow_mut(|stack| stack.last_mut().unwrap().thrown = Some(thrown));
                false
            }
        }
    }

    fn take_error(&self) -> Option<JsValue> {
        WARP_PROGRESS.with_borrow_mut(|stack| stack.last_mut().unwrap().thrown.take())
    }
}

impl Drop for WarpProgressScope {
    fn drop(&mut self) {
        WARP_PROGRESS.with_borrow_mut(Vec::pop);
    }
}

/// Reprojects, resamples, crops or mosaics rasters, as `terrio warp` (GDAL's `gdalwarp`).
///
/// `src`: a raster or an array of them. Options: `sSrs`, `tSrs`, `tr` (`[xres, yres]`), `te`
/// (`[minX, minY, maxX, maxY]`), `teSrs`, `ts` (`[width, height]`), `tap`, `resampling`
/// (`near`, `bilinear`, `cubic`, `cubicspline`, `lanczos`, `average`, `rms`, `mode`, `min`,
/// `max`, `med`, `q1`, `q3`, `sum`), `srcNodata` and `dstNodata` (a number, one per band, or
/// `"none"`), `srcAlpha` and `dstAlpha` (`"auto"`, `"none"`, `"last"`, boolean, or 1-based band
/// index), `ot`, `cutline` (polygons: a `Dataset`, bytes or GeoJSON), `cutlineAllTouched` (keep
/// every pixel the cutline touches, not only those whose centre it covers; with `cropToCutline`
/// and no explicit resolution, crop tolerance can omit barely touched neighbors), `cropToCutline`, `et`
/// (the approximate transformer's error in pixels, 0.125 by default), `copyMetadata` (`false` leaves
/// out the sources' metadata items, band descriptions and units) and `wm` (working memory in
/// bytes). `geoloc` requires array metadata; `geolocation: { x, y, pixelStep, lineStep,
/// pixelOffset, lineOffset, pixelCenter, xBand, yBand, srs }` supplies coordinate rasters for the first source.
///
/// `progress` is a synchronous callback used only during this call. It receives a
/// nondecreasing fraction in [0, 1] at the start, between output chunks or whole
/// sources, and before returning the result at 1. Return `false` to cancel with
/// an Error. A thrown value is propagated unchanged.
#[wasm_bindgen]
pub fn warp(src: JsValue, options: JsValue) -> Result<Dataset, JsValue> {
    let (rest, taken) = split_options(&options, &["cutline", "geolocation", "progress"])?;
    let progress = taken[2]
        .as_ref()
        .map(|value| value.dyn_ref::<js_sys::Function>().cloned().ok_or_else(|| invalid("progress must be a function")))
        .transpose()?;
    let a: WarpArgs = parse_options(&rest)?;
    if a.tap && a.tr.is_none() {
        return Err(invalid("tap needs tr").into());
    }
    let cutline = match &taken[0] {
        Some(c) => {
            let ds = terrio::VectorDataset::new(input_layers(c)?, VectorDriver::GeoJSON);
            Some(Cutline::from_vector(&ds).map_err(js_err)?)
        }
        None => None,
    };
    let mut o = WarpOptions {
        transform_options: terrio::crs::TransformOptions { allow_ballpark: a.allow_ballpark, only_best: a.only_best, ..Default::default() },
        kernel_version: terrio::ops::warp::KernelVersion::parse_or_configured(a.kernel_version.as_deref()).map_err(js_err)?,
        grid_invariant: a.grid_invariant.unwrap_or_else(|| WarpOptions::default().grid_invariant),
        periodic_longitude: a.periodic_longitude.unwrap_or_else(|| WarpOptions::default().periodic_longitude),
        copy_metadata: a.copy_metadata.unwrap_or(true),
        geoloc: a.geoloc,
        src_srs: srs(a.s_srs.as_deref())?,
        dst_srs: srs(a.t_srs.as_deref())?,
        resolution: tuple2(a.tr),
        extent: tuple4(a.te),
        extent_srs: srs(a.te_srs.as_deref())?,
        size: a.ts.map(|[w, h]| (w, h)),
        target_aligned_pixels: a.tap,
        resampling: Resampling::parse(a.resampling.as_deref().unwrap_or("near")).map_err(js_err)?,
        overview: overview_arg(a.overview)?,
        src_nodata: nodata_arg(a.src_nodata)?,
        dst_nodata: nodata_arg(a.dst_nodata)?,
        src_alpha: alpha_arg(a.src_alpha)?,
        dst_alpha: alpha_arg(a.dst_alpha)?,
        output_type: a.ot.as_deref().map(parse_data_type).transpose().map_err(js_err)?,
        cutline,
        cutline_all_touched: a.cutline_all_touched,
        crop_to_cutline: a.crop_to_cutline,
        error_threshold: a.et.unwrap_or(0.125),
        ..Default::default()
    };
    if let Some(wm) = a.wm {
        o.memory_limit = wm;
    }
    let items: Vec<JsValue> = if js_sys::Array::is_array(&src) { js_sys::Array::from(&src).iter().collect() } else { vec![src] };
    let mut sources = items
        .iter()
        .map(|v| {
            if let Some(inner) = Dataset::lookup(v) {
                return Ok(WarpInput::Shared(inner));
            }
            if let Some((bytes, name)) = file_bytes(v) {
                return terrio::memory::open_raster_lazy_bytes(bytes, &name).map(Box::new).map(WarpInput::File).map_err(js_err);
            }
            Err(invalid("expected a raster: a Dataset, a Uint8Array or { bytes, filename }"))
        })
        .collect::<Result<Vec<_>, JsError>>()?;
    if sources.is_empty() {
        return Err(invalid("no input rasters").into());
    }
    if let Some(g) = &taken[1] {
        let info = terrio::ops::warp::WarpSource::info(&mut sources[0]).map_err(js_err)?;
        let (params, arrays) = split_options(g, &["x", "y"])?;
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct GeoArgs {
            #[serde(default = "default_geo_srs")]
            srs: String,
            #[serde(default = "default_geo_band")]
            x_band: usize,
            #[serde(default = "default_geo_band")]
            y_band: usize,
            #[serde(default)]
            pixel_offset: f64,
            #[serde(default)]
            line_offset: f64,
            #[serde(default = "default_geo_step")]
            pixel_step: f64,
            #[serde(default = "default_geo_step")]
            line_step: f64,
            #[serde(default)]
            pixel_center: bool,
        }
        fn default_geo_srs() -> String {
            "EPSG:4326".into()
        }
        fn default_geo_band() -> usize {
            1
        }
        fn default_geo_step() -> f64 {
            1.0
        }
        let a: GeoArgs = parse_options(&params)?;
        let x = input_raster(arrays[0].as_ref().ok_or_else(|| invalid("geolocation needs x and y rasters"))?)?;
        let y = input_raster(arrays[1].as_ref().ok_or_else(|| invalid("geolocation needs x and y rasters"))?)?;
        let metadata = terrio::Geolocation {
            srs: a.srs,
            x_dataset: String::new(),
            y_dataset: String::new(),
            x_band: a.x_band,
            y_band: a.y_band,
            pixel_offset: a.pixel_offset,
            line_offset: a.line_offset,
            pixel_step: a.pixel_step,
            line_step: a.line_step,
            pixel_center: a.pixel_center,
        };
        o.geolocation = Some(
            terrio::ops::geolocation::GeolocationTransformer::new(&metadata, &x, &y, info.raster.raster.cols, info.raster.raster.rows)
                .map_err(js_err)?,
        );
    }
    let mut refs: Vec<&mut dyn terrio::ops::warp::WarpSource> =
        sources.iter_mut().map(|r| r as &mut dyn terrio::ops::warp::WarpSource).collect();
    let progress = progress.map(WarpProgressScope::enter);
    o.progress = progress.as_ref().map(|_| ProgressCallback::from(WarpProgressScope::report));
    let result = terrio::ops::warp::warp_sources(&mut refs, &o);
    if let Some(thrown) = progress.as_ref().and_then(WarpProgressScope::take_error) {
        return Err(thrown);
    }
    Ok(Dataset::from_raster(result.map_err(js_err)?))
}

/// An output size: pixels, or a percentage such as `"50%"`.
#[derive(Deserialize)]
#[serde(untagged)]
enum SizeArg {
    Pixels(usize),
    Text(String),
}

impl SizeArg {
    fn size(self) -> Result<Size, JsError> {
        match self {
            SizeArg::Pixels(n) => Ok(Size::Pixels(n)),
            SizeArg::Text(s) => Size::parse(&s).map_err(js_err),
        }
    }
}

/// The stored resolution an operation reads from (`-ovr`): `"AUTO"` (the default), `"AUTO-n"`,
/// `"NONE"` or a level from 0, as `readResampled` takes it.
fn overview_arg(v: Option<OverviewArg>) -> Result<terrio::ops::overview::OverviewSelection, JsError> {
    OverviewArg::selection(v.as_ref()).map_err(js_err)
}

/// `true`, or a list of 2 or 4 numbers.
#[derive(Deserialize)]
#[serde(untagged)]
enum ScaleArg {
    Flag(bool),
    Range(Vec<f64>),
}

/// Options of [`translate`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct TranslateArgs {
    bands: Option<Vec<usize>>,
    ot: Option<String>,
    srcwin: Option<[f64; 4]>,
    projwin: Option<[f64; 4]>,
    projwin_srs: Option<String>,
    outsize: Option<(SizeArg, SizeArg)>,
    tr: Option<[f64; 2]>,
    resampling: Option<String>,
    scale: Option<ScaleArg>,
    exponent: Option<f64>,
    a_nodata: Option<NumberOrList>,
    a_srs: Option<String>,
    a_ullr: Option<[f64; 4]>,
    overview: Option<OverviewArg>,
}

/// Subsets, resizes, rescales or converts a raster, as `terrio translate` (GDAL's
/// `gdal_translate`).
///
/// Options: `bands` (numbered from 1), `ot`, `srcwin` (`[colOff, rowOff, width, height]`),
/// `projwin` (`[ulx, uly, lrx, lry]`), `projwinSrs`, `outsize` (`[width, height]`, pixels or
/// percentages such as `"50%"`; 0 keeps the aspect ratio), `tr` (`[xres, yres]`, `xres` negative for a
/// raster mirrored east to west), `resampling`, `scale` (`true`,
/// `[srcMin, srcMax]` or `[srcMin, srcMax, dstMin, dstMax]`), `exponent`, `aNodata` (a number,
/// `"nan"`, `"inf"`, `"-inf"` or `"none"`), `aSrs`, `aUllr`, `overview` (the stored resolution to read, as `gdal_translate
/// -ovr`: `"AUTO"`, the default, `"AUTO-n"`, `"NONE"` or a level from 0). Inputs the lazy reader
/// opens (GeoTIFFs, JPEG 2000, GRIB, tile archives...) are read by window, for the output alone,
/// from that level where the reader exposes overviews; a TIFF it refuses is decoded whole, at
/// full resolution, as are the formats it decodes whole. A level or `"AUTO-n"` is refused, before
/// any whole decode, for bytes the lazy reader cannot open; on a raster without overviews it warns
/// and reads full resolution, as `gdal_translate` and `terrio translate` do.
#[wasm_bindgen]
pub fn translate(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let a: TranslateArgs = parse_options(&options)?;
    let out_size = a.outsize.map(|(w, h)| Ok::<_, JsError>((w.size()?, h.size()?))).transpose()?;
    let scale = match a.scale {
        None => None,
        Some(ScaleArg::Flag(b)) => b.then(Scale::default),
        Some(ScaleArg::Range(v)) => match v[..] {
            [a, b] => Some(Scale { src: Some((a, b)), dst: None }),
            [a, b, c, d] => Some(Scale { src: Some((a, b)), dst: Some((c, d)) }),
            _ => return Err(invalid("scale is true or a list of 2 or 4 numbers")),
        },
    };
    let assign_nodata = match a.a_nodata {
        None => None,
        Some(NumberOrList::Number(x)) => Some(Some(x)),
        Some(NumberOrList::Word(s)) => {
            Some(NodataValue::parse_or_none(&s).map_err(|_| invalid("aNodata is a number, 'nan', 'inf', '-inf' or 'none'"))?)
        }
        Some(_) => return Err(invalid("aNodata is a number, 'nan', 'inf', '-inf' or 'none'")),
    };
    let o = TranslateOptions {
        bands: a.bands.unwrap_or_default(),
        output_type: a.ot.as_deref().map(parse_data_type).transpose().map_err(js_err)?,
        src_win: tuple4(a.srcwin),
        proj_win: tuple4(a.projwin),
        proj_win_srs: srs(a.projwin_srs.as_deref())?,
        out_size,
        resolution: tuple2(a.tr),
        resampling: a.resampling.as_deref().map(Resampling::parse).transpose().map_err(js_err)?,
        scale,
        exponent: a.exponent,
        assign_nodata,
        assign_srs: srs(a.a_srs.as_deref())?,
        assign_ullr: tuple4(a.a_ullr),
    };
    let overview = overview_arg(a.overview)?;
    // As Python's `translate` and `terrio translate`: a TIFF the lazy reader cannot read is
    // decoded whole, as before, and translated at full resolution.
    if Dataset::lookup(&src).is_none()
        && let Some((bytes, name)) = file_bytes(&src)
    {
        let out = terrio::ops::translate::translate_bytes(bytes, &name, &o, overview);
        return Ok(Dataset::from_raster(out.map_err(js_err)?));
    }
    let mut src = input_lazy_raster(&src)?;
    Ok(Dataset::from_raster(terrio::ops::translate::translate_lazy(&mut src, &o, overview).map_err(js_err)?))
}

/// Options of [`rasterize`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct RasterizeArgs {
    layers: Option<Vec<String>>,
    sql: Option<String>,
    burn: Option<NumberOrList>,
    attribute: Option<String>,
    r#where: Option<String>,
    tr: Option<[f64; 2]>,
    ts: Option<[usize; 2]>,
    te: Option<[f64; 4]>,
    tap: bool,
    ot: Option<String>,
    init: Option<NumberOrList>,
    #[serde(deserialize_with = "crate::pixel::nodata_field::option")]
    nodata: Option<f64>,
    all_touched: bool,
    add: bool,
    a_srs: Option<String>,
}

/// Burns vector geometries into a raster, as `terrio rasterize` (GDAL's `gdal_rasterize`).
///
/// `src`: vector data (a `Dataset`, bytes or GeoJSON). Options: `burn` (a value, or one per
/// band) or `attribute`, `layers`, `sql`, `where`, `tr`, `ts`, `te`, `tap`, `like` (a raster
/// whose grid to use), `ot`, `init`, `nodata`, `allTouched`, `add`, `aSrs`.
/// `background` copies a raster's pixels and metadata, then edits all bands. Separate validity
/// masks are not copied; nodata masks follow the edited values.
/// With `add`, covered nodata samples also receive offsets: -9999 plus -2.5 becomes -10001.5
/// and is marked valid. NaN remains NaN. Check voids before adding offsets.
/// Burn and add values use stored sample units. Band scale/offset are retained, not applied.
/// With `add`, signed values raise or lower elevations. Cannot be combined with grid, size,
/// resolution, extent, alignment, type, initialization, nodata or CRS overrides.
/// Without `init`, uncovered pixels start at `nodata` when set, otherwise 0, for every format.
#[wasm_bindgen]
pub fn rasterize(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let (rest, taken) = split_options(&options, &["like", "background"])?;
    let a: RasterizeArgs = parse_options(&rest)?;
    let burn_values = numbers(a.burn)?;
    if burn_values.is_empty() && a.attribute.is_none() {
        return Err(invalid("give burn or attribute"));
    }
    let named = a.layers.is_some();
    let all = selected_input_layers(&src, a.layers.as_deref().unwrap_or_default())?;
    let to_burn = match &a.sql {
        Some(sql) => {
            let o = VectorTranslateOptions { sql: Some(sql.clone()), ..Default::default() };
            terrio::ops::vector_filter::translate(&all, &o).map_err(js_err)?
        }
        None if !named && all.len() != 1 => {
            let names: Vec<&str> = all.iter().map(|l| l.name.as_str()).collect();
            return Err(invalid(format!("the dataset has {} layers: choose with layers or sql ({})", all.len(), names.join(", "))));
        }
        None => all,
    };
    let grid = match &taken[0] {
        Some(l) => Some(Grid::like(&input_lazy_raster(l)?.header())),
        None => None,
    };
    let o = RasterizeOptions {
        burn_values,
        attribute: a.attribute,
        where_clause: a.r#where,
        resolution: tuple2(a.tr),
        size: a.ts.map(|[w, h]| (w, h)),
        extent: tuple4(a.te),
        target_aligned: a.tap,
        grid,
        data_type: a.ot.as_deref().map(parse_data_type).transpose().map_err(js_err)?,
        init: numbers(a.init)?,
        nodata: a.nodata,
        all_touched: a.all_touched,
        merge: if a.add { MergeAlg::Add } else { MergeAlg::Replace },
        assign_srs: srs(a.a_srs.as_deref())?,
    };
    let out = match &taken[1] {
        Some(raster) => terrio::ops::rasterize::rasterize_on(&input_raster(raster)?, &to_burn, &o),
        None => terrio::ops::rasterize::rasterize(&to_burn, &o),
    };
    Ok(Dataset::from_raster(out.map_err(js_err)?))
}

/// Options of [`polygonize`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct PolygonizeArgs {
    band: usize,
    field: String,
    layer_name: String,
    connectedness: u8,
    nomask: bool,
}

impl Default for PolygonizeArgs {
    fn default() -> Self {
        Self { band: 1, field: "DN".into(), layer_name: "polygonized".into(), connectedness: 4, nomask: false }
    }
}

/// Turns a raster band into polygons of connected pixels of the same value, as
/// `terrio polygonize` (GDAL's `gdal_polygonize`). Returns a vector `Dataset`.
///
/// Options: `band` (1), `field` (`"DN"`), `layerName` (`"polygonized"`), `connectedness` (4 or
/// 8), `nomask` (keep nodata pixels), `mask` (a raster: pixels where its first band is 0 are
/// left out).
#[wasm_bindgen]
pub fn polygonize(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let (rest, taken) = split_options(&options, &["mask"])?;
    let a: PolygonizeArgs = parse_options(&rest)?;
    if a.band == 0 {
        return Err(invalid("bands are numbered from 1"));
    }
    if a.connectedness != 4 && a.connectedness != 8 {
        return Err(invalid("connectedness is 4 or 8"));
    }
    let mask = taken[0].as_ref().map(input_raster).transpose()?;
    let ds = input_raster(&src)?;
    let o = PolygonizeOptions {
        band: a.band - 1,
        field_name: a.field,
        layer_name: a.layer_name,
        connectedness8: a.connectedness == 8,
        ignore_nodata: a.nomask,
        mask,
    };
    let layer = terrio::ops::polygonize::polygonize(&ds, &o).map_err(js_err)?;
    Ok(Dataset::from_layers(vec![layer], VectorDriver::GeoJSON))
}

/// Options of [`dem`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct DemArgs {
    kernel_version: String,
    color_table: Option<String>,
    band: usize,
    z: f64,
    scale: Option<f64>,
    xscale: Option<f64>,
    yscale: Option<f64>,
    azimuth: Option<f64>,
    altitude: Option<f64>,
    combined: bool,
    multidirectional: bool,
    igor: bool,
    alg: Option<String>,
    percent: bool,
    trigonometric: bool,
    zero_for_flat: bool,
    compute_edges: bool,
    alpha: bool,
    exact_color_entry: bool,
    nearest_color_entry: bool,
}

impl Default for DemArgs {
    fn default() -> Self {
        Self {
            kernel_version: "3.12".into(),
            color_table: None,
            band: 1,
            z: 1.0,
            scale: None,
            xscale: None,
            yscale: None,
            azimuth: None,
            altitude: None,
            combined: false,
            multidirectional: false,
            igor: false,
            alg: None,
            percent: false,
            trigonometric: false,
            zero_for_flat: false,
            compute_edges: false,
            alpha: false,
            exact_color_entry: false,
            nearest_color_entry: false,
        }
    }
}

/// Computes a terrain product of a DEM, as `terrio dem` (GDAL's `gdaldem`).
///
/// `processing`: `hillshade`, `slope`, `aspect`, `color-relief`, `TRI`, `TPI` or `roughness`.
/// GDAL 3.13 hillshade uses CPU-specific SIMD rounding; results are not bit-portable across CPUs/architectures.
///
/// Options: `kernelVersion` (`3.12` by default; `3.13` for slope and standard hillshade), `band`, `z`, `scale`, `xscale`, `yscale`, `azimuth`, `altitude`, `combined`,
/// `multidirectional`, `igor`, `alg` (`Horn` or `ZevenbergenThorne`; `Riley` or `Wilson` for
/// TRI), `percent`, `trigonometric`, `zeroForFlat`, `computeEdges`, and for color relief
/// `colorTable` (the text of a color file: lines of `value R G B [A]`), `alpha`,
/// `exactColorEntry`, `nearestColorEntry`. An option set for a product that does not use it is an
/// error; its default value is accepted for every product.
#[wasm_bindgen]
pub fn dem(src: JsValue, processing: &str, options: JsValue) -> Result<Dataset, JsError> {
    let a: DemArgs = parse_options(&options)?;
    if [a.combined, a.multidirectional, a.igor].iter().filter(|b| **b).count() > 1 {
        return Err(invalid("combined, multidirectional and igor exclude each other"));
    }
    if a.multidirectional && a.azimuth.is_some() {
        return Err(invalid("multidirectional and azimuth exclude each other"));
    }
    if a.igor && a.altitude.is_some() {
        return Err(invalid("igor and altitude exclude each other"));
    }
    if a.exact_color_entry && a.nearest_color_entry {
        return Err(invalid("exactColorEntry and nearestColorEntry exclude each other"));
    }
    let color = processing.eq_ignore_ascii_case("color-relief");
    let product = if color { None } else { Some(DemProduct::parse(processing).map_err(js_err)?) };
    if color != a.color_table.is_some() {
        return Err(invalid("colorTable is needed by color-relief, and only by it"));
    }
    let kernel_version = terrio::ops::warp::KernelVersion::parse(&a.kernel_version).map_err(js_err)?;
    terrio::ops::dem::check_options_apply(
        product,
        &[
            ("z", a.z != 1.0),
            ("scale", a.scale.is_some()),
            ("xscale", a.xscale.is_some()),
            ("yscale", a.yscale.is_some()),
            ("azimuth", a.azimuth.is_some()),
            ("altitude", a.altitude.is_some()),
            ("combined", a.combined),
            ("multidirectional", a.multidirectional),
            ("igor", a.igor),
            ("percent", a.percent),
            ("trigonometric", a.trigonometric),
            ("zeroForFlat", a.zero_for_flat),
            ("computeEdges", a.compute_edges),
            ("alpha", a.alpha),
            ("exactColorEntry", a.exact_color_entry),
            ("nearestColorEntry", a.nearest_color_entry),
            ("kernelVersion", kernel_version != terrio::ops::warp::KernelVersion::Gdal312),
        ],
    )
    .map_err(js_err)?;
    let mut o = DemOptions {
        kernel_version,
        band: a.band,
        z: a.z,
        scale: a.scale,
        xscale: a.xscale,
        yscale: a.yscale,
        azimuth: a.azimuth.unwrap_or(315.0),
        altitude: a.altitude.unwrap_or(45.0),
        shading: if a.combined {
            Shading::Combined
        } else if a.multidirectional {
            Shading::MultiDirectional
        } else if a.igor {
            Shading::Igor
        } else {
            Shading::Standard
        },
        slope_percent: a.percent,
        trigonometric: a.trigonometric,
        zero_for_flat: a.zero_for_flat,
        compute_edges: a.compute_edges,
        alpha: a.alpha,
        color_selection: if a.exact_color_entry {
            ColorSelection::Exact
        } else if a.nearest_color_entry {
            ColorSelection::Nearest
        } else {
            ColorSelection::Interpolate
        },
        ..Default::default()
    };
    if let Some(alg) = &a.alg {
        match product {
            Some(DemProduct::Tri) => o.tri = TriAlg::parse(alg).map_err(js_err)?,
            Some(DemProduct::Hillshade | DemProduct::Slope | DemProduct::Aspect) => o.gradient = GradientAlg::parse(alg).map_err(js_err)?,
            _ => return Err(invalid("alg applies to hillshade, slope, aspect and TRI")),
        }
    }
    let ds = input_raster(&src)?;
    let out = match (product, a.color_table) {
        (Some(p), _) => terrio::ops::dem::dem(&ds, p, &o),
        (None, Some(text)) => ColorMap::parse(&text, &ds, a.band, None).and_then(|map| terrio::ops::dem::color_relief(&ds, &map, &o)),
        (None, None) => unreachable!("checked"),
    };
    Ok(Dataset::from_raster(out.map_err(js_err)?))
}

/// Options of [`calc`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct CalcArgs {
    bands: std::collections::HashMap<String, usize>,
    r#type: Option<String>,
    nodata: Option<NumberOrList>,
    hide_nodata: bool,
    extent: Option<String>,
    projwin: Option<[f64; 4]>,
    all_bands: Option<String>,
    projection_check: bool,
}

/// Evaluates band math over rasters, as `terrio calc` (GDAL's `gdal_calc.py`), with NumPy's
/// typing rules so that results match `gdal_calc.py`.
///
/// `expression`: an expression, or an array of them (one per output band), in NumPy syntax.
/// `inputs`: the rasters by the names the expressions use, `{ A: dem, B: other }`. Options:
/// `bands` (the band of each input, `{ A: 2 }`; 1 by default), `type`, `nodata` (a number,
/// `"nan"`, `"inf"`, `"-inf"` or `"none"`), `hideNodata`, `extent` (`ignore`, `fail`, `union`, `intersect`), `projwin`,
/// `allBands` (the input whose every band is processed), `projectionCheck`.
#[wasm_bindgen]
pub fn calc(expression: JsValue, inputs: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let exprs: Vec<String> = match expression.as_string() {
        Some(s) => vec![s],
        None if js_sys::Array::is_array(&expression) => js_sys::Array::from(&expression)
            .iter()
            .map(|e| e.as_string().ok_or_else(|| invalid("expressions are strings")))
            .collect::<Result<_, _>>()?,
        None => return Err(invalid("expression is a string or an array of strings")),
    };
    let a: CalcArgs = parse_options(&options)?;
    if !inputs.is_object() {
        return Err(invalid("inputs is an object of rasters by name, such as { A: dem }"));
    }
    let mut named: Vec<(String, RasterDataset)> = Vec::new();
    for entry in js_sys::Object::entries(&js_sys::Object::from(inputs)).iter() {
        let pair = js_sys::Array::from(&entry);
        let name = pair.get(0).as_string().unwrap_or_default();
        named.push((name, input_raster(&pair.get(1))?));
    }
    if named.is_empty() {
        return Err(invalid("no input rasters"));
    }
    for n in a.bands.keys() {
        if !named.iter().any(|(m, _)| m == n) {
            return Err(invalid(format!("a band is given for {n}, which is not an input")));
        }
    }
    let rank = |n: &str| -> usize {
        match n.as_bytes() {
            [c] if c.is_ascii_lowercase() => (c - b'a') as usize,
            [c] if c.is_ascii_uppercase() => 26 + (c - b'A') as usize,
            _ => 52,
        }
    };
    named.sort_by_key(|(n, _)| rank(n));
    let nodata = match a.nodata {
        None => CalcNodata::Default,
        Some(NumberOrList::Number(x)) => CalcNodata::Value(x),
        Some(NumberOrList::Word(s)) => {
            match NodataValue::parse_or_none(&s).map_err(|_| invalid("nodata is a number, 'nan', 'inf', '-inf' or 'none'"))? {
                Some(x) => CalcNodata::Value(x),
                None => CalcNodata::None,
            }
        }
        Some(_) => return Err(invalid("nodata is a number, 'nan', 'inf', '-inf' or 'none'")),
    };
    let o = CalcOptions {
        calc: exprs,
        output_type: a.r#type.as_deref().map(parse_data_type).transpose().map_err(js_err)?,
        nodata,
        hide_nodata: a.hide_nodata,
        extent: a.extent.as_deref().map(CalcExtent::parse).transpose().map_err(js_err)?.unwrap_or_default(),
        projwin: tuple4(a.projwin),
        all_bands: a.all_bands,
        projection_check: a.projection_check,
    };
    let inputs: Vec<CalcInput> =
        named.iter().map(|(n, ds)| CalcInput { name: n.clone(), ds, band: a.bands.get(n).copied().unwrap_or(1) }).collect();
    Ok(Dataset::from_raster(terrio::ops::calc::calc(&inputs, &o).map_err(js_err)?))
}

/// Options of [`mosaic`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct MosaicArgs {
    resolution: Option<String>,
    tr: Option<[f64; 2]>,
    te: Option<[f64; 4]>,
    tap: bool,
    separate: bool,
    bands: Option<Vec<usize>>,
    nodata: Option<NumberOrList>,
    src_nodata: Option<NumberOrList>,
    dst_nodata: Option<NumberOrList>,
    resampling: Option<String>,
    t_srs: Option<String>,
}

/// Mosaics rasters into one, as `terrio mosaic` (GDAL's `gdalbuildvrt` then `gdal_translate`).
///
/// `srcs`: an array of rasters. Options: `resolution` (`highest`, `lowest` or `average`), `tr`,
/// `te`, `tap`, `separate` (each source in its own band), `bands`, `nodata` (both `srcNodata`
/// and `dstNodata`), `srcNodata`, `dstNodata`, `resampling`, `tSrs`.
#[wasm_bindgen]
pub fn mosaic(srcs: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let a: MosaicArgs = parse_options(&options)?;
    let resolution = match a.tr {
        Some([x, y]) => ResolutionStrategy::User(x, y),
        None => ResolutionStrategy::parse(a.resolution.as_deref().unwrap_or("average")).map_err(js_err)?,
    };
    let nodata = a.nodata.map(|n| nodata_arg(Some(n))).transpose()?;
    let pick = |v: Option<NumberOrList>| -> Result<Nodata, JsError> {
        match (v, &nodata) {
            (Some(v), _) => nodata_arg(Some(v)),
            (None, Some(n)) => Ok(n.clone()),
            (None, None) => Ok(Nodata::Auto),
        }
    };
    let o = MosaicOptions {
        resolution,
        extent: tuple4(a.te),
        target_aligned_pixels: a.tap,
        separate: a.separate,
        bands: a.bands.unwrap_or_default(),
        src_nodata: pick(a.src_nodata)?,
        dst_nodata: pick(a.dst_nodata)?,
        resampling: Resampling::parse(a.resampling.as_deref().unwrap_or("near")).map_err(js_err)?,
        dst_srs: srs(a.t_srs.as_deref())?,
    };
    let inputs = input_rasters(&srcs)?;
    // Sources are told apart by name.
    let sources: Vec<MosaicSource> = inputs.iter().enumerate().map(|(i, ds)| MosaicSource { path: format!("<source {i}>"), ds }).collect();
    Ok(Dataset::from_raster(terrio::ops::mosaic::mosaic(&sources, &o).map_err(js_err)?))
}

/// Target values: a list of integers or a `"1,2,3"` string.
#[derive(Deserialize)]
#[serde(untagged)]
enum ValuesArg {
    List(Vec<i32>),
    Text(String),
}

/// Options of [`proximity`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct ProximityArgs {
    band: usize,
    values: Option<ValuesArg>,
    distunits: String,
    maxdist: Option<f64>,
    #[serde(deserialize_with = "crate::pixel::nodata_field::option")]
    nodata: Option<f64>,
    use_input_nodata: bool,
    fixed_buf_val: Option<f64>,
    ot: String,
}

impl Default for ProximityArgs {
    fn default() -> Self {
        Self {
            band: 1,
            values: None,
            distunits: "PIXEL".into(),
            maxdist: None,
            nodata: None,
            use_input_nodata: false,
            fixed_buf_val: None,
            ot: "Float32".into(),
        }
    }
}

/// The distance from every pixel to the nearest target pixel, as `terrio proximity` (GDAL's
/// `gdal_proximity.py`).
///
/// Options: `band`, `values` (the target values; every non-zero pixel by default), `distunits`
/// (`PIXEL` or `GEO`), `maxdist`, `nodata`, `useInputNodata`, `fixedBufVal`, `ot` (`Float32`).
#[wasm_bindgen]
pub fn proximity(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let a: ProximityArgs = parse_options(&options)?;
    let values = match a.values {
        None => Vec::new(),
        Some(ValuesArg::List(v)) => v,
        Some(ValuesArg::Text(s)) => parse_values(&s),
    };
    let geo_units = match a.distunits.to_ascii_uppercase().as_str() {
        "PIXEL" => false,
        "GEO" => true,
        _ => return Err(invalid(format!("unrecognized distunits '{}' (PIXEL, GEO)", a.distunits))),
    };
    let o = ProximityOptions {
        band: a.band,
        values,
        geo_units,
        max_distance: a.maxdist,
        nodata: a.nodata,
        use_input_nodata: a.use_input_nodata,
        fixed_value: a.fixed_buf_val,
        output_type: parse_data_type(&a.ot).map_err(js_err)?,
    };
    let ds = input_raster(&src)?;
    Ok(Dataset::from_raster(terrio::ops::proximity::proximity(&ds, &o).map_err(js_err)?))
}

/// Options of [`sieve`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SieveArgs {
    band: usize,
    threshold: usize,
    connectedness: u8,
}

impl Default for SieveArgs {
    fn default() -> Self {
        Self { band: 1, threshold: 2, connectedness: 4 }
    }
}

/// Merges raster areas smaller than a threshold into their largest neighbour, as
/// `terrio sieve` (GDAL's `gdal_sieve.py`).
///
/// Options: `band`, `threshold` (2), `connectedness` (4 or 8), `mask` (`"default"`: the band's
/// nodata pixels are left out; `"none"`; or a raster whose band 1 is 0 where pixels are left
/// out).
#[wasm_bindgen]
pub fn sieve(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let (rest, taken) = split_options(&options, &["mask"])?;
    let a: SieveArgs = parse_options(&rest)?;
    if a.connectedness != 4 && a.connectedness != 8 {
        return Err(invalid("connectedness is 4 or 8"));
    }
    let word = taken[0].as_ref().and_then(|m| m.as_string()).map(|s| s.to_ascii_lowercase());
    let mask_ds = match (&taken[0], word.as_deref()) {
        (Some(_), Some("default" | "none")) | (None, _) => None,
        (Some(_), Some(w)) => return Err(invalid(format!("mask is 'default', 'none' or a raster, not '{w}'"))),
        (Some(m), None) => Some(input_raster(m)?),
    };
    let mask = match (&mask_ds, word.as_deref()) {
        (Some(m), _) => SieveMask::Raster(m),
        (None, Some("none")) => SieveMask::None,
        _ => SieveMask::Default,
    };
    let ds = input_raster(&src)?;
    let o = SieveOptions { band: a.band, threshold: a.threshold, eight_connected: a.connectedness == 8, mask };
    Ok(Dataset::from_raster(terrio::ops::sieve::sieve(&ds, &o).map_err(js_err)?))
}

/// Options of [`sql`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SqlArgs {
    /// Convert the result's geometries, as `ogr2ogr -sql ... -nlt`: `NONE` drops them.
    nlt: Option<String>,
}

/// Runs the documented read-only OGR SQL subset on vector inputs, returning a Dataset.
/// Attribute expressions and LEFT JOIN retain primary geometry, as GDAL's OGR SQL does; DISTINCT,
/// GROUP BY and summaries discard it. Options: `nlt` converts the result's geometries as
/// `ogr2ogr -sql ... -nlt` does (`"NONE"` drops them, `"PROMOTE_TO_MULTI"`, `"POINT"`...).
/// Supports the spatial-function subset in docs/sql.md; explicit geometry expressions replace primary geometry.
#[wasm_bindgen]
pub fn sql(src: JsValue, query: &str, options: Option<JsValue>) -> Result<Dataset, JsError> {
    let a: SqlArgs = parse_options(&options.unwrap_or(JsValue::UNDEFINED))?;
    let geometry_type = a.nlt.as_deref().map(terrio::ops::vector_filter::GeometryConversion::parse).transpose().map_err(js_err)?;
    let layers = input_layers(&src)?;
    let result = terrio::ops::sql::query_with(&layers, query, geometry_type).map_err(js_err)?;
    Ok(Dataset::from_layers(vec![result], VectorDriver::GeoJSON))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct ViewshedArgs {
    band: usize,
    oz: f64,
    tz: f64,
    md: f64,
    cc: Option<f64>,
    om: String,
    ov: u8,
    os: usize,
}
impl Default for ViewshedArgs {
    fn default() -> Self {
        Self { band: 1, oz: 2.0, tz: 0.0, md: 0.0, cc: None, om: "NORMAL".into(), ov: 0, os: 10 }
    }
}

/// Single-observer visibility or minimum visible height on a projected DEM.
/// `ox`, `oy` are coordinates in the DEM CRS. Options: `band`, `oz` (observer height),
/// `tz` (target height), `md` (maximum distance, 0 unlimited), `cc` (curvature coefficient,
/// 1 minus refraction), `om` (NORMAL/DEM/GROUND/ACCUM), `os` (ACCUM observer spacing in pixels, default 10), `ov` (out-of-range value).
/// Numeric nodata is treated as elevation, as in GDAL; nonfinite elevations are rejected.
#[wasm_bindgen]
pub fn viewshed(src: JsValue, ox: f64, oy: f64, options: JsValue) -> Result<Dataset, JsError> {
    use terrio::ops::viewshed::{ViewshedMode, ViewshedOptions};
    let a: ViewshedArgs = parse_options(&options)?;
    let o = ViewshedOptions {
        band: a.band,
        observer_x: ox,
        observer_y: oy,
        observer_height: a.oz,
        target_height: a.tz,
        max_distance: a.md,
        curvature_coefficient: a.cc,
        mode: ViewshedMode::parse(&a.om).map_err(js_err)?,
        out_of_range: a.ov,
        observer_spacing: a.os,
    };
    let ds = input_raster(&src)?;
    Ok(Dataset::from_raster(terrio::ops::viewshed::viewshed(&ds, &o).map_err(js_err)?))
}

/// Options of [`fill_nodata`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct FillNodataArgs {
    band: usize,
    max_distance: f64,
    interpolation: String,
    smoothing_iterations: usize,
}

impl Default for FillNodataArgs {
    fn default() -> Self {
        Self { band: 1, max_distance: 100.0, interpolation: "inv_dist".into(), smoothing_iterations: 0 }
    }
}

/// Fills holes using GDAL's four-quadrant interpolation, returning a single-band raster.
/// Options: `band`, `mask` (a raster with zero at holes), `maxDistance` (pixels,
/// 100 by default, 0 for unlimited), `interpolation` (`inv_dist` or `nearest`),
/// `smoothingIterations`. Without a mask, uses the source's mask or nodata.
#[wasm_bindgen(js_name = fillNodata)]
pub fn fill_nodata(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    use terrio::ops::fill_nodata::{FillNodataOptions, Interpolation};
    let (rest, taken) = split_options(&options, &["mask"])?;
    let a: FillNodataArgs = parse_options(&rest)?;
    let interpolation = Interpolation::parse(&a.interpolation).map_err(js_err)?;
    let (ds, bytes) = raster_and_validity(&src, taken[0].as_ref())?;
    let o = FillNodataOptions {
        band: a.band,
        mask: bytes.as_deref(),
        max_distance: a.max_distance,
        interpolation,
        smoothing_iterations: a.smoothing_iterations,
    };
    Ok(Dataset::from_raster(terrio::ops::fill_nodata::fill_nodata(&ds, &o).map_err(js_err)?))
}

/// Reads a raster, and which of its pixels are valid (not zero): from band 1 of `mask`, or else from
/// its own mask, if any.
fn raster_and_validity(src: &JsValue, mask: Option<&JsValue>) -> Result<(RasterDataset, Option<Vec<u8>>), JsError> {
    let read = |r: &mut terrio::LazyRaster| -> Result<(RasterDataset, Option<Vec<u8>>), JsError> {
        let window = terrio::Window::new(0, 0, r.width(), r.height());
        let own = if mask.is_none() { r.read_mask(window, None).map_err(js_err)? } else { None };
        Ok((r.read().map_err(js_err)?, own))
    };
    let (ds, own) = if let Some(inner) = Dataset::lookup(src) {
        let mut inner = inner.borrow_mut();
        match &mut *inner {
            Inner::Raster(r) => read(r)?,
            Inner::Vector(..) => return Err(invalid("expected a raster, got a vector dataset")),
        }
    } else if let Some((bytes, name)) = file_bytes(src) {
        read(&mut terrio::memory::open_raster_lazy_bytes(bytes, &name).map_err(js_err)?)?
    } else {
        return Err(invalid("expected a raster: a Dataset, a Uint8Array or { bytes, filename }"));
    };
    let mask = mask.map(input_raster).transpose()?;
    let bytes = mask.as_ref().map(|m| terrio::ops::fill_nodata::raster_mask(m, ds.raster.cols, ds.raster.rows)).transpose();
    Ok((ds, bytes.map_err(js_err)?.or(own)))
}

/// Options of [`interpolate_na`].
#[cfg(feature = "vector-ops")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct InterpolateNaArgs {
    band: usize,
    method: String,
    nan_missing: bool,
}

#[cfg(feature = "vector-ops")]
impl Default for InterpolateNaArgs {
    fn default() -> Self {
        Self { band: 1, method: "nearest".into(), nan_missing: false }
    }
}

/// Fills the missing pixels of a band from all its valid ones, returning a single-band raster.
/// Options: `band`, `mask` (a raster with zero at the pixels to fill), `method` (`nearest`, the
/// default, `linear` or `cubic`; the last two return Float64, and leave nodata outside the convex
/// hull of the valid pixels), `nanMissing` (also fill the NaN pixels, whatever the mask and the
/// nodata value say). Without a mask, uses the source's mask or nodata.
#[wasm_bindgen(js_name = interpolateNa)]
pub fn interpolate_na(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    #[cfg(feature = "vector-ops")]
    {
        use terrio::ops::interpolate_na::{InterpolateNaMethod, InterpolateNaOptions};
        let (rest, taken) = split_options(&options, &["mask"])?;
        let a: InterpolateNaArgs = parse_options(&rest)?;
        let method = InterpolateNaMethod::parse(&a.method).map_err(js_err)?;
        let (ds, bytes) = raster_and_validity(&src, taken[0].as_ref())?;
        let o = InterpolateNaOptions { band: a.band, mask: bytes.as_deref(), method, nan_missing: a.nan_missing };
        Ok(Dataset::from_raster(terrio::ops::interpolate_na::interpolate_na(&ds, &o).map_err(js_err)?))
    }
    #[cfg(not(feature = "vector-ops"))]
    {
        let _ = (src, options);
        Err(js_err(crate::not_built("vector-ops")))
    }
}

/// Opens a lazy indexed raster mosaic from a vector index and named source rasters in memory.
/// `sources` maps the index's location values to Dataset/bytes inputs. Options: locationField,
/// sortField, sortDescending, tr, te, srs, bands, ot, nodata, alphaBand, cacheSize, resampling.
#[wasm_bindgen(js_name = openCatalog)]
pub fn open_catalog(index: JsValue, sources: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
    struct Args {
        location_field: Option<String>,
        sort_field: Option<String>,
        sort_descending: Option<bool>,
        tr: Option<[f64; 2]>,
        te: Option<[f64; 4]>,
        srs: Option<String>,
        bands: Option<usize>,
        ot: Option<String>,
        #[serde(deserialize_with = "crate::pixel::nodata_field::option")]
        nodata: Option<f64>,
        alpha_band: Option<usize>,
        cache_size: Option<usize>,
        resampling: Option<String>,
    }
    let a: Args = parse_options(&options)?;
    let mut layers = input_layers(&index)?;
    if layers.len() != 1 {
        return Err(invalid("an in-memory catalog needs one index layer"));
    }
    if !sources.is_object() || js_sys::Array::is_array(&sources) {
        return Err(invalid("catalog sources must be an object mapping location strings to rasters"));
    }
    let mut rasters = std::collections::HashMap::new();
    for name in js_sys::Object::keys(&js_sys::Object::from(sources.clone())).iter() {
        let value = js_sys::Reflect::get(&sources, &name).map_err(|_| invalid("cannot read catalog source"))?;
        let input = if let Some(inner) = Dataset::lookup(&value) {
            match &mut *inner.borrow_mut() {
                Inner::Raster(reader) => terrio::catalog::CatalogInput::raster(reader.shared()),
                Inner::Vector(..) => return Err(invalid("expected a raster, got a vector dataset")),
            }
        } else if let Some((bytes, name)) = file_bytes(&value) {
            terrio::catalog::CatalogInput::bytes(bytes, name)
        } else {
            return Err(invalid("expected a raster: a Dataset, a Uint8Array or { bytes, filename }"));
        };
        rasters.insert(name.as_string().ok_or_else(|| invalid("source name must be a string"))?, input);
    }
    let options = terrio::catalog::CatalogOptions {
        location_field: a.location_field,
        sort_field: a.sort_field,
        sort_descending: a.sort_descending,
        resolution: tuple2(a.tr),
        extent: tuple4(a.te),
        srs: srs(a.srs.as_deref())?,
        bands: a.bands,
        data_type: a.ot.as_deref().map(parse_data_type).transpose().map_err(js_err)?,
        nodata: a.nodata,
        alpha_band: a.alpha_band,
        cache_size: a.cache_size,
        resampling: a.resampling.as_deref().map(Resampling::parse).transpose().map_err(js_err)?,
        ..Default::default()
    };
    Ok(Dataset::from_lazy(terrio::catalog::RasterCatalog::from_sources(layers.remove(0), rasters, options).map_err(js_err)?.into_lazy()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct PansharpenArgs {
    weights: Vec<f64>,
    bands: Vec<usize>,
    pan_band: usize,
    resampling: String,
    bitdepth: Option<u8>,
    nodata: Option<serde_json::Value>,
    spat_adjust: String,
    ot: Option<String>,
}
impl Default for PansharpenArgs {
    fn default() -> Self {
        Self {
            weights: vec![],
            bands: vec![],
            pan_band: 1,
            resampling: "cubic".into(),
            bitdepth: None,
            nodata: None,
            spat_adjust: "union".into(),
            ot: None,
        }
    }
}

/// Weighted Brovey pansharpening. `spectral` is a raster/bytes or an array of them;
/// all bands contribute intensity. Options: `weights`, output `bands` (from 1),
/// `panBand`, `resampling` (default cubic), `bitdepth`, `nodata` (a number or "none"; pansharpening refuses non-finite values),
/// `spatAdjust` (union/intersection/none), `ot` (output type).
#[wasm_bindgen]
pub fn pansharpen(pan: JsValue, spectral: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    use terrio::ops::pansharpen::SpectralBand;
    let o = pansharpen_options(options)?;
    let pan = input_raster(&pan)?;
    let datasets = input_rasters(&spectral)?;
    let inputs =
        datasets.iter().flat_map(|ds| (1..=ds.raster.bands).map(move |band| SpectralBand { dataset: ds, band })).collect::<Vec<_>>();
    Ok(Dataset::from_raster(terrio::ops::pansharpen::pansharpen(&pan, &inputs, &o).map_err(js_err)?))
}

fn pansharpen_options(options: JsValue) -> Result<terrio::ops::pansharpen::PansharpenOptions, JsError> {
    use terrio::ops::pansharpen::{PansharpenExtent, PansharpenNodata, PansharpenOptions};
    let a: PansharpenArgs = parse_options(&options)?;
    let nodata = match a.nodata {
        None | Some(serde_json::Value::Null) => PansharpenNodata::Auto,
        Some(serde_json::Value::Number(n)) => PansharpenNodata::Value(n.as_f64().ok_or_else(|| invalid("nodata must be a finite number"))?),
        Some(serde_json::Value::String(s)) => {
            match NodataValue::parse_or_none(&s).map_err(|_| invalid("nodata must be a number, 'nan', 'inf', '-inf' or 'none'"))? {
                Some(x) => PansharpenNodata::Value(x),
                None => PansharpenNodata::None,
            }
        }
        _ => return Err(invalid("nodata must be a number, 'nan', 'inf', '-inf' or 'none'")),
    };
    Ok(PansharpenOptions {
        pan_band: a.pan_band,
        weights: a.weights,
        output_bands: a.bands,
        resampling: Resampling::parse(&a.resampling).map_err(js_err)?,
        bit_depth: a.bitdepth,
        nodata,
        extent: PansharpenExtent::parse(&a.spat_adjust).map_err(js_err)?,
        output_type: a.ot.as_deref().map(parse_data_type).transpose().map_err(js_err)?,
    })
}

/// Create GDAL pansharpened VRT XML from named uploaded sources without decoding pixels.
/// Pass the returned XML and the same source byte map to `openVrt` for lazy window reads.
#[wasm_bindgen(js_name = pansharpenVrt)]
pub fn pansharpen_vrt(pan: &str, spectral: Vec<String>, sources: JsValue, options: JsValue) -> Result<String, JsError> {
    let o = pansharpen_options(options)?;
    let header = |name: &str| -> Result<terrio::RasterDataset, JsError> {
        let bytes = js_sys::Reflect::get(&sources, &JsValue::from_str(name))
            .map_err(|_| invalid("cannot read source map"))?
            .dyn_into::<js_sys::Uint8Array>()
            .map_err(|_| invalid("sources must map names to Uint8Array bytes"))?;
        Ok(terrio::memory::open_raster_lazy_bytes(bytes.to_vec(), name).map_err(js_err)?.header())
    };
    let pan_header = header(pan)?;
    let headers = spectral.iter().map(|name| header(name)).collect::<Result<Vec<_>, _>>()?;
    let inputs = spectral
        .iter()
        .zip(&headers)
        .flat_map(|(name, header)| (1..=header.raster.bands).map(move |band| (name.as_str(), header, band)))
        .collect::<Vec<_>>();
    Ok(terrio::ops::pansharpen::vrt::PansharpenVrt::from_rasters(pan, &pan_header, &inputs, &o).map_err(js_err)?.to_xml())
}

/// Applies a per-feature geometry operation to every layer of vector input.
fn vector_geom_op(src: &JsValue, op: terrio::ops::vector_geom::GeometryOp) -> Result<Dataset, JsError> {
    let layers = input_layers(src)?;
    let out = layers.iter().map(|l| terrio::ops::vector_geom::apply(l, &op)).collect::<terrio::Result<Vec<_>>>().map_err(js_err)?;
    Ok(Dataset::from_layers(out, VectorDriver::GeoJSON))
}

/// Options of [`simplify`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SimplifyArgs {
    method: Option<String>,
    collapse: Option<String>,
}

/// Options of [`simplify_wkb`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SimplifyWkbArgs {
    collapse: Option<String>,
}

/// Simplification of every geometry, with a tolerance in CRS units: topology-preserving by
/// default (JTS's TopologyPreservingSimplifier, as `gdal vector simplify`). Options: `method`,
/// `"preserve-topology"` or `"douglas-peucker"` (JTS's DouglasPeuckerSimplifier without its
/// repair step: faster, but rings may self-intersect at large tolerances), and with
/// Douglas-Peucker `collapse`, `"keep"` (default: rings left with fewer than four points keep
/// their vertices) or `"drop"` (as JTS). Z is kept, M dropped.
#[wasm_bindgen]
pub fn simplify(src: JsValue, tolerance: f64, options: Option<JsValue>) -> Result<Dataset, JsError> {
    let a: SimplifyArgs = parse_options(&options.unwrap_or(JsValue::UNDEFINED))?;
    let op = terrio::ops::vector_geom::GeometryOp::simplify(
        tolerance,
        a.method.as_deref().unwrap_or("preserve-topology"),
        a.collapse.as_deref().unwrap_or("keep"),
    )
    .map_err(js_err)?;
    vector_geom_op(&src, op)
}

/// Douglas-Peucker simplification of WKB geometries (an array of `Uint8Array`s, `null` for a
/// null geometry), as Python's `terrio.simplify_wkb`: directly on the WKB, keeping each
/// geometry's byte order, type code, Z and M. Options: `collapse`, as [`simplify`]'s. Returns an
/// array of the same length.
#[wasm_bindgen(js_name = simplifyWkb)]
pub fn simplify_wkb(geometries: js_sys::Array, tolerance: f64, options: Option<JsValue>) -> Result<js_sys::Array, JsError> {
    let a: SimplifyWkbArgs = parse_options(&options.unwrap_or(JsValue::UNDEFINED))?;
    let o =
        terrio::ops::simplify_dp::SimplifyOptions { tolerance, collapse: a.collapse.as_deref().unwrap_or("keep").parse().map_err(js_err)? };
    let items = geometries
        .iter()
        .enumerate()
        .map(|(i, v)| {
            if v.is_null() || v.is_undefined() {
                return Ok(None);
            }
            v.dyn_ref::<js_sys::Uint8Array>()
                .map(|a| Some(a.to_vec()))
                .ok_or_else(|| invalid(format!("geometry {i}: expected a Uint8Array of WKB or null")))
        })
        .collect::<Result<Vec<_>, JsError>>()?;
    let (out, _) = terrio::ops::simplify_dp::simplify_wkb_many(&items, &o).map_err(js_err)?;
    Ok(out.into_iter().map(|g| g.map_or(JsValue::NULL, |b| js_sys::Uint8Array::from(&b[..]).into())).collect())
}

/// Adds vertices so that no segment is longer than `maxLength` (CRS units), as `gdal vector
/// segmentize`.
#[wasm_bindgen]
pub fn segmentize(src: JsValue, max_length: f64) -> Result<Dataset, JsError> {
    vector_geom_op(&src, terrio::ops::vector_geom::GeometryOp::Segmentize { max_length })
}

/// The convex hull of every geometry, as `gdal vector convex-hull`.
#[wasm_bindgen(js_name = convexHull)]
pub fn convex_hull(src: JsValue) -> Result<Dataset, JsError> {
    vector_geom_op(&src, terrio::ops::vector_geom::GeometryOp::ConvexHull)
}

/// Options of [`concave_hull`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct ConcaveHullArgs {
    allow_holes: bool,
    tight: bool,
}

/// The concave hull of every geometry (of its polygons for polygonal input), as `gdal vector
/// concave-hull`. `ratio` goes from 0 (most concave) to 1 (convex hull). Options: `allowHoles`,
/// `tight`.
#[wasm_bindgen(js_name = concaveHull)]
pub fn concave_hull(src: JsValue, ratio: f64, options: JsValue) -> Result<Dataset, JsError> {
    let a: ConcaveHullArgs = parse_options(&options)?;
    let o = terrio::ops::vector_geom::ConcaveHullOptions { ratio, allow_holes: a.allow_holes, tight: a.tight };
    vector_geom_op(&src, terrio::ops::vector_geom::GeometryOp::ConcaveHull(o))
}

/// Swaps the X and Y coordinates of every geometry, as `gdal vector swap-xy`.
#[wasm_bindgen(js_name = swapXy)]
pub fn swap_xy(src: JsValue) -> Result<Dataset, JsError> {
    vector_geom_op(&src, terrio::ops::vector_geom::GeometryOp::SwapXy)
}

/// Options of [`set_geom_type`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SetGeomTypeArgs {
    geometry_type: Option<String>,
    multi: bool,
    single: bool,
    linear: bool,
    curve: bool,
    dim: Option<String>,
    layer_only: bool,
    feature_only: bool,
    skip: bool,
}

/// Changes geometry types and dimensions, as `gdal vector set-geom-type`. Options:
/// `geometryType` (`"MULTIPOLYGON"`, `"CURVEPOLYGON"`, `"POINTZ"`...), `multi`, `single`,
/// `linear`, `curve`, `dim` (`"XY"`, `"XYZ"`, `"XYM"`, `"XYZM"`), `layerOnly`, `featureOnly`,
/// `skip`.
#[wasm_bindgen(js_name = setGeomType)]
pub fn set_geom_type(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    use terrio::ops::vector_geom::{Dimension, GeometryOp, GeometryTypeSpec, SetGeomTypeOptions};
    let a: SetGeomTypeArgs = parse_options(&options)?;
    let o = SetGeomTypeOptions {
        geometry_type: a.geometry_type.as_deref().map(GeometryTypeSpec::parse).transpose().map_err(js_err)?,
        multi: a.multi,
        single: a.single,
        linear: a.linear,
        curve: a.curve,
        dim: a.dim.as_deref().map(Dimension::parse).transpose().map_err(js_err)?,
        layer_only: a.layer_only,
        feature_only: a.feature_only,
        skip: a.skip,
    };
    vector_geom_op(&src, GeometryOp::SetGeomType(o))
}

/// Options of [`combine`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct CombineArgs {
    group_by: Vec<String>,
    keep_nested: bool,
    add_extra_fields: String,
}

impl Default for CombineArgs {
    fn default() -> Self {
        Self { group_by: Vec::new(), keep_nested: false, add_extra_fields: "no".into() }
    }
}

/// Combines geometries into collections, one feature per group of field values, as `gdal
/// vector combine`. Options: `groupBy` (field names), `keepNested`, `addExtraFields` (`"no"`,
/// `"sometimes-identical"`, `"always-identical"`).
#[wasm_bindgen]
pub fn combine(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    use terrio::ops::vector_geom::{CombineOptions, ExtraFields};
    let a: CombineArgs = parse_options(&options)?;
    let o = CombineOptions {
        group_by: a.group_by,
        keep_nested: a.keep_nested,
        add_extra_fields: ExtraFields::parse(&a.add_extra_fields).map_err(js_err)?,
    };
    let layers = input_layers(&src)?;
    let out = layers.iter().map(|l| terrio::ops::vector_geom::combine(l, &o)).collect::<terrio::Result<Vec<_>>>().map_err(js_err)?;
    Ok(Dataset::from_layers(out, VectorDriver::GeoJSON))
}

/// Options of [`sort`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SortArgs {
    method: String,
}

impl Default for SortArgs {
    fn default() -> Self {
        Self { method: "hilbert".into() }
    }
}

/// Sorts features spatially, as `gdal vector sort`. Options: `method` (`"hilbert"`, the
/// default, or `"strtree"`). Null and empty geometries go last.
#[wasm_bindgen]
pub fn sort(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let a: SortArgs = parse_options(&options)?;
    let method = terrio::ops::vector_geom::SortMethod::parse(&a.method).map_err(js_err)?;
    let layers = input_layers(&src)?;
    let out = layers.iter().map(|l| terrio::ops::vector_geom::sort(l, method)).collect();
    Ok(Dataset::from_layers(out, VectorDriver::GeoJSON))
}

/// Options of [`neighbors`].
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct NeighborsArgs {
    band: Option<usize>,
    kernel: OneOrMany,
    method: OneOrMany,
    size: Option<usize>,
    ot: Option<String>,
}

/// A string or an array of strings.
#[derive(Deserialize, Default)]
#[serde(untagged)]
enum OneOrMany {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

/// Focal statistics and convolution kernels, as `terrio neighbors` (GDAL's
/// `gdal raster neighbors`).
///
/// Options: `kernel` (required: `"u"`, `"v"`, `"edge1"`, `"edge2"`, `"sharpen"`, `"gaussian"`,
/// `"unsharp-masking"`, `"equal"` or a matrix `"[[0,1,0],[1,1,1],[0,1,0]]"`, or an array of
/// them), `method` (`"sum"`, `"mean"`, `"min"`, `"max"`, `"stddev"`, `"median"`, `"mode"`, or
/// one per kernel), `size`, `band` (every band by default), `ot` (`"Float64"`) and `nodata` (a
/// number or `"none"`; the input band's by default).
#[wasm_bindgen]
pub fn neighbors(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    use terrio::ops::neighbors::{NeighborMethod, NeighborsNodata, NeighborsOptions};
    let (rest, taken) = split_options(&options, &["nodata"])?;
    let a: NeighborsArgs = parse_options(&rest)?;
    let nodata = match &taken[0] {
        None => NeighborsNodata::Source,
        Some(v) => match (v.as_string(), v.as_f64()) {
            (Some(s), _) => NeighborsNodata::parse(&s).map_err(js_err)?,
            (_, Some(x)) => NeighborsNodata::Value(x),
            _ => return Err(invalid("nodata is a number or 'none'")),
        },
    };
    let o = NeighborsOptions {
        band: a.band,
        kernels: a.kernel.into_vec(),
        methods: a.method.into_vec().iter().map(|m| NeighborMethod::parse(m)).collect::<terrio::Result<_>>().map_err(js_err)?,
        size: a.size,
        output_type: parse_data_type(a.ot.as_deref().unwrap_or("Float64")).map_err(js_err)?,
        nodata,
    };
    let ds = input_raster(&src)?;
    Ok(Dataset::from_raster(terrio::ops::neighbors::neighbors(&ds, &o).map_err(js_err)?))
}

/// Options of [`nearblack`] and [`clean_collar`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct CollarArgs {
    colors: OneOrMany,
    white: bool,
    color_threshold: i32,
    pixel_distance: i32,
    add_alpha: bool,
    add_mask: bool,
    algorithm: Option<String>,
}

impl Default for CollarArgs {
    fn default() -> Self {
        Self {
            colors: OneOrMany::None,
            white: false,
            color_threshold: 15,
            pixel_distance: 2,
            add_alpha: false,
            add_mask: false,
            algorithm: None,
        }
    }
}

fn collar(src: JsValue, options: JsValue, clean_collar: bool) -> Result<Dataset, JsError> {
    use terrio::ops::nearblack::CollarRequest;
    let a: CollarArgs = parse_options(&options)?;
    if a.add_mask {
        return Err(invalid("addMask is not supported in JavaScript, whose Datasets hold no mask: use addAlpha"));
    }
    let ds = input_raster(&src)?;
    let o = CollarRequest {
        colors: a.colors.into_vec(),
        white: a.white,
        near: a.color_threshold,
        max_non_black: a.pixel_distance,
        set_alpha: a.add_alpha,
        set_mask: false,
        algorithm: a.algorithm,
        clean_collar,
    }
    .resolve(&ds, false)
    .map_err(js_err)?;
    Ok(Dataset::from_raster(terrio::ops::nearblack::nearblack(&ds, &o).map_err(js_err)?.dataset))
}

/// Sets the nearly black (or white) borders of an image to exact black (or white), as
/// `terrio nearblack` (GDAL's `nearblack`, two scan passes by default).
///
/// Options: `colors` (`"black"`, `"white"` or `"r,g,b"` strings), `white`, `colorThreshold`
/// (15), `pixelDistance` (2), `addAlpha` and `algorithm` (`"twopasses"` or `"floodfill"`).
/// Masks (`addMask`) are not supported: Datasets hold none.
#[wasm_bindgen]
pub fn nearblack(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    collar(src, options, false)
}

/// Cleans the noisy collar of an image, as `terrio clean-collar` (GDAL's
/// `gdal raster clean-collar`): a flood fill from the edges by default, an input's last alpha
/// band kept updated. Options as [`nearblack`]'s.
#[wasm_bindgen(js_name = cleanCollar)]
pub fn clean_collar(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    collar(src, options, true)
}

/// Options of [`enhance`] and [`enhance_luts`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct EnhanceArgs {
    equalize: bool,
    config: Option<String>,
    src_scale: Option<[f64; 2]>,
    lut_bins: usize,
    ot: String,
}

impl Default for EnhanceArgs {
    fn default() -> Self {
        Self { equalize: false, config: None, src_scale: None, lut_bins: 256, ot: "Byte".into() }
    }
}

fn enhance_tables(ds: &RasterDataset, a: &EnhanceArgs) -> Result<Vec<terrio::ops::enhance::BandLut>, JsError> {
    use terrio::ops::enhance as e;
    match (a.equalize, &a.config, a.src_scale) {
        (true, None, None) => e::equalization_luts(ds, a.lut_bins).map_err(js_err),
        (false, Some(text), None) => e::parse_luts(text, ds.band_count(), a.lut_bins).map_err(js_err),
        (false, None, Some([lo, hi])) => e::linear_luts(ds.band_count(), lo, hi).map_err(js_err),
        _ => Err(invalid("give one of equalize, config (the LUT file's text) or srcScale")),
    }
}

/// Enhances the contrast of a raster with lookup tables, as `terrio enhance` (GDAL's
/// `gdalenhance`).
///
/// Options: `equalize` (histogram equalization), `config` (the text of a LUT file, as
/// `enhanceLuts` returns it), or `srcScale` (`[min, max]` stretched over the bins); `lutBins`
/// (256) and `ot` (`"Byte"`).
#[wasm_bindgen]
pub fn enhance(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    let a: EnhanceArgs = parse_options(&options)?;
    let ds = input_raster(&src)?;
    let tables = enhance_tables(&ds, &a)?;
    let o = terrio::ops::enhance::EnhanceOptions { bins: a.lut_bins, output_type: parse_data_type(&a.ot).map_err(js_err)? };
    Ok(Dataset::from_raster(terrio::ops::enhance::enhance(&ds, &tables, &o).map_err(js_err)?))
}

/// The histogram-equalization tables of a raster, as the text of a `gdalenhance -config` file.
/// Options: `lutBins` (256).
#[wasm_bindgen(js_name = enhanceLuts)]
pub fn enhance_luts(src: JsValue, options: JsValue) -> Result<String, JsError> {
    let mut a: EnhanceArgs = parse_options(&options)?;
    if a.config.is_some() {
        return Err(invalid("enhanceLuts only computes equalization tables; config is not accepted"));
    }
    a.equalize = true;
    let ds = input_raster(&src)?;
    Ok(terrio::ops::enhance::format_luts(&enhance_tables(&ds, &a)?))
}

#[cfg(feature = "vector-ops")]
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct CheckCoverageArgs {
    maximum_gap_width: f64,
    include_valid: bool,
}

/// Polygon coverage errors as MultiLineStrings, with CRS retained, empty attributes and new IDs.
/// Each polygon must individually be valid. Options: `maximumGapWidth` (input CRS
/// units; zero disables narrow gaps), `includeValid` (empty lines for valid features).
#[wasm_bindgen(js_name = checkCoverage)]
pub fn check_coverage(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    #[cfg(feature = "vector-ops")]
    {
        let args: CheckCoverageArgs = parse_options(&options)?;
        let options =
            terrio::ops::coverage::CoverageCheckOptions { maximum_gap_width: args.maximum_gap_width, include_valid: args.include_valid };
        let input = input_layers(&src)?;
        let layers = terrio::ops::coverage::check_coverage_layers(&input, &options).map_err(js_err)?;
        Ok(Dataset::from_layers(layers, VectorDriver::GeoJSON))
    }
    #[cfg(not(feature = "vector-ops"))]
    {
        let _ = (src, options);
        Err(js_err(crate::not_built("vector-ops")))
    }
}

#[cfg(feature = "vector-ops")]
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SimplifyCoverageArgs {
    layer: Option<String>,
    preserve_boundary: bool,
    active_layer: Option<String>,
}

/// Simplify shared polygon coverage edges while preserving topology. `tolerance`
/// is the square root of the triangle-area threshold, in input CRS units.
/// Options: `preserveBoundary`, `layer` (select one), `activeLayer` (copy other layers unchanged).
/// `layer` and `activeLayer` are mutually exclusive.
/// Inputs must form a valid polygon coverage. Attributes and CRS are retained;
/// output feature IDs are sequential from 1 in each layer.
#[wasm_bindgen(js_name = simplifyCoverage)]
pub fn simplify_coverage(src: JsValue, tolerance: f64, options: JsValue) -> Result<Dataset, JsError> {
    #[cfg(feature = "vector-ops")]
    {
        let args: SimplifyCoverageArgs = parse_options(&options)?;
        if args.layer.is_some() && args.active_layer.is_some() {
            return Err(invalid("layer and activeLayer are mutually exclusive"));
        }
        let mut input = input_layers(&src)?;
        if let Some(name) = args.layer {
            input.retain(|l| l.name == name);
            if input.is_empty() {
                return Err(invalid(format!("layer {name:?} not found")));
            }
        }
        let options = terrio::ops::coverage_simplify::CoverageSimplifyOptions { tolerance, preserve_boundary: args.preserve_boundary };
        let out =
            terrio::ops::coverage_simplify::simplify_coverage_layers(&input, &options, args.active_layer.as_deref()).map_err(js_err)?;
        Ok(Dataset::from_layers(out, VectorDriver::GeoJSON))
    }
    #[cfg(not(feature = "vector-ops"))]
    {
        let _ = (src, tolerance, options);
        Err(js_err(crate::not_built("vector-ops")))
    }
}

/// A tile/window source without eagerly reading uploaded or shared datasets.
pub(crate) fn tile_input(input: &JsValue) -> Result<WarpInput, JsError> {
    if let Some(inner) = Dataset::lookup(input) {
        return Ok(WarpInput::Shared(inner));
    }
    if let Some((bytes, name)) = file_bytes(input) {
        return terrio::memory::open_raster_lazy_bytes(bytes, &name).map(Box::new).map(WarpInput::File).map_err(js_err);
    }
    Err(invalid("expected a raster Dataset, Uint8Array or { bytes, filename }"))
}

#[cfg(feature = "vector-ops")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct LayerAlgebraArgs {
    layer: Option<String>,
    method_layer: Option<String>,
    keep_lower_dimension_geometries: bool,
    input_prefix: Option<String>,
    method_prefix: Option<String>,
}
#[cfg(feature = "vector-ops")]
impl Default for LayerAlgebraArgs {
    fn default() -> Self {
        Self { layer: None, method_layer: None, keep_lower_dimension_geometries: true, input_prefix: None, method_prefix: None }
    }
}
/// The layer of a source named `name`, or its only one (`several` is the error for any other number).
#[cfg(feature = "vector-ops")]
fn one_layer(value: &JsValue, name: Option<String>, several: &str) -> Result<Layer, JsError> {
    let mut layers = input_layers(value)?;
    if let Some(name) = name {
        return layers.into_iter().find(|l| l.name == name).ok_or_else(|| invalid(format!("layer {name:?} not found")));
    }
    if layers.len() != 1 {
        return Err(invalid(several));
    }
    Ok(layers.remove(0))
}
/// Attribute-preserving planar XY layer algebra. Operations: intersection, union,
/// sym-difference, identity, update, clip, erase. CRS must match. Options: layer,
/// methodLayer, keepLowerDimensionGeometries (true), inputPrefix, methodPrefix.
/// Each source must have one layer unless selected. Sources are materialized;
/// output IDs are sequential. All polygon, line and point types are supported.
#[wasm_bindgen(js_name=layerAlgebra)]
pub fn layer_algebra(src: JsValue, method: JsValue, operation: &str, options: JsValue) -> Result<Dataset, JsError> {
    #[cfg(feature = "vector-ops")]
    {
        let args: LayerAlgebraArgs = parse_options(&options)?;
        let a = one_layer(&src, args.layer, "layer algebra requires one layer per source; choose layer or methodLayer")?;
        let b = one_layer(&method, args.method_layer, "layer algebra requires one layer per source; choose layer or methodLayer")?;
        let op = operation.parse().map_err(js_err)?;
        let options = terrio::ops::layer_algebra::LayerAlgebraOptions {
            keep_lower_dimension_geometries: args.keep_lower_dimension_geometries,
            input_prefix: args.input_prefix,
            method_prefix: args.method_prefix,
        };
        let output = terrio::ops::layer_algebra::layer_algebra(&a, &b, op, &options).map_err(js_err)?;
        Ok(Dataset::from_layers(vec![output], VectorDriver::GeoJSON))
    }
    #[cfg(not(feature = "vector-ops"))]
    {
        let _ = (src, method, operation, options);
        Err(js_err(crate::not_built("vector-ops")))
    }
}

#[cfg(feature = "vector-ops")]
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SpatialJoinArgs {
    predicate: Option<String>,
    how: Option<String>,
    layer: Option<String>,
    right_layer: Option<String>,
}
/// Joins the fields of the features of `right` to the features of `left` they meet, one output
/// feature per pair, with the geometry of `left`. CRS must match. Options: predicate (intersects,
/// within or contains), how (inner, or left to keep the features without a match), layer,
/// rightLayer. A field of `right` whose name is taken gets the suffix `_right`.
#[wasm_bindgen(js_name=spatialJoin)]
pub fn spatial_join(left: JsValue, right: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    #[cfg(feature = "vector-ops")]
    {
        let args: SpatialJoinArgs = parse_options(&options)?;
        let a = one_layer(&left, args.layer, "a spatial join requires one layer per source; choose layer or rightLayer")?;
        let b = one_layer(&right, args.right_layer, "a spatial join requires one layer per source; choose layer or rightLayer")?;
        let predicate = args.predicate.as_deref().unwrap_or("intersects").parse().map_err(js_err)?;
        let how = args.how.as_deref().unwrap_or("inner").parse().map_err(js_err)?;
        let output = terrio::ops::spatial_join::spatial_join(&a, &b, predicate, how).map_err(js_err)?;
        Ok(Dataset::from_layers(vec![output], VectorDriver::GeoJSON))
    }
    #[cfg(not(feature = "vector-ops"))]
    {
        let _ = (left, right, options);
        Err(js_err(crate::not_built("vector-ops")))
    }
}

#[cfg(feature = "vector-ops")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct CleanCoverageArgs {
    layer: Option<String>,
    snapping_distance: f64,
    merge_strategy: String,
    maximum_gap_width: f64,
    active_layer: Option<String>,
}
#[cfg(feature = "vector-ops")]
impl Default for CleanCoverageArgs {
    fn default() -> Self {
        Self { layer: None, snapping_distance: -1., merge_strategy: "longest-border".into(), maximum_gap_width: 0., active_layer: None }
    }
}
/// Clean polygon coverage boundaries. Options: snappingDistance (-1 selects the
/// extent-based default, 0 disables proximity snapping), mergeStrategy
/// (longest-border|max-area|min-area|min-index), maximumGapWidth (0), layer, activeLayer.
/// layer selects one output layer and is mutually exclusive with activeLayer.
/// Topology uses XY; representative Z is retained/interpolated and active M is dropped.
/// Attributes and CRS remain. Inactive layers are copied.
#[wasm_bindgen(js_name = cleanCoverage)]
pub fn clean_coverage(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    #[cfg(feature = "vector-ops")]
    {
        let args: CleanCoverageArgs = parse_options(&options)?;
        if args.layer.is_some() && args.active_layer.is_some() {
            return Err(invalid("layer and activeLayer are mutually exclusive"));
        }
        let options = terrio::ops::coverage_clean::CoverageCleanOptions {
            snapping_distance: args.snapping_distance,
            merge_strategy: args.merge_strategy.parse().map_err(js_err)?,
            maximum_gap_width: args.maximum_gap_width,
        };
        let input = input_layers(&src)?;
        let mut input = input;
        if let Some(name) = args.layer {
            input.retain(|l| l.name == name);
            if input.is_empty() {
                return Err(invalid(format!("layer {name:?} not found")));
            }
        }
        let layers = terrio::ops::coverage_clean::clean_coverage_layers(&input, args.active_layer.as_deref(), &options).map_err(js_err)?;
        Ok(Dataset::from_layers(layers, VectorDriver::GeoJSON))
    }
    #[cfg(not(feature = "vector-ops"))]
    {
        let _ = (src, options);
        Err(js_err(crate::not_built("vector-ops")))
    }
}
