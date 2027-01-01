//! WebAssembly bindings for terrio, for browsers and Node.js.
//!
//! Datasets are opened from bytes, with a file name telling the format, and written back to bytes:
//!
//! ```js
//! import { open, transformPoints } from "terrio-js";
//!
//! const ds = open(new Uint8Array(await (await fetch("dem.tif")).arrayBuffer()), "dem.tif");
//! ds.info();                 // the same summary as `terrio info --json`
//! const band = ds.readBand(1); // a Float32Array, Uint8Array... of the band's own type
//! const fgb = open(geojsonBytes, "roads.geojson").toBytes("roads.fgb");
//! const points = readPoints(lazBytes, "lidar.laz", { classes: [2] }); // LAS, LAZ, COPC
//! ```

mod analysis;
mod dataset_files;
mod geojson;
mod geometry;
mod gpkg_maintenance;
#[cfg(feature = "sqlite")]
mod gpkg_tables;
mod grid;
#[cfg(feature = "hyperspectral")]
mod hyperspectral;
#[cfg(not(feature = "hyperspectral"))]
mod hyperspectral {
    use crate::{js_err, not_built};
    use wasm_bindgen::prelude::*;

    /// Hyperspectral reader stub for builds without the `hyperspectral` feature (`terrio-js/core`).
    #[wasm_bindgen(js_name = openHyperspectral)]
    pub fn open_hyperspectral(_bytes: Vec<u8>, _filename: &str, _options: JsValue) -> Result<JsValue, JsError> {
        Err(js_err(not_built("hyperspectral")))
    }
}
mod inspection;
mod manage;
mod multidim;
mod ops;
mod palette;
mod parquet_metadata;
mod pipeline;
mod pixel;
#[cfg(feature = "pointcloud")]
mod pointcloud;
mod query;
mod raster_clip;
mod raster_tile;
mod remote;
mod render;
mod rpftoc;
mod stac_item;
#[cfg(feature = "threads")]
mod threads;
mod tile_index;
mod vector_clip;
mod vector_dataset;
mod vsi;

use serde::Deserialize;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use terrio::crs::{SpatialRef, TransformOptions, Transformer};
use terrio::formats::{RasterDriver, VectorDriver};
use terrio::ops::vector_filter::VectorTranslateOptions;
use terrio::raster::RasterData;
use terrio::{Layer, LazyRaster, RasterDataset, RasterWriteOptions, VectorWriteOptions, Window, WindowOptions};
use wasm_bindgen::prelude::*;

/// The allocator JPEG 2000 needs in WebAssembly: see [`terrio::NullSafeAllocator`].
#[global_allocator]
static ALLOCATOR: terrio::NullSafeAllocator = terrio::NullSafeAllocator;

/// Reports Rust panics on the JavaScript console, with their message.
#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
}

/// The name of this build of the module: `terrio-js`, every format, `terrio-js/threads`, every
/// format with a thread pool, `terrio-js/memory64`, every format with 64-bit memory, or
/// `terrio-js/core`.
const BUILD: &str = if cfg!(feature = "threads") {
    "terrio-js/threads"
} else if cfg!(target_arch = "wasm64") {
    "terrio-js/memory64"
} else if cfg!(feature = "full") {
    "terrio-js"
} else {
    "terrio-js/core"
};

/// The cargo features of this build, the formats it reads and writes besides the ones always built.
const FEATURES: &[(&str, bool)] = &[
    ("avif", cfg!(feature = "avif")),
    ("cad", cfg!(feature = "cad")),
    ("crs-fallback", cfg!(feature = "crs-fallback")),
    ("flatgeobuf", cfg!(feature = "flatgeobuf")),
    ("grib", cfg!(feature = "grib")),
    ("hecras", cfg!(feature = "hecras")),
    ("hyperspectral", cfg!(feature = "hyperspectral")),
    ("jp2", cfg!(feature = "jp2")),
    ("jxl", cfg!(feature = "jxl")),
    ("lerc", cfg!(feature = "lerc")),
    ("lzma", cfg!(feature = "lzma")),
    ("netcdf-hdf5", cfg!(feature = "netcdf-hdf5")),
    ("hdf4", cfg!(feature = "hdf4")),
    ("osm", cfg!(feature = "osm")),
    ("parquet", cfg!(feature = "parquet")),
    ("pointcloud", cfg!(feature = "pointcloud")),
    ("sqlite", cfg!(feature = "sqlite")),
    ("tiles", cfg!(feature = "tiles")),
    ("vector-ops", cfg!(feature = "vector-ops")),
    ("webp", cfg!(feature = "webp")),
    ("xlsx", cfg!(feature = "xlsx")),
    ("zarr", cfg!(feature = "zarr")),
];

/// Converts a JavaScript exception into a `JsError` with its message.
pub(crate) use terrio_js_fetch::js_error;

/// Converts a terrio error into a JavaScript `Error`. Formats this build leaves out say which
/// module has them.
fn js_err(e: terrio::Error) -> JsError {
    match e {
        // terrio's (and `not_built`'s) error for a driver the build leaves out.
        terrio::Error::Unsupported(msg) if !cfg!(feature = "full") && msg.starts_with(NOT_BUILT) => {
            JsError::new(&format!("{msg}: {BUILD} leaves it out, the full module (terrio-js) has it"))
        }
        e => JsError::new(&e.to_string()),
    }
}

/// How terrio's errors for a driver the build leaves out begin.
const NOT_BUILT: &str = "built without the `";

/// The error of a format this build leaves out, `feature` being the cargo feature that has it.
#[allow(dead_code)]
pub(crate) fn not_built(feature: &str) -> terrio::Error {
    terrio::Error::Unsupported(format!("{NOT_BUILT}{feature}` feature"))
}

/// A serializable value as a JavaScript value, through JSON.
pub(crate) use terrio_crs_js_bindings::to_js;

/// A CRS as `EPSG:xxxx` (or `ESRI:xxxx`) when its code is known, otherwise its WKT.
fn crs_string(crs: &SpatialRef) -> Option<String> {
    crs.authority_code().or_else(|| crs.to_wkt())
}

#[wasm_bindgen(inline_js = "export function stringifyOptions(value) {
  return JSON.stringify(value, (_, v) =>
    typeof v === 'number' && !Number.isFinite(v) ? (Number.isNaN(v) ? 'nan' : v > 0 ? 'inf' : '-inf') : v);
}")]
extern "C" {
    /// `JSON.stringify` with non-finite numbers written as the strings `"nan"`, `"inf"` and
    /// `"-inf"`, which JSON cannot hold and `JSON.stringify` would turn into `null`.
    #[wasm_bindgen(catch, js_name = stringifyOptions)]
    fn stringify_options(value: &JsValue) -> Result<JsValue, JsValue>;
}

/// Creation options as `(key, value)` text pairs: a string as it is, other JSON values (numbers,
/// booleans) as JSON writes them. A `null` value is refused rather than written as `"null"`.
fn creation_option_pairs(options: Option<std::collections::BTreeMap<String, serde_json::Value>>) -> Result<Vec<(String, String)>, JsError> {
    options
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| match v {
            serde_json::Value::Null => Err(JsError::new(&format!("creation option '{k}' is null: give it a value or leave it out"))),
            serde_json::Value::String(s) => Ok((k, s)),
            v => Ok((k, v.to_string())),
        })
        .collect()
}

/// Parses an options object (`undefined` or `null` for the defaults). Non-finite numbers
/// (`NaN`, `Infinity`, `-Infinity`) reach the options as the strings `"nan"`, `"inf"` and
/// `"-inf"`: a field taking a nodata value accepts them (see [`pixel::NodataValue`]), any other
/// numeric field refuses them rather than reading them as unset. A string field receives the
/// string itself (`layerName: NaN` names a layer `nan`), as `String(NaN)` would.
pub(crate) fn parse_options<T: serde::de::DeserializeOwned + Default>(options: &JsValue) -> Result<T, JsError> {
    if options.is_undefined() || options.is_null() {
        return Ok(T::default());
    }
    let text = stringify_options(options).ok().and_then(|v| v.as_string()).ok_or_else(|| JsError::new("invalid options"))?;
    serde_json::from_str(&text).map_err(|e| {
        let e = e.to_string();
        // A non-finite number reached a field that is not a nodata value: say so rather than
        // only show the string it was encoded as. This matches serde's `invalid type` wording
        // (serde::de::Unexpected::Str); should it change, the plain message below is shown,
        // and the "only by nodata options" assertions in js/tests/node.test.mjs fail.
        if ["\"nan\"", "\"inf\"", "\"-inf\""].iter().any(|v| e.starts_with(&format!("invalid type: string {v}"))) {
            JsError::new(&format!("options: a non-finite number (NaN, Infinity) is accepted only by nodata options ({e})"))
        } else {
            JsError::new(&format!("options: {e}"))
        }
    })
}

/// The `overview` option of a resampled read: an overview number or `"AUTO"`, `"AUTO-n"`,
/// `"NONE"`.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum OverviewArg {
    Level(usize),
    Name(String),
}

impl OverviewArg {
    /// The selection, `AUTO` when the option is not given.
    pub(crate) fn selection(arg: Option<&Self>) -> terrio::Result<terrio::ops::overview::OverviewSelection> {
        use terrio::ops::overview::OverviewSelection;
        Ok(match arg {
            None => OverviewSelection::Auto,
            Some(Self::Level(i)) => OverviewSelection::Level(*i),
            Some(Self::Name(n)) => OverviewSelection::parse(n)?,
        })
    }
}

/// Options of `readResampled` and `readResampledMasks`.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct ResampledArgs {
    /// The bands, from 1 (all by default).
    bands: Option<Vec<usize>>,
    /// The source window `[colOff, rowOff, width, height]` in full-resolution pixels, possibly
    /// fractional (the whole raster by default).
    window: Option<[f64; 4]>,
    /// The output `[width, height]`.
    size: Option<[usize; 2]>,
    /// The resampling method (nearest by default).
    resampling: Option<String>,
    /// The stored resolution read.
    overview: Option<OverviewArg>,
}

impl ResampledArgs {
    /// The read's options.
    pub(crate) fn options(&self) -> terrio::Result<terrio::ResampledReadOptions> {
        let [w, h] = self.size.ok_or_else(|| terrio::Error::InvalidArgument("size [width, height] is required".into()))?;
        Ok(terrio::ResampledReadOptions {
            bands: self.bands.clone().unwrap_or_default(),
            window: self.window.map(|[x, y, w, h]| (x, y, w, h)),
            size: (w, h),
            resampling: self.resampling.as_deref().map(terrio::ops::Resampling::parse).transpose()?.unwrap_or_default(),
            overview: OverviewArg::selection(self.overview.as_ref())?,
        })
    }
}

/// A shallow copy of an options object without `key`, whose value is not read (the value itself
/// when it is not an object).
fn without_key(options: &JsValue, key: &str) -> Result<JsValue, JsError> {
    use wasm_bindgen::JsCast;
    if !options.is_object() {
        return Ok(options.clone());
    }
    let copy = js_sys::Object::new();
    let object: &js_sys::Object = options.unchecked_ref();
    for name in js_sys::Object::keys(object).iter().filter(|name| name.as_string().as_deref() != Some(key)) {
        let value = js_sys::Reflect::get(options, &name).map_err(|_| JsError::new("invalid options"))?;
        js_sys::Reflect::set(&copy, &name, &value).map_err(|_| JsError::new("invalid options"))?;
    }
    Ok(copy.into())
}

/// The files of a `kmzResources` option, `{ "icons/pin.png": Uint8Array }`, read from the options
/// object itself rather than through JSON, which writes each of their bytes as a separate entry.
fn kmz_resources(options: &JsValue) -> Result<Vec<(String, Vec<u8>)>, JsError> {
    use wasm_bindgen::JsCast;
    if !options.is_object() {
        return Ok(Vec::new());
    }
    let files = js_sys::Reflect::get(options, &JsValue::from_str("kmzResources")).map_err(|_| JsError::new("invalid options"))?;
    if files.is_undefined() || files.is_null() {
        return Ok(Vec::new());
    }
    let files = files.dyn_into::<js_sys::Object>().map_err(|_| JsError::new("kmzResources: an object of Uint8Arrays"))?;
    js_sys::Object::entries(&files)
        .iter()
        .map(|entry| {
            let entry: js_sys::Array = entry.unchecked_into();
            let path = entry.get(0).as_string().unwrap_or_default();
            let bytes = entry
                .get(1)
                .dyn_into::<js_sys::Uint8Array>()
                .map_err(|_| JsError::new(&format!("kmzResources: '{path}' is not a Uint8Array")))?;
            Ok((path, bytes.to_vec()))
        })
        .collect()
}

/// The levels of an `overviewData` option, `[{ width, height, data }]` from the largest, `data` a
/// typed array of the raster's type holding every band, band after band, row after row.
fn overview_data(options: &JsValue) -> Result<Vec<std::sync::Arc<terrio::Raster>>, JsError> {
    use wasm_bindgen::JsCast;
    if !options.is_object() {
        return Ok(Vec::new());
    }
    let levels = js_sys::Reflect::get(options, &JsValue::from_str("overviewData")).map_err(|_| JsError::new("invalid options"))?;
    if levels.is_undefined() || levels.is_null() {
        return Ok(Vec::new());
    }
    let levels = levels.dyn_into::<js_sys::Array>().map_err(|_| JsError::new("overviewData: an array of { width, height, data }"))?;
    levels
        .iter()
        .enumerate()
        .map(|(i, level)| {
            let field = |name: &str| js_sys::Reflect::get(&level, &JsValue::from_str(name)).ok().filter(|v| !v.is_undefined());
            // A whole number from 1 to the largest exact JavaScript integer, which `usize` holds
            // (on wasm32, up to 2^32 - 1), rather than saturated by `as usize`.
            let size = |name: &str| {
                field(name)
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && v.fract() == 0.0 && (1.0..=9_007_199_254_740_991.0).contains(v))
                    .and_then(|v| usize::try_from(v as u64).ok())
                    .ok_or_else(|| JsError::new(&format!("overviewData[{i}].{name}: a positive integer")))
            };
            let (width, height) = (size("width")?, size("height")?);
            let pixels =
                width.checked_mul(height).ok_or_else(|| JsError::new(&format!("overviewData[{i}]: width * height is too large")))?;
            let data = raster_data(&field("data").unwrap_or(JsValue::UNDEFINED)).map_err(|_| {
                JsError::new(&format!("overviewData[{i}].data: not a typed array (Uint8Array, Int16Array, Float32Array...)"))
            })?;
            let bands = data.len() / pixels;
            if bands == 0 || data.len() % pixels != 0 {
                return Err(JsError::new(&format!("overviewData[{i}]: the array length is not a positive multiple of width * height")));
            }
            let cfg = terrio::RasterConfig { cols: width, rows: height, bands, data_type: data.data_type(), ..Default::default() };
            Ok(std::sync::Arc::new(terrio::raster_from_data(cfg, data).map_err(js_err)?))
        })
        .collect()
}

/// Pixels as a typed array of their own type.
fn typed_array(data: RasterData) -> JsValue {
    match data {
        RasterData::U8(v) => js_sys::Uint8Array::from(&v[..]).into(),
        RasterData::I8(v) => js_sys::Int8Array::from(&v[..]).into(),
        RasterData::U16(v) => js_sys::Uint16Array::from(&v[..]).into(),
        RasterData::I16(v) => js_sys::Int16Array::from(&v[..]).into(),
        RasterData::U32(v) => js_sys::Uint32Array::from(&v[..]).into(),
        RasterData::I32(v) => js_sys::Int32Array::from(&v[..]).into(),
        RasterData::U64(v) => js_sys::BigUint64Array::from(&v[..]).into(),
        RasterData::I64(v) => js_sys::BigInt64Array::from(&v[..]).into(),
        RasterData::F32(v) => js_sys::Float32Array::from(&v[..]).into(),
        RasterData::F64(v) => js_sys::Float64Array::from(&v[..]).into(),
    }
}

/// `{ data, masks }`: pixels as a typed array of their type, masks as a `Uint8Array`.
pub(crate) fn data_and_masks(data: RasterData, masks: &[u8]) -> JsValue {
    let out = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&out, &"data".into(), &typed_array(data));
    let _ = js_sys::Reflect::set(&out, &"masks".into(), &js_sys::Uint8Array::from(masks));
    out.into()
}

/// Pixels from a typed array.
pub(crate) fn raster_data(array: &JsValue) -> Result<RasterData, JsError> {
    macro_rules! try_types {
        ($($t:ident => $v:ident),*) => {
            $(if let Some(a) = array.dyn_ref::<js_sys::$t>() {
                return Ok(RasterData::$v(a.to_vec()));
            })*
        };
    }
    try_types!(
        Uint8Array => U8, Uint8ClampedArray => U8, Int8Array => I8, Uint16Array => U16, Int16Array => I16,
        Uint32Array => U32, Int32Array => I32, BigUint64Array => U64, BigInt64Array => I64,
        Float32Array => F32, Float64Array => F64
    );
    Err(JsError::new("expected a typed array (Uint8Array, Int16Array, Float32Array...)"))
}

/// Options for [`Dataset::to_bytes`], as a JavaScript object.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct WriteOptions {
    /// GPKG: retain the declared layer geometry type, including Unknown.
    preserve_declared_geometry_type: bool,
    /// GPKG: use parsed feature IDs, including reader-generated IDs, as the primary key.
    preserve_fid: bool,
    /// CityJSON output version: "1.1" or "2.0" (default).
    cityjson_version: Option<String>,
    citygml_version: Option<String>,
    citygml_lod0_surface: Option<String>,
    allow_ballpark: Option<bool>,
    only_best: bool,
    /// Take the heights of 2D CRSs as ellipsoidal heights, as GDAL does after `PromoteTo3D`.
    promote_to_3d: bool,
    /// The output format's short name, overriding the file name's extension.
    format: Option<String>,
    /// Reproject into this CRS.
    t_srs: Option<String>,
    /// Vector layers to write, by name.
    layers: Option<Vec<String>>,
    /// Keep the features matching this OGR SQL expression.
    r#where: Option<String>,
    /// Keep only these fields.
    select: Option<Vec<String>>,
    /// Keep at most this many features.
    limit: Option<usize>,
    /// Convert geometries, as `ogr2ogr -nlt`: `PROMOTE_TO_MULTI`, `POINT`, `MULTIPOLYGON`...;
    /// `NONE` drops them.
    nlt: Option<String>,
    /// A raster window `[col_off, row_off, width, height]`.
    srcwin: Option<[usize; 4]>,
    /// A raster overview (0 is the largest).
    overview: Option<usize>,
    /// The bands to write, numbered from 1.
    bands: Option<Vec<usize>>,
    /// GeoTIFF/COG compression: NONE, LZW, DEFLATE, PACKBITS or ZSTD.
    compress: Option<String>,
    /// GeoTIFF/COG tile size.
    tile_size: Option<u32>,
    /// Overview decimation factors to build when writing GeoTIFFs.
    overviews: Vec<usize>,
    /// Overview resampling: nearest, average, min, max, mode, or area_matched and
    /// area_matched_mode (overviews that keep the valid area).
    overview_resampling: Option<String>,
    /// GeoTIFF/COG: dataset metadata items set over the raster's own.
    metadata: Option<std::collections::BTreeMap<String, String>>,
    /// PMTiles, MBTiles: the lowest zoom level written.
    minzoom: Option<u8>,
    /// PMTiles, MBTiles: the highest zoom level written.
    maxzoom: Option<u8>,
    /// Creation options, as GDAL names them: raster creation options
    /// (`{ FORMAT: "NC4", MAX_Z_ERROR: "0.01" }`), or a vector dataset's layer creation options,
    /// as `terrio convert --lco` takes them (`{ GEOMETRY: "AS_XY", SEPARATOR: "SEMICOLON" }`).
    creation_options: Option<std::collections::BTreeMap<String, serde_json::Value>>,
}

#[allow(clippy::large_enum_variant)]
enum Inner {
    Raster(LazyRaster),
    Vector(Vec<Layer>, VectorDriver),
}

/// A layer of a dataset, or a copy with its style references resolved.
enum ResolvedLayer<'a> {
    Borrowed(std::cell::Ref<'a, Layer>),
    Owned(Layer),
}

impl std::ops::Deref for ResolvedLayer<'_> {
    type Target = Layer;

    fn deref(&self) -> &Layer {
        match self {
            Self::Borrowed(l) => l,
            Self::Owned(l) => l,
        }
    }
}

/// A dataset's shared styles: each id with its OGR style string.
pub(crate) type StyleTable = Rc<Vec<(String, String)>>;

/// Layers with each `@id` style reference replaced by its definition in a style table.
pub(crate) fn resolve_styles(layers: Vec<Layer>, table: &[(String, String)]) -> Vec<Layer> {
    terrio::VectorDataset { style_table: table.to_vec(), ..terrio::VectorDataset::new(layers, VectorDriver::GeoJSON) }
        .into_resolved_layers()
}

thread_local! {
    /// The style tables of the datasets alive that have one, by handle: operations given datasets
    /// as JavaScript values resolve the styles of those layers with them.
    static STYLE_TABLES: RefCell<HashMap<u32, StyleTable>> = RefCell::default();
    /// The datasets alive, by handle: operations given datasets as JavaScript values find them
    /// here, without taking them from JavaScript.
    static DATASETS: RefCell<HashMap<u32, Weak<RefCell<Inner>>>> = RefCell::new(HashMap::new());
    static NEXT_HANDLE: Cell<u32> = const { Cell::new(1) };
}

/// A raster or vector dataset opened from bytes.
#[wasm_bindgen]
pub struct Dataset {
    handle: u32,
    inner: Rc<RefCell<Inner>>,
    /// The shared styles of a KML or KMZ document, by id.
    style_table: StyleTable,
    /// The OGR types of the fields that hold lists, by layer name, then field name
    /// (`terrio::VectorDataset::list_types`).
    list_types: Rc<std::collections::BTreeMap<String, std::collections::BTreeMap<String, terrio::ops::vector_schema::OgrType>>>,
}

impl Drop for Dataset {
    fn drop(&mut self) {
        DATASETS.with(|d| d.borrow_mut().remove(&self.handle));
        STYLE_TABLES.with(|t| t.borrow_mut().remove(&self.handle));
    }
}

impl Dataset {
    fn new(inner: Inner) -> Self {
        let inner = Rc::new(RefCell::new(inner));
        let handle = NEXT_HANDLE.with(|n| {
            let h = n.get();
            n.set(h.wrapping_add(1).max(1));
            h
        });
        DATASETS.with(|d| d.borrow_mut().insert(handle, Rc::downgrade(&inner)));
        Self { handle, inner, style_table: Rc::default(), list_types: Rc::default() }
    }

    /// A raster dataset in memory.
    pub(crate) fn from_raster(ds: RasterDataset) -> Self {
        Self::new(Inner::Raster(LazyRaster::from(ds)))
    }

    /// A raster read by window.
    pub(crate) fn from_lazy(r: LazyRaster) -> Self {
        Self::new(Inner::Raster(r))
    }

    /// A vector dataset.
    pub(crate) fn from_layers(layers: Vec<Layer>, driver: VectorDriver) -> Self {
        Self::new(Inner::Vector(layers, driver))
    }

    /// A vector dataset as a driver read it, with its style table.
    pub(crate) fn from_vector(v: terrio::VectorDataset) -> Self {
        let mut ds = Self::from_layers(v.layers, v.driver);
        ds.list_types = Rc::new(v.list_types);
        if !v.style_table.is_empty() {
            let table = Rc::new(v.style_table);
            STYLE_TABLES.with(|t| t.borrow_mut().insert(ds.handle, table.clone()));
            ds.style_table = table;
        }
        ds
    }

    /// The style table of the dataset a JavaScript value is, when it has one.
    pub(crate) fn lookup_style_table(value: &JsValue) -> Option<StyleTable> {
        let handle = js_sys::Reflect::get(value, &JsValue::from_str("__handle")).ok()?.as_f64()? as u32;
        STYLE_TABLES.with(|t| t.borrow().get(&handle).cloned())
    }

    /// One layer with its style references replaced by their definitions: borrowed when the
    /// dataset has no style table.
    fn resolved_layer(&self, layer: &JsValue) -> Result<ResolvedLayer<'_>, JsError> {
        let l = self.layer(layer)?;
        if self.style_table.is_empty() {
            return Ok(ResolvedLayer::Borrowed(l));
        }
        let mut resolved = resolve_styles(vec![l.clone()], &self.style_table);
        resolved.pop().map(ResolvedLayer::Owned).ok_or_else(|| JsError::new("no layer"))
    }

    /// The dataset a JavaScript value is, when it is one.
    pub(crate) fn lookup(value: &JsValue) -> Option<Rc<RefCell<Inner>>> {
        if !value.is_object() {
            return None;
        }
        let handle = js_sys::Reflect::get(value, &JsValue::from_str("__handle")).ok()?.as_f64()? as u32;
        DATASETS.with(|d| d.borrow().get(&handle).and_then(Weak::upgrade))
    }
}

/// Pushes configuration overrides for this module's calling thread. Values are strings; null
/// unsets an option in this scope. Pair with `popConfig` in `finally`. Scopes also apply to
/// subsequent reads and nested source opens; they are shared by calls on the same thread.
#[wasm_bindgen(js_name = pushConfig)]
pub fn push_config(options: JsValue) -> Result<(), JsError> {
    terrio::config::push_scope(parse_options::<HashMap<String, Option<String>>>(&options)?);
    Ok(())
}

/// Removes the calling thread's innermost configuration scope; returns whether one existed.
#[wasm_bindgen(js_name = popConfig)]
pub fn pop_config() -> bool {
    terrio::config::pop_scope()
}

/// Opens serialized VRT XML with a map of source file names to Uint8Array bytes.
/// Every reference must be mapped; missing entries never open files or URLs. A
/// mapped source that is itself a VRT is opened against the same map; STAC, STACTA
/// and STACIT documents are refused. Source GeoTIFFs and VRT pixel windows are read lazily, including in WebAssembly.
#[wasm_bindgen(js_name = openVrt)]
pub fn open_vrt(xml: &str, sources: JsValue) -> Result<Dataset, JsError> {
    if !sources.is_object() || sources.is_null() {
        return Err(JsError::new("sources must map filenames to Uint8Array bytes"));
    }
    let mut supplied = std::collections::HashMap::new();
    let object = js_sys::Object::from(sources);
    for name in js_sys::Object::keys(&object).iter() {
        let key = name.as_string().ok_or_else(|| JsError::new("invalid source name"))?;
        let bytes = js_sys::Reflect::get(&object, &name)
            .map_err(|_| JsError::new("cannot read VRT source map"))?
            .dyn_into::<js_sys::Uint8Array>()
            .map_err(|_| JsError::new("source values must be Uint8Array bytes"))?;
        supplied.insert(key, terrio::ops::vrt::SuppliedSource::Bytes(bytes.to_vec()));
    }
    Ok(Dataset::from_lazy(terrio::ops::vrt::VirtualRaster::open_supplied(xml, &supplied).map_err(js_err)?))
}

/// Opens a dataset from its bytes. `filename`'s extension tells the format (`dem.tif`,
/// `roads.fgb`, `parcels.zip`); its stem names vector layers.
///
/// GeoTIFFs and the image tiles of PMTiles and MBTiles archives are decoded one window at a
/// time, as they are read, and GRIB files one band (message) at a time; vector tiles are read as
/// layers.
#[wasm_bindgen]
pub fn open(bytes: Vec<u8>, filename: &str) -> Result<Dataset, JsError> {
    let is_tiff = matches!(bytes.get(..4), Some(b"II*\0" | b"MM\0*" | b"II+\0" | b"MM\0+"));
    // GRIB: "GRIB" and an edition of 1 or 2 within the first bytes.
    let head = &bytes[..bytes.len().min(316)];
    let is_grib =
        cfg!(feature = "grib") && (0..head.len().saturating_sub(7)).any(|i| &head[i..i + 4] == b"GRIB" && matches!(head[i + 7], 1 | 2));
    if is_tiff || is_grib {
        return Ok(Dataset::from_lazy(terrio::memory::open_raster_lazy_bytes(bytes, filename).map_err(js_err)?));
    }
    #[cfg(feature = "tiles")]
    if terrio::tiles::is_archive(filename) && !terrio::tiles::TileArchive::from_bytes(bytes.clone()).map_err(js_err)?.is_vector() {
        return Ok(Dataset::from_lazy(terrio::memory::open_raster_lazy_bytes(bytes, filename).map_err(js_err)?));
    }
    Ok(match terrio::memory::open_whole_bytes(bytes, filename).map_err(js_err)? {
        terrio::WholeDataset::Raster(r) => Dataset::from_lazy(*r),
        terrio::WholeDataset::Vector(v) => Dataset::from_vector(v),
    })
}

/// Options for [`open_vector`], as a JavaScript object.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct VectorOpenOptions {
    /// Only these layers, by name.
    layers: Option<Vec<String>>,
    /// Live features skipped from each selected layer.
    skip_features: usize,
    /// Maximum live features retained from each selected layer, including zero.
    max_features: Option<usize>,
    /// Driver open options by their GDAL names (`{ CELL_SUMMARIES: "Maximum Water Surface",
    /// TIME_STEP: "12" }`), as `terrio convert --oo` takes them.
    open_options: Option<std::collections::BTreeMap<String, serde_json::Value>>,
}

/// Opens a vector dataset from its bytes, with driver open options. `filename` names the file
/// (its extension tells the format when the content does not); `options` takes `layers` (names)
/// `skipFeatures` and `maxFeatures` (a range per selected layer), and `openOptions`,
/// the driver's open options by their GDAL names: the CSV and XLSX options, the
/// Shapefile options (`ENCODING`, `ORGANIZE_POLYGONS`), the tile archive options, the GML options (`SWAP_COORDINATES`, `INVERT_AXIS_ORDER_IF_LAT_LONG`,
/// `GML_FIELDTYPES`; `XSD` needs a file system or the `remote` feature, which this build lacks)
/// and those of the HECRAS driver for HEC-RAS geometry and plan HDF files
/// (`CELL_SUMMARIES`, `TIME_STEP`, ...). A list option takes a comma-separated string or an
/// array of names.
///
/// A HEC-RAS file is read whole from memory: it must fit in the module's memory (4 GiB at most
/// for wasm32) and opening briefly needs about twice its size. Layers the engine refuses are
/// errors when named in `layers`, and left out with a warning otherwise.
#[wasm_bindgen(js_name = openVector)]
pub fn open_vector(bytes: Vec<u8>, filename: &str, options: JsValue) -> Result<Dataset, JsError> {
    let o: VectorOpenOptions = parse_options(&options)?;
    let mut open = terrio::VectorOpenOptions {
        layers: o.layers.unwrap_or_default(),
        skip_features: o.skip_features,
        max_features: o.max_features,
        ..Default::default()
    };
    for (key, value) in o.open_options.unwrap_or_default() {
        // A list option may be given as an array of names, joined as its comma-separated form.
        let value = match &value {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(items) => {
                items.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string)).collect::<Vec<_>>().join(",")
            }
            other => other.to_string(),
        };
        if !open.set(&key, &value).map_err(js_err)? {
            return Err(JsError::new(&format!("unknown open option '{key}'")));
        }
    }
    let v = terrio::memory::open_vector_bytes(bytes, filename, &open).map_err(js_err)?;
    Ok(Dataset::from_vector(v))
}

/// Opens a Zarr store (v2 or v3, GeoZarr conventions included) from its files: a `Map` or an
/// object of paths to `Uint8Array`s (`.zgroup`, `dem/.zarray`, `dem/0.0`...), as an in-memory
/// key-value store holds them. A zip archive of a store opens with `open`.
#[wasm_bindgen(js_name = openZarr)]
pub fn open_zarr(store: JsValue) -> Result<Dataset, JsError> {
    let entries = if store.is_instance_of::<js_sys::Map>() {
        js_sys::Array::from(&js_sys::Map::from(store).entries().into())
    } else if store.is_object() {
        js_sys::Object::entries(&js_sys::Object::from(store))
    } else {
        return Err(JsError::new("expected a Map or an object of paths to Uint8Arrays"));
    };
    let mut files = Vec::with_capacity(entries.length() as usize);
    for e in entries.iter() {
        let pair = js_sys::Array::from(&e);
        let key = pair.get(0).as_string().ok_or_else(|| JsError::new("store keys are strings"))?;
        let value = pair.get(1);
        let bytes = match value.dyn_ref::<js_sys::Uint8Array>() {
            Some(a) => a.to_vec(),
            None => match value.as_string() {
                Some(text) => text.into_bytes(),
                None => return Err(JsError::new(&format!("'{key}': expected a Uint8Array or a string"))),
            },
        };
        files.push((key, bytes));
    }
    Ok(Dataset::from_raster(terrio::memory::open_zarr_store(files).map_err(js_err)?))
}

/// Creates a raster from a typed array of pixels, band after band, row after row.
///
/// `transform` is the GDAL-style geotransform `[x_origin, pixel_width, 0, y_origin, 0,
/// -pixel_height]`; `crs` is `EPSG:4326`, WKT or a PROJ string.
///
/// Without `nodata`, the raster declares none. NaN in float data is a pixel value unless `nodata`
/// is NaN. A `nodata` the data type cannot hold is dropped, with a warning for `takeWarnings()`.
/// For a `Float32Array` the nearest Float32 is declared: 0.1 becomes 0.10000000149011612.
#[wasm_bindgen(js_name = rasterFromArray)]
pub fn raster_from_array(
    data: JsValue,
    width: usize,
    height: usize,
    transform: Vec<f64>,
    crs: Option<String>,
    nodata: Option<f64>,
) -> Result<Dataset, JsError> {
    let data = raster_data(&data)?;
    let per_band = width.checked_mul(height).ok_or_else(|| JsError::new("width * height overflows"))?;
    if per_band == 0 || data.len() % per_band != 0 {
        return Err(JsError::new("the array length is not a multiple of width * height"));
    }
    let g = <[f64; 6]>::try_from(transform)
        .ok()
        .filter(|g| g.iter().all(|v| v.is_finite()) && g[2] == 0.0 && g[4] == 0.0 && g[1] > 0.0 && g[5] < 0.0)
        .ok_or_else(|| JsError::new("transform must be a north-up GDAL geotransform of 6 numbers"))?;
    let crs = crs.as_deref().map(SpatialRef::parse_literal).transpose().map_err(js_err)?.unwrap_or_default();
    let bands = data.len() / per_band;
    let ds = terrio::dataset_from_array(data, bands, height, width, g, &crs, nodata).map_err(js_err)?;
    Ok(Dataset::from_raster(ds))
}

/// Creates a vector dataset from geometries: GeoJSON (a FeatureCollection, a Feature or a
/// geometry) as an object or a JSON string, an array of geometries or Features, an
/// `[xmin, ymin, xmax, ymax]` array of bounds, or WKT. `crs` is the coordinates' CRS, EPSG:4326
/// by default. Bounds out of order are put in order (`xmin > xmax` longitudes cross the
/// antimeridian), with a warning for `takeWarnings`.
#[wasm_bindgen(js_name = fromGeoJSON)]
pub fn from_geojson(geojson: JsValue, name: Option<String>, crs: Option<String>) -> Result<Dataset, JsError> {
    let mut layer = match geojson.as_string() {
        Some(s) => terrio::memory::parse_geometry_text(&s, "layer"),
        None => {
            let text: String = js_sys::JSON::stringify(&geojson).map_err(|_| JsError::new("cannot serialize the GeoJSON"))?.into();
            terrio::memory::parse_geometries(&text, "layer")
        }
    }
    .map_err(js_err)?;
    layer.name = name.unwrap_or_else(|| "layer".into());
    let crs = SpatialRef::parse_literal(crs.as_deref().unwrap_or("EPSG:4326")).map_err(js_err)?;
    crs.apply_to_layer(&mut layer);
    Ok(Dataset::from_layers(vec![layer], VectorDriver::GeoJSON))
}

/// Creates a vector dataset from an Arrow IPC stream or file (as Apache Arrow JS's
/// `tableToIPC` writes it): the geometry column is found by its GeoArrow metadata (WKB, WKT or
/// native encodings), GeoParquet metadata, or a binary column named `geometry`.
#[wasm_bindgen(js_name = fromArrowIPC)]
pub fn from_arrow_ipc(bytes: Vec<u8>, name: Option<String>) -> Result<Dataset, JsError> {
    #[cfg(not(feature = "parquet"))]
    {
        let _ = (bytes, name);
        Err(js_err(not_built("parquet")))
    }
    #[cfg(feature = "parquet")]
    let layer = terrio::arrow::from_ipc(&bytes, name.as_deref().unwrap_or("layer")).map_err(js_err)?;
    #[cfg(feature = "parquet")]
    Ok(Dataset::from_layers(vec![layer], VectorDriver::GeoJSON))
}

#[wasm_bindgen]
impl Dataset {
    /// The shared styles of a KML or KMZ document, `{ id: "PEN(...)" }`. Features
    /// using one have `@id` in their `OGR_STYLE` field. Empty for other formats. `toBytes` writes
    /// them to KML and KMZ; for other formats it gives each feature its style.
    #[wasm_bindgen(getter, js_name = styleTable)]
    pub fn style_table(&self) -> js_sys::Object {
        // `fromEntries` makes own properties, whatever the id (`__proto__` included).
        let entries = js_sys::Array::new();
        for (id, style) in self.style_table.iter() {
            entries.push(&js_sys::Array::of2(&JsValue::from_str(id), &JsValue::from_str(style)));
        }
        js_sys::Object::from_entries(&entries).unwrap_or_else(|_| js_sys::Object::new())
    }

    /// The fields that hold lists, by layer name, then field name, with their OGR list types:
    /// `{ roads: { lanes: "IntegerList" } }`. A type is `"IntegerList"`, `"Integer64List"`,
    /// `"RealList"` or `"StringList"`, with a subtype in parentheses (`"IntegerList(Boolean)"`,
    /// `"RealList(Float32)"`); the values are JSON arrays of that type. Lists are typed as GDAL
    /// types them when read from GeoJSON, GeoJSON text sequences, TopoJSON, GML, GeoParquet or OGC
    /// API Features; other JSON fields, and layers without lists, are left out.
    #[wasm_bindgen(getter, js_name = listTypes)]
    pub fn list_types(&self) -> js_sys::Object {
        let Inner::Vector(layers, _) = &*self.inner.borrow() else { return js_sys::Object::new() };
        // `fromEntries` makes own properties, whatever the layer name (`__proto__` included).
        let out = js_sys::Array::new();
        for layer in layers {
            let Some(types) = self.list_types.get(&layer.name) else { continue };
            let entries = js_sys::Array::new();
            for f in layer.schema.fields().iter().filter(|f| f.field_type == terrio::FieldType::Json) {
                if let Some(t) = types.get(&f.name) {
                    entries.push(&js_sys::Array::of2(&JsValue::from_str(&f.name), &JsValue::from_str(&t.to_string())));
                }
            }
            if entries.length() > 0
                && let Ok(fields) = js_sys::Object::from_entries(&entries)
            {
                out.push(&js_sys::Array::of2(&JsValue::from_str(&layer.name), &fields));
            }
        }
        js_sys::Object::from_entries(&out).unwrap_or_else(|_| js_sys::Object::new())
    }

    /// `"raster"` or `"vector"`.
    #[wasm_bindgen(getter)]
    pub fn kind(&self) -> String {
        match &*self.inner.borrow() {
            Inner::Raster(_) => "raster".into(),
            Inner::Vector(..) => "vector".into(),
        }
    }

    /// The handle operations find the dataset by.
    #[wasm_bindgen(getter, js_name = __handle, skip_typescript)]
    pub fn handle(&self) -> u32 {
        self.handle
    }

    fn raster(&self) -> Result<std::cell::RefMut<'_, LazyRaster>, JsError> {
        let inner = self.inner.try_borrow_mut().map_err(|_| JsError::new("raster is already in use"))?;
        std::cell::RefMut::filter_map(inner, |i| match i {
            Inner::Raster(r) => Some(r),
            Inner::Vector(..) => None,
        })
        .map_err(|_| JsError::new("the dataset is a vector dataset, not a raster"))
    }

    fn layers(&self) -> Result<std::cell::Ref<'_, [Layer]>, JsError> {
        std::cell::Ref::filter_map(self.inner.borrow(), |i| match i {
            Inner::Vector(l, _) => Some(l.as_slice()),
            Inner::Raster(_) => None,
        })
        .map_err(|_| JsError::new("the dataset is a raster, not a vector dataset"))
    }

    /// The summary `terrio info --json` prints, as an object.
    pub fn info(&self, stats: Option<bool>, hist: Option<bool>) -> Result<JsValue, JsError> {
        let options = terrio::info::InfoOptions { statistics: stats.unwrap_or(false), histogram: hist.unwrap_or(false) };
        match &mut *self.inner.borrow_mut() {
            Inner::Raster(r) => {
                let info = terrio::info::lazy_raster_info(r, &options).map_err(js_err)?;
                to_js(&terrio::info::Info::Raster(Box::new(info)))
            }
            Inner::Vector(layers, driver) => {
                let ds = terrio::Dataset::Vector(terrio::VectorDataset::new(layers.clone(), *driver));
                to_js(&terrio::info::info(&ds, &options))
            }
        }
    }

    /// The STAC 1.1 Item of the raster at `location` (its URL or file name, which gives the item's
    /// default id and its asset's href). Options: id, datetime (needed unless the file records its
    /// time), startDatetime and endDatetime, collection, collectionUrl, properties, withProj, withRaster and withEo (which add
    /// those extensions), extensions, assetName, assetMediaType, assetRoles, stats ("exact", the
    /// default, "sample" or "none"), densifyGeom and geomPrecision.
    #[wasm_bindgen(js_name = stacItem)]
    pub fn stac_item(&self, location: &str, options: JsValue) -> Result<JsValue, JsError> {
        let options = stac_item::options(&options)?;
        match &mut *self.inner.borrow_mut() {
            Inner::Raster(r) => to_js(&terrio::stac_item::stac_item(r, location, &options).map_err(js_err)?),
            Inner::Vector(..) => Err(JsError::new("a STAC item describes a raster, not a vector dataset")),
        }
    }

    /// The raster width in pixels.
    #[wasm_bindgen(getter)]
    pub fn width(&self) -> Result<usize, JsError> {
        Ok(self.raster()?.width())
    }

    /// The raster height in pixels.
    #[wasm_bindgen(getter)]
    pub fn height(&self) -> Result<usize, JsError> {
        Ok(self.raster()?.height())
    }

    /// The number of raster bands.
    #[wasm_bindgen(getter)]
    pub fn count(&self) -> Result<usize, JsError> {
        Ok(self.raster()?.band_count())
    }

    /// The pixel type: `uint8`, `int16`, `float32`...
    #[wasm_bindgen(getter)]
    pub fn dtype(&self) -> Result<String, JsError> {
        Ok(self.raster()?.data_type().as_str().into())
    }

    /// The raster's nodata value, or `undefined`.
    #[wasm_bindgen(getter)]
    pub fn nodata(&self) -> Result<Option<f64>, JsError> {
        Ok(self.raster()?.nodata())
    }

    /// The CRS: `EPSG:xxxx` when its code is known, otherwise its WKT, or `undefined`. For vector
    /// datasets, the first layer's.
    #[wasm_bindgen(getter)]
    pub fn crs(&self) -> Option<String> {
        match &*self.inner.borrow() {
            Inner::Raster(r) => crs_string(&r.crs()),
            Inner::Vector(l, _) => l.first().and_then(|l| crs_string(&SpatialRef::from_layer(l))),
        }
    }

    /// The GDAL-style geotransform `[x_origin, pixel_width, 0, y_origin, 0, -pixel_height]`.
    #[wasm_bindgen(getter)]
    pub fn transform(&self) -> Result<Vec<f64>, JsError> {
        Ok(self.raster()?.geo_transform().to_vec())
    }

    /// The overview sizes `[[width, height], ...]`, largest first.
    #[wasm_bindgen(getter)]
    pub fn overviews(&self) -> Result<JsValue, JsError> {
        to_js(&self.raster()?.overviews())
    }

    /// The color table of band 1 as `[[r, g, b, a], ...]`, or `undefined` when the raster has none.
    #[wasm_bindgen(getter, js_name = colorTable)]
    pub fn color_table(&self) -> Result<JsValue, JsError> {
        let r = self.raster()?;
        let table = r.color_table();
        if table.is_empty() { Ok(JsValue::UNDEFINED) } else { to_js(&table) }
    }

    /// The color table of a one-based band (default 1) as `[[r, g, b, a], ...]`, or `undefined`
    /// when the band has none.
    #[wasm_bindgen(js_name = bandColorTable)]
    pub fn band_color_table(&self, band: Option<usize>) -> Result<JsValue, JsError> {
        let r = self.raster()?;
        let table = r.band_color_table(band.unwrap_or(1));
        if table.is_empty() { Ok(JsValue::UNDEFINED) } else { to_js(&table) }
    }

    /// Category names of a one-based band (default 1), indexed from 0.
    #[wasm_bindgen(js_name = bandCategories)]
    pub fn band_categories(&self, band: Option<usize>) -> Result<JsValue, JsError> {
        let r = self.raster()?;
        to_js(&r.band_categories(band.unwrap_or(1)))
    }

    /// The raster attribute table of a one-based band (default 1) in `gdalinfo -json`'s `rat`
    /// structure, or `undefined` when the band has none.
    #[wasm_bindgen(js_name = bandRat)]
    pub fn band_rat(&self, band: Option<usize>) -> Result<JsValue, JsError> {
        let r = self.raster()?;
        match r.band_rat(band.unwrap_or(1)).filter(|rat| !rat.is_empty()) {
            Some(rat) => to_js(&rat),
            None => Ok(JsValue::UNDEFINED),
        }
    }

    /// Reads a band (numbered from 1) as a typed array of its own type (`Float32Array`,
    /// `Uint8Array`...), row after row. `window` is `[col_off, row_off, width, height]` (in the
    /// overview's pixels with `overview`, numbered from 0); by default, the whole image.
    #[wasm_bindgen(js_name = readBand)]
    pub fn read_band(&self, band: usize, window: Option<Vec<u32>>, overview: Option<usize>) -> Result<JsValue, JsError> {
        let mut r = self.raster()?;
        let window = match window.as_deref() {
            Some(&[x, y, w, h]) => Window::new(x as usize, y as usize, w as usize, h as usize),
            Some(_) => return Err(JsError::new("window is [col_off, row_off, width, height]")),
            None => {
                let (w, h) = match overview {
                    None => (r.width(), r.height()),
                    Some(i) => r.overviews().get(i).copied().ok_or_else(|| JsError::new(&format!("no overview {i}")))?,
                };
                Window::full(w, h)
            }
        };
        let ds = r.read_window(window, &WindowOptions { bands: vec![band], overview }).map_err(js_err)?;
        Ok(typed_array(ds.raster.data))
    }

    /// Reads a window into an output of another size, as GDAL's `RasterIO` reads it
    /// (`gdal_translate -outsize`): from the overview it would choose, resampled with its kernels,
    /// invalid pixels (masked, nodata, transparent) carrying no weight. Returns a typed array of
    /// the raster's own type, band after band, row after row.
    ///
    /// Options: `size` (`[width, height]`, required), `bands` (from 1, all by default), `window`
    /// (`[colOff, rowOff, width, height]` in full-resolution pixels, possibly fractional; the
    /// whole raster by default), `resampling` (`nearest`, the default, `bilinear`, `cubic`,
    /// `cubicspline`, `lanczos`, `average`, `rms`, `mode`) and `overview` (`"AUTO"`, the
    /// default, `"AUTO-n"`, `"NONE"` or an overview number, as `gdal_translate -ovr`).
    #[wasm_bindgen(js_name = readResampled)]
    pub fn read_resampled(&self, options: JsValue) -> Result<JsValue, JsError> {
        let o = parse_options::<ResampledArgs>(&options)?.options().map_err(js_err)?;
        let ds = self.raster()?.read_resampled(&o).map_err(js_err)?;
        Ok(typed_array(ds.raster.data))
    }

    /// Reads the mask bands of the bands `readResampled` reads, with the same options, as GDAL's
    /// `GetMaskBand()->RasterIO()`: a `Uint8Array`, band after band, 0 for invalid pixels and 255
    /// for valid ones (or values between where a kernel resampled the mask). Bands with a nodata
    /// value are read for their masks: `readResampledWithMasks` reads both without reading twice.
    #[wasm_bindgen(js_name = readResampledMasks)]
    pub fn read_resampled_masks(&self, options: JsValue) -> Result<js_sys::Uint8Array, JsError> {
        let o = parse_options::<ResampledArgs>(&options)?.options().map_err(js_err)?;
        let masks = self.raster()?.read_resampled_masks(&o).map_err(js_err)?;
        Ok(js_sys::Uint8Array::from(&masks[..]))
    }

    /// Reads what `readResampled` and `readResampledMasks` read, at once (same options):
    /// `{ data, masks }`. Nodata masks are computed from the pixels read, rather than from a
    /// second read of their bands.
    #[wasm_bindgen(js_name = readResampledWithMasks)]
    pub fn read_resampled_with_masks(&self, options: JsValue) -> Result<JsValue, JsError> {
        let o = parse_options::<ResampledArgs>(&options)?.options().map_err(js_err)?;
        let (ds, masks) = self.raster()?.read_resampled_with_masks(&o).map_err(js_err)?;
        Ok(data_and_masks(ds.raster.data, &masks))
    }

    /// The vector layer names.
    #[wasm_bindgen(js_name = layerNames)]
    pub fn layer_names(&self) -> Result<Vec<String>, JsError> {
        Ok(self.layers()?.iter().map(|l| l.name.clone()).collect())
    }

    /// A vector layer: by name or position, the first by default.
    fn layer(&self, layer: &JsValue) -> Result<std::cell::Ref<'_, terrio::Layer>, JsError> {
        let layers = self.layers()?;
        let index = if let Some(name) = layer.as_string() {
            layers.iter().position(|l| l.name == name).ok_or_else(|| JsError::new(&format!("no layer named {name}")))?
        } else if let Some(i) = layer.as_f64() {
            if !i.is_finite() || i < 0.0 || i.fract() != 0.0 || i > usize::MAX as f64 {
                return Err(JsError::new(&format!("no layer {i}")));
            }
            Some(i as usize).filter(|&i| i < layers.len()).ok_or_else(|| JsError::new(&format!("no layer {i}")))?
        } else if layers.is_empty() {
            return Err(JsError::new("no layers"));
        } else {
            0
        };
        Ok(std::cell::Ref::map(layers, |l| &l[index]))
    }

    /// A vector layer (by name or position, the first by default) as a GeoJSON FeatureCollection
    /// object, in the layer's CRS.
    #[wasm_bindgen(js_name = toGeoJSON)]
    pub fn to_geojson(&self, layer: JsValue) -> Result<JsValue, JsError> {
        let l = self.resolved_layer(&layer)?;
        geojson::feature_collection(&l)
    }

    /// A vector layer (by name or position, the first by default) as an Arrow IPC stream, with
    /// its geometries in a GeoArrow column (and the CRS as PROJJSON in its metadata): read it
    /// with Apache Arrow JS (`tableFromIPC`), DuckDB-Wasm or GeoArrow-aware libraries.
    ///
    /// Options: `geometryEncoding` (`"wkb"`, the default, or `"geoarrow"` for the native
    /// encodings) and `coordinates` (`"separated"` or `"interleaved"`).
    #[wasm_bindgen(js_name = toArrowIPC)]
    pub fn to_arrow_ipc(&self, layer: JsValue, options: JsValue) -> Result<Vec<u8>, JsError> {
        let l = self.resolved_layer(&layer)?;
        #[cfg(not(feature = "parquet"))]
        {
            let _ = (l, options);
            Err(js_err(not_built("parquet")))
        }
        #[cfg(feature = "parquet")]
        {
            let get = |key: &str| -> Option<String> {
                if options.is_undefined() || options.is_null() {
                    return None;
                }
                js_sys::Reflect::get(&options, &JsValue::from_str(key)).ok()?.as_string()
            };
            let mut o = terrio::arrow::ArrowWriteOptions::default();
            if let Some(e) = get("geometryEncoding") {
                o.geometry_encoding = terrio::arrow::GeometryEncoding::parse(&e).map_err(js_err)?;
            }
            if let Some(c) = get("coordinates") {
                o.coordinates = terrio::arrow::CoordinateLayout::parse(&c).map_err(js_err)?;
            }
            terrio::arrow::to_ipc_stream(&l, &o).map_err(js_err)
        }
    }

    /// Writes the dataset in a format, to bytes: the format of `filename`'s extension, or
    /// `options.format`. Options: `format`, `tSrs` (reproject), and for vector datasets `layers`,
    /// `where`, `select`, `limit`, `nlt` (`ogr2ogr -nlt`: `PROMOTE_TO_MULTI`, `MULTIPOLYGON`...,
    /// or `NONE` to drop the geometries), `kmzResources` (files packed into a KMZ, such as icon
    /// images: `{ "icons/pin.png": Uint8Array }`) and `creationOptions` (layer creation options, as
    /// `terrio convert --lco` takes them: CSV `GEOMETRY` and `SEPARATOR`, GeoJSON `RFC7946`, XLSX
    /// `HEADER_STYLE`, GML `SRSNAME_FORMAT` and `COMPOUND_CURVE`, GeoParquet `COMPRESSION`
    /// (`ZSTD` is compressed with `zrip`, which writes levels outside -7 to 4, the default 9
    /// included, at the nearest), `COMPRESSION_LEVEL`, `ROW_GROUP_SIZE`, `GEOMETRY_ENCODING`,
    /// `SORT_BY_BBOX`, `GEOMETRY_NAME`, `WRITE_COVERING_BBOX` and `COVERING_BBOX_NAME`, FlatGeobuf
    /// `SPATIAL_INDEX`, `TITLE` and `DESCRIPTION`, vector tile `MAXZOOM`...; a name no writer of
    /// the output takes is an error, and outputs other than XLSX and vector tiles take both the CSV and
    /// the GeoJSON names, each for its own format only), for rasters `srcwin`, `overview`, `bands`, `compress`
    /// (GeoTIFF/COG: `NONE`, `LZW`, `DEFLATE`, `PACKBITS`, `ZSTD`, `LERC`, `LERC_DEFLATE`,
    /// `LERC_ZSTD`, `JXL`, `JPEG`), `tileSize` and `creationOptions` (GDAL's: `MAX_Z_ERROR`,
    /// `JPEG_QUALITY`, `PREDICTOR`, `BIGTIFF=YES|NO|IF_NEEDED|IF_SAFER`, `FORMAT=NC4` for netCDF, `FORMAT=ZARR_V3` for Zarr...),
    /// `overviews` (GeoTIFF factors such as `[2,4,8]`) and `overviewResampling`, or
    /// `overviewData` (GeoTIFF/COG overviews written as they are, from the largest:
    /// `[{ width, height, data }]`, `data` a typed array of the raster's type with every band,
    /// each level smaller than the one before; as GDAL's COG driver writes a source's existing
    /// overviews; a COG written from a GeoTIFF with overviews copies them as it does, unless
    /// `creationOptions` has `OVERVIEWS=IGNORE_EXISTING` or `NONE`), and `metadata` (GeoTIFF/COG dataset items set over the raster's own). Zarr
    /// stores come back as a zip archive of their files. Shapefile output requires
    /// `roads.shp.zip` (MIME `application/zip`); `.shp` alone is refused. The ZIP holds
    /// `.shp`, `.shx`, `.dbf`, `.cpg` and, when a CRS is present, `.prj`.
    /// GeoTIFF/COG preserve dataset masks for raster writes without tSrs; a masked raster with
    /// tSrs is refused because separate-mask reprojection is not implemented.
    /// Text over 254 UTF-8 bytes and unsupported DBF values are explicit errors.
    /// Vector GeoPackage option `preserveDeclaredGeometryType` retains the layer's
    /// declared geometry type, including Unknown, instead of inferring it.
    /// CityJSON output: `cityjsonVersion` is "1.1" or "2.0" (the default).
    /// CityGML output: `citygmlVersion` is "2.0" or "3.0" (the default).
    #[wasm_bindgen(js_name = toBytes)]
    pub fn to_bytes(&self, filename: &str, options: JsValue) -> Result<Vec<u8>, JsError> {
        let resources = kmz_resources(&options)?;
        let supplied = overview_data(&options)?;
        // Without the resource bytes and overview pixels, which JSON would write one entry per value.
        let o: WriteOptions = parse_options(&without_key(&without_key(&options, "kmzResources")?, "overviewData")?)?;
        let transform_options = TransformOptions {
            allow_ballpark: o.allow_ballpark,
            only_best: o.only_best,
            promote_to_3d: o.promote_to_3d,
            ..Default::default()
        };
        let t_srs = o.t_srs.as_deref().map(SpatialRef::parse_literal).transpose().map_err(js_err)?;
        match &mut *self.inner.borrow_mut() {
            Inner::Raster(r) => {
                if o.layers.is_some()
                    || o.r#where.is_some()
                    || o.select.is_some()
                    || o.limit.is_some()
                    || o.nlt.is_some()
                    || !resources.is_empty()
                    || o.preserve_declared_geometry_type
                    || o.preserve_fid
                    || o.cityjson_version.is_some()
                    || o.citygml_version.is_some()
                    || o.citygml_lod0_surface.is_some()
                {
                    return Err(JsError::new(
                        "layers, where, select, limit, nlt, kmzResources, cityjsonVersion, citygmlVersion, preserveDeclaredGeometryType and preserveFid apply to vector datasets",
                    ));
                }
                let driver = o
                    .format
                    .as_deref()
                    .map(|f| RasterDriver::from_name(f).ok_or_else(|| JsError::new(&format!("unknown raster format '{f}'"))))
                    .transpose()?;
                let window = match (o.srcwin, o.overview) {
                    (Some([x, y, w, h]), _) => Window::new(x, y, w, h),
                    (None, Some(i)) => {
                        let (w, h) = r.overviews().get(i).copied().ok_or_else(|| JsError::new(&format!("no overview {i}")))?;
                        Window::full(w, h)
                    }
                    (None, None) => Window::full(r.width(), r.height()),
                };
                // The whole raster as it is, which a COG gives the overviews the source has.
                let whole = o.srcwin.is_none() && o.overview.is_none() && o.bands.is_none() && t_srs.is_none();
                let opts = WindowOptions { bands: o.bands.unwrap_or_default(), overview: o.overview };
                if t_srs.is_some() && r.has_mask() {
                    return Err(JsError::new("reprojected toBytes does not preserve dataset masks; use an explicit alpha band"));
                }
                let mut mask_options = RasterWriteOptions { driver, ..Default::default() };
                r.prepare_output_mask(filename, &mut mask_options, window, o.overview).map_err(js_err)?;
                let mask = mask_options.mask;
                let mut ds = r.read_window(window, &opts).map_err(js_err)?;
                if opts.overview.is_none() && opts.bands.is_empty() && window == Window::full(r.width(), r.height()) {
                    ds.raster.metadata = r.metadata();
                }
                if let Some(dst) = t_srs {
                    let o = terrio::ops::warp::WarpOptions {
                        dst_srs: Some(dst),
                        transform_options: transform_options.clone(),
                        ..Default::default()
                    };
                    ds = terrio::ops::warp::warp(&[&ds], &o).map_err(js_err)?;
                }
                let mut creation_options: Vec<(String, String)> = creation_option_pairs(o.creation_options)?;
                creation_options.extend(o.minzoom.map(|z| ("MINZOOM".to_string(), z.to_string())));
                creation_options.extend(o.maxzoom.map(|z| ("MAXZOOM".to_string(), z.to_string())));
                let mut options = RasterWriteOptions {
                    driver,
                    compression: o.compress,
                    tile_size: o.tile_size,
                    mask: None,
                    creation_options,
                    overviews: o.overviews,
                    overview_resampling: o.overview_resampling,
                    overview_data: supplied,
                    metadata: o.metadata.unwrap_or_default().into_iter().collect(),
                    ..Default::default()
                };
                // A COG written from a GeoTIFF with overviews copies them, as GDAL's COG driver does.
                // Check before attaching the source's own mask so `copy_decision` does not mistake
                // it for a caller-supplied destination mask (which would decline even `OVERVIEW_COUNT=0`).
                if whole && options.overviews.is_empty() && options.overview_data.is_empty() {
                    options = r.with_copied_overviews(filename, &options).map_err(js_err)?;
                }
                options.mask = mask;
                terrio::memory::write_raster_bytes(&ds, filename, &options).map_err(js_err)
            }
            Inner::Vector(layers, _) => {
                let driver = o
                    .format
                    .as_deref()
                    .map(|f| VectorDriver::from_name(f).ok_or_else(|| JsError::new(&format!("unknown vector format '{f}'"))))
                    .transpose()?;
                if o.srcwin.is_some()
                    || o.overview.is_some()
                    || o.bands.is_some()
                    || o.compress.is_some()
                    || o.tile_size.is_some()
                    || !supplied.is_empty()
                    || o.metadata.is_some()
                {
                    return Err(JsError::new("srcwin, overview, bands, compress, tileSize, overviewData and metadata apply to rasters"));
                }
                let chosen: Vec<Layer> = match &o.layers {
                    Some(names) => layers.iter().filter(|l| names.contains(&l.name)).cloned().collect(),
                    None => layers.clone(),
                };
                let translate = VectorTranslateOptions {
                    where_clause: o.r#where,
                    select: o.select,
                    limit: o.limit,
                    geometry_type: o
                        .nlt
                        .as_deref()
                        .map(terrio::ops::vector_filter::GeometryConversion::parse)
                        .transpose()
                        .map_err(js_err)?,
                    dst_srs: t_srs,
                    transform_options,
                    ..Default::default()
                };
                let out = terrio::ops::vector_filter::translate(&chosen, &translate).map_err(js_err)?;
                let mut options = VectorWriteOptions {
                    driver,
                    preserve_declared_geometry_type: o.preserve_declared_geometry_type,
                    preserve_fid: o.preserve_fid,
                    ..Default::default()
                };
                options.tiles.min_zoom = o.minzoom;
                options.tiles.max_zoom = o.maxzoom;
                options.cityjson_version = o.cityjson_version.as_deref().map(str::parse).transpose().map_err(js_err)?;
                options.citygml_version = o.citygml_version.as_deref().map(str::parse).transpose().map_err(js_err)?;
                options.citygml_lod0_surface = o.citygml_lod0_surface.as_deref().map(str::parse).transpose().map_err(js_err)?;
                options.kmz.resources = resources;
                if let [layer] = &chosen[..] {
                    options.parquet.list_types = self.list_types.get(&layer.name).cloned().unwrap_or_default();
                }
                options.set_creation_options(filename, creation_option_pairs(o.creation_options)?).map_err(js_err)?;
                // A KML or KMZ output holds the shared styles; elsewhere each feature gets its style.
                let output = options.driver.or_else(|| VectorDriver::for_extension(filename));
                let out = if output.is_some_and(|d| d.holds_style_table()) {
                    options.style_table = self.style_table.as_ref().clone();
                    out
                } else {
                    resolve_styles(out, &self.style_table)
                };
                terrio::memory::write_vector_bytes(&out, filename, &options).map_err(js_err)
            }
        }
    }
}

/// CRS backend for `terrio-js`: routes through `terrio::crs` so terrio's host hooks run and
/// CRS warnings land in `terrio::warnings` alongside driver warnings.
struct TerrioCrs;

impl terrio_crs_js_bindings::CrsBackend for TerrioCrs {
    type Transformer = Transformer;
    type Error = terrio::Error;

    fn parse_literal(crs: &str) -> Result<terrio_crs_js_bindings::SpatialRef, Self::Error> {
        SpatialRef::parse_literal(crs).map(Into::into)
    }

    fn transformer(
        src: &terrio_crs_js_bindings::SpatialRef,
        dst: &terrio_crs_js_bindings::SpatialRef,
        opts: &terrio_crs_js_bindings::TransformOptions,
    ) -> Result<Self::Transformer, Self::Error> {
        let src = SpatialRef::from(src.clone());
        let dst = SpatialRef::from(dst.clone());
        let opts = TransformOptions::from(opts.clone());
        Transformer::with_options(&src, &dst, &opts)
    }

    fn transform(t: &Self::Transformer, x: f64, y: f64) -> Result<(f64, f64), Self::Error> {
        t.transform(x, y)
    }

    fn transform_3d(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<(f64, f64, f64), Self::Error> {
        t.transform_3d(x, y, z)
    }

    fn operation_at(
        t: &Self::Transformer,
        x: f64,
        y: f64,
        z: f64,
    ) -> Result<Option<terrio_crs_js_bindings::CoordinateOperation>, Self::Error> {
        t.operation_at(x, y, z)
    }

    fn best_operation_grids_at(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<Vec<terrio_crs_js_bindings::GridUse>, Self::Error> {
        t.best_operation_grids_at(x, y, z)
    }

    fn best_operation_grids_3d_at(
        t: &Self::Transformer,
        x: f64,
        y: f64,
        z: f64,
    ) -> Result<Vec<terrio_crs_js_bindings::GridUse>, Self::Error> {
        t.best_operation_grids_3d_at(x, y, z)
    }

    fn register_grid(name: &str, bytes: Vec<u8>) {
        terrio::crs::register_grid(name, bytes);
    }

    fn list_crs(query: &terrio_crs_js_bindings::CrsQuery) -> Vec<terrio_crs_js_bindings::CrsEntry> {
        terrio::crs::list_crs(query)
    }

    fn is_same_definitions(a: &str, b: &str, ignore_axis_order: bool) -> Result<bool, Self::Error> {
        SpatialRef::is_same_definitions(a, b, ignore_axis_order)
    }

    fn take_warnings() -> Vec<String> {
        terrio::warnings::take()
    }

    fn map_error(e: Self::Error) -> JsError {
        js_err(e)
    }
}

/// Rasters gathered into one netCDF-4 file, each in its group: `add` them, then `toBytes`.
///
/// ```js
/// const nc = new NetcdfGroups();
/// nc.add("/terrain/dem", dem);
/// nc.add("/terrain/slope", slope);
/// const bytes = nc.toBytes({ COMPRESS: "DEFLATE" }); // read back as NETCDF:"x.nc":/terrain/slope/Band1
/// ```
#[wasm_bindgen]
#[derive(Default)]
pub struct NetcdfGroups {
    rasters: Vec<(String, RasterDataset)>,
}

#[wasm_bindgen]
impl NetcdfGroups {
    /// An empty set of groups.
    #[wasm_bindgen(constructor)]
    pub fn new() -> NetcdfGroups {
        NetcdfGroups::default()
    }

    /// Adds a raster in a group: a path such as `/terrain/dem` (groups are created as needed), or
    /// `/` for the root group. The raster is read whole.
    pub fn add(&mut self, group: &str, dataset: &Dataset) -> Result<(), JsError> {
        let ds = dataset.raster()?.read().map_err(js_err)?;
        self.rasters.push((group.to_string(), ds));
        Ok(())
    }

    /// The number of rasters added.
    #[wasm_bindgen(getter)]
    pub fn length(&self) -> usize {
        self.rasters.len()
    }

    /// Encodes the rasters as one netCDF-4 file, with netCDF creation options as GDAL names them
    /// (`FORMAT`, `COMPRESS`, `ZLEVEL`, `CHUNKING`).
    #[wasm_bindgen(js_name = toBytes)]
    pub fn to_bytes(&self, creation_options: JsValue) -> Result<Vec<u8>, JsError> {
        let co: HashMap<String, serde_json::Value> = parse_options(&creation_options)?;
        let options = RasterWriteOptions {
            creation_options: co.into_iter().map(|(k, v)| (k, v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).collect(),
            ..Default::default()
        };
        let refs: Vec<(&str, &RasterDataset)> = self.rasters.iter().map(|(g, ds)| (g.as_str(), ds)).collect();
        terrio::memory::write_netcdf_groups_bytes(&refs, &options).map_err(js_err)
    }
}

/// Transforms coordinates between two CRSs (`EPSG:4326`, `EPSG:4326+5773`, WKT or PROJ
/// strings), x (longitude) first. Returns `[xs, ys]` as two `Float64Array`s, or `[xs, ys, zs]`
/// when `zs` are given. For geocentric CRSs these are Cartesian Z ordinates; use
/// all three arrays to retain XYZ (the 2D call uses input Z=0 and drops output Z).
/// Options: `sCoordEpoch` and `tCoordEpoch`, the coordinate epochs of time-dependent
/// transformations. Datum shift grids are used once registered with `registerGrid`.
#[wasm_bindgen(js_name = transformPoints)]
pub fn transform_points(
    xs: Vec<f64>,
    ys: Vec<f64>,
    src_crs: &str,
    dst_crs: &str,
    zs: Option<Vec<f64>>,
    options: JsValue,
) -> Result<js_sys::Array, JsError> {
    terrio_crs_js_bindings::transform_points::<TerrioCrs>(xs, ys, src_crs, dst_crs, zs, options)
}

/// Makes a datum shift or geoid grid (NTv2 `.gsb`, GTX, or a PROJ GeoTIFF grid from
/// https://cdn.proj.org such as `us_noaa_conus.tif`) available under its name, from its bytes,
/// for the transformations that use it.
#[wasm_bindgen(js_name = registerGrid)]
pub fn register_grid(name: &str, bytes: Vec<u8>) {
    terrio_crs_js_bindings::register_grid::<TerrioCrs>(name, bytes);
}

/// The coordinate operation used at `(x, y, z)` (`{ name, accuracy, grids, ballpark }`), as
/// PROJ's `proj_trans_get_last_used_operation` reports it, or `undefined` between CRSs of one
/// datum without a vertical change. Accepts the same options as `transformPoints`.
#[wasm_bindgen(js_name = operationAt)]
pub fn operation_at(x: f64, y: f64, src_crs: &str, dst_crs: &str, z: Option<f64>, options: JsValue) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::operation_at::<TerrioCrs>(x, y, src_crs, dst_crs, z, options)
}

/// The grids the best horizontal/vertical operation at `(x, y, z)` needs (missing ones included),
/// with where to download them (`[{ name, url, direct_download, open_license, available,
/// optional }]`), as PROJ's `proj_coordoperation_get_grid_used` reports them. Ignores
/// `allowBallpark` and `onlyBest` so callers sharing a `transformPoints` options object can
/// discover missing grids before registering them.
#[wasm_bindgen(js_name = bestOperationGridsAt)]
pub fn best_operation_grids_at(x: f64, y: f64, src_crs: &str, dst_crs: &str, z: Option<f64>, options: JsValue) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::best_operation_grids_at::<TerrioCrs>(x, y, src_crs, dst_crs, z, options)
}

/// The grids the best 3D operation at `(x, y, z)` needs (missing ones included), including geoid
/// models and horizontal routes through a geoid model's CRS. Ignores `allowBallpark` and
/// `onlyBest` so missing grids can be discovered before registration.
#[wasm_bindgen(js_name = bestOperationGrids3dAt)]
pub fn best_operation_grids_3d_at(
    x: f64,
    y: f64,
    src_crs: &str,
    dst_crs: &str,
    z: Option<f64>,
    options: JsValue,
) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::best_operation_grids_3d_at::<TerrioCrs>(x, y, src_crs, dst_crs, z, options)
}

/// Describes a CRS: `{ epsg, esri, authority, name, geographic, geocentric, wkt }` (`esri`: the
/// ESRI code of a CRS without EPSG code; `authority`: `["EPSG", 4326]`).
#[wasm_bindgen(js_name = describeCrs)]
pub fn describe_crs(crs: &str) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::describe_crs::<TerrioCrs>(crs)
}

/// The CRSs of the registries terrio carries (EPSG, ESRI and IAU_2015), for searchable CRS
/// pickers, as GDAL's `OSRGetCRSInfoListFromDatabase` describes them (PROJ 9.9.1's database, EPSG
/// v13.108): `[{ authority, code, name, kind, deprecated, replaced_by, area_name, bounds,
/// projection_method, celestial_body }]`, in order of authority and code, `bounds` being `[west,
/// south, east, north]` in degrees and `replaced_by` the codes of the CRSs that replace a
/// deprecated EPSG CRS (`[5105]` for EPSG:4855). `` `${authority}:${code}` `` is a CRS the
/// other functions take. A deprecated code gives its own CRS, as PROJ does; for GDAL's default
/// (`OSR_USE_NON_DEPRECATED=YES`), pass the code of a single replacement instead.
///
/// `text`: words each CRS must match, whatever their case: in the name, or beginning the code or
/// `AUTHORITY:CODE` (`"Albers"`, `"3577"`, `"EPSG:3577"`); every CRS when `undefined`. Options:
/// `authority` (`"EPSG"`, `"ESRI"`, `"IAU_2015"`, or an array), `kind` (`"geographic_2d"`,
/// `"geographic_3d"`, `"geocentric"`, `"projected"`, `"vertical"`, `"compound"`, `"other"`, or an
/// array) and `includeDeprecated`.
#[wasm_bindgen(js_name = listCrs)]
pub fn list_crs(text: Option<String>, options: JsValue) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::list_crs::<TerrioCrs>(text, options)
}

/// The PROJJSON v0.7 of a CRS; throws for a CRS it would describe wrongly.
#[wasm_bindgen(js_name = crsToProjjson)]
pub fn crs_to_projjson(crs: &str) -> Result<String, JsError> {
    terrio_crs_js_bindings::crs_to_projjson::<TerrioCrs>(crs)
}

/// The PROJ string of a CRS as PROJ 9.9.1 writes it (`projinfo -o PROJ`), `undefined` for a CRS
/// PROJ has none for (an engineering CRS). Like PROJ's, it leaves out the datum transformation of
/// an EPSG CRS: keep the code or WKT to keep the CRS.
#[wasm_bindgen(js_name = crsToProj4)]
pub fn crs_to_proj4(crs: &str) -> Result<Option<String>, JsError> {
    terrio_crs_js_bindings::crs_to_proj4::<TerrioCrs>(crs)
}

/// The PROJ string GDAL 3.13.3 writes for a CRS (`OSRExportToProj4`): `crsToProj4`'s without
/// `+type=crs`, and for an EPSG or ESRI code (or a WKT whose root names one) with what GDAL adds:
/// the datum transformation to WGS 84 as `+towgs84`, where PROJ finds a single one for the CRS's
/// area of use, and a compound CRS's geoid model as `+geoidgrids` and `+geoid_crs`. A WKT with a
/// datum shift of its own keeps it. `docs/crs.md` lists where it differs from GDAL (a PROJJSON,
/// `+init=epsg:N`, compound CRSs given by a definition). `undefined` where `crsToProj4` is.
#[wasm_bindgen(js_name = crsToProj4Gdal)]
pub fn crs_to_proj4_gdal(crs: &str) -> Result<Option<String>, JsError> {
    terrio_crs_js_bindings::crs_to_proj4_gdal::<TerrioCrs>(crs)
}

/// The WKT 1 of a CRS without GDAL's `EXTENSION["PROJ4", ...]`, for formats whose readers ignore
/// it (a `.prj` file), as PROJ 9.9.1 exports `WKT1_GDAL`; `undefined` where WKT 1 needs the
/// extension (a datum grid) or PROJ writes no WKT 1 (a geographic 3D CRS).
#[wasm_bindgen(js_name = crsToWkt1Strict)]
pub fn crs_to_wkt1_strict(crs: &str) -> Result<Option<String>, JsError> {
    terrio_crs_js_bindings::crs_to_wkt1_strict::<TerrioCrs>(crs)
}

/// Whether two CRS definitions describe the same coordinate reference system, matching GDAL 3.12.1's
/// `OSRIsSameEx` (`ignoreAxisOrder` defaults to `false`).
#[wasm_bindgen(js_name = crsEquals)]
pub fn crs_equals(a: &str, b: &str, ignore_axis_order: Option<bool>) -> Result<bool, JsError> {
    terrio_crs_js_bindings::crs_equals::<TerrioCrs>(a, b, ignore_axis_order)
}

/// The formats terrio reads and writes: `[{ name, long_name, kind, extensions, read, write }]`.
/// In WebAssembly, only the formats with in-memory codecs can be used (see the README).
#[wasm_bindgen]
pub fn drivers() -> Result<JsValue, JsError> {
    to_js(&terrio::formats::all_drivers())
}

/// The version of terrio.
#[wasm_bindgen]
pub fn version() -> String {
    terrio::VERSION.into()
}

/// What this module has: `{ build, features, threads }`, `build` being `"terrio-js"` (every
/// format), `"terrio-js/threads"` (every format, with `initThreadPool`), `"terrio-js/memory64"`
/// (every format, with 64-bit memory, up to 16 GB) or `"terrio-js/core"`,
/// `features` the optional formats built in (`jp2`, `netcdf-hdf5`, `pointcloud`, `parquet`...),
/// `threads` the threads work runs on (1 until `initThreadPool` has started more), and `memory`
/// the bytes of the module's memory now.
#[wasm_bindgen]
pub fn features() -> Result<JsValue, JsError> {
    let built: Vec<&str> = FEATURES.iter().filter(|(_, on)| *on).map(|(f, _)| *f).collect();
    #[cfg(feature = "threads")]
    let threads = threads::pool_size().max(1);
    #[cfg(not(feature = "threads"))]
    let threads = 1;
    let memory = js_sys::Reflect::get(&wasm_bindgen::memory(), &JsValue::from_str("buffer"))
        .and_then(|b| js_sys::Reflect::get(&b, &JsValue::from_str("byteLength")))
        .ok()
        .and_then(|n| n.as_f64())
        .unwrap_or(0.0);
    to_js(&serde_json::json!({ "build": BUILD, "features": built, "threads": threads, "memory": memory }))
}

/// The most bytes of decoded GeoTIFF/COG, GRIB and Zarr chunks the block cache keeps (GDAL's
/// `GDALGetCacheMax64`): 64 MiB, since a module reads no environment variables; 0 means the cache
/// is off.
#[wasm_bindgen(js_name = blockCacheMax)]
pub fn block_cache_max() -> f64 {
    terrio::block_cache::max_bytes() as f64
}

/// Sets the most bytes the block cache keeps (GDAL's `GDALSetCacheMax64`); 0 turns it off. `bytes`
/// must be an integer from 0 to `Number.MAX_SAFE_INTEGER`.
#[wasm_bindgen(js_name = setBlockCacheMax)]
pub fn set_block_cache_max(bytes: f64) -> Result<(), JsError> {
    if !bytes.is_finite() || bytes < 0.0 || bytes.fract() != 0.0 || bytes > 9_007_199_254_740_991.0 {
        return Err(JsError::new(&format!("setBlockCacheMax: bytes must be an integer from 0 to Number.MAX_SAFE_INTEGER, not {bytes}")));
    }
    terrio::block_cache::set_max_bytes(bytes as u64);
    Ok(())
}

/// Empties the block cache of decoded GeoTIFF/COG, GRIB and Zarr chunks, giving its memory back.
#[wasm_bindgen(js_name = clearBlockCache)]
pub fn clear_block_cache() {
    terrio::block_cache::clear();
}

/// Point clouds, which this build leaves out: the functions say so.
#[cfg(not(feature = "pointcloud"))]
mod no_pointcloud {
    use super::*;

    /// Point clouds are in the full module, `terrio-js`.
    #[wasm_bindgen(js_name = openPoints)]
    pub fn open_points(_bytes: Vec<u8>, _filename: &str) -> Result<JsValue, JsError> {
        Err(js_err(not_built("pointcloud")))
    }

    /// Point clouds are in the full module, `terrio-js`.
    #[wasm_bindgen(js_name = readPoints)]
    pub fn read_points(_bytes: Vec<u8>, _filename: &str, _options: JsValue) -> Result<JsValue, JsError> {
        Err(js_err(not_built("pointcloud")))
    }

    /// Point clouds are in the full module, `terrio-js`.
    #[wasm_bindgen(js_name = pointsFromArrays)]
    pub fn points_from_arrays(_arrays: &js_sys::Object, _crs: Option<String>) -> Result<JsValue, JsError> {
        Err(js_err(not_built("pointcloud")))
    }
}

/// The random bytes `getrandom` is asked for in the memory64 module, where it has no backend of
/// its own (it seeds `ahash`'s hash maps): `crypto.getRandomValues`, 64 KiB at a time.
#[cfg(target_arch = "wasm64")]
mod getrandom_custom {
    use wasm_bindgen::{JsCast, JsValue};

    /// # Safety
    /// `dest` is valid for writes of `len` bytes, as getrandom guarantees.
    #[unsafe(no_mangle)]
    unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
        let crypto = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("crypto")).map_err(|_| getrandom::Error::UNSUPPORTED)?;
        let fill: js_sys::Function = js_sys::Reflect::get(&crypto, &JsValue::from_str("getRandomValues"))
            .ok()
            .and_then(|f| f.dyn_into().ok())
            .ok_or(getrandom::Error::UNSUPPORTED)?;
        let mut done = 0;
        while done < len {
            let n = (len - done).min(65536);
            let buf = js_sys::Uint8Array::new_with_length(n as u32);
            fill.call1(&crypto, &buf).map_err(|_| getrandom::Error::UNSUPPORTED)?;
            // SAFETY: `done + n <= len` bytes of `dest` are writable.
            buf.copy_to(unsafe { std::slice::from_raw_parts_mut(dest.add(done), n) });
            done += n;
        }
        Ok(())
    }
}

/// Take coordinate-operation and driver warnings recorded since the previous call.
#[wasm_bindgen(js_name = takeWarnings)]
pub fn take_warnings() -> js_sys::Array {
    terrio_crs_js_bindings::take_warnings::<TerrioCrs>()
}
