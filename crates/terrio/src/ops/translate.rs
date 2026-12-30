// SPDX-FileCopyrightText: Copyright (c) 1998, 2001, 2002, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2015, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2015, Faza Mahamood
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     apps/gdal_translate_lib.cpp
//     frmts/vrt/vrtsources.cpp (VRTSimpleSource::GetSrcDstWindow)
//     frmts/vrt/vrtdataset.cpp (VRTDataset::BuildVirtualOverviews)

//! Subsetting, resizing, rescaling and type conversion: an equivalent of `gdal_translate`.
//!
//! As in GDAL, the output is a window of the source (`srcwin`, or `projwin` in georeferenced
//! coordinates) read into an output of the same or another size, band by band, through the
//! windowing of VRT sources, the window being part of its raster rather than a source's
//! rectangles: kernels and areas reach the pixels around it. A window read at its own size is
//! copied pixel for pixel only on whole-pixel offsets, or by nearest neighbour from the pixel
//! holding each output pixel's centre; at a fractional offset it is resampled there by its
//! method, whether the raster is read whole or by window. Values are then optionally rescaled
//! and converted to the output type with GDAL's rounding and clamping.

use super::Ct as Transformer;
use super::overview::OverviewSelection;
use super::vrt::SourceRead;
use super::warp::KernelVersion;
use super::{Grid, Resampling, convert_value, type_range};
use crate::crs::SpatialRef;
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Error, LazyRaster, RasterDataset, ResampledReadOptions, Result};

/// An input opened by the translate policy, preserving lazy window reads where available.
pub enum OpenedRaster {
    /// A raster read by window.
    Lazy(LazyRaster),
    /// A raster decoded whole after the lazy reader refused it.
    Whole(Box<RasterDataset>),
}

impl OpenedRaster {
    /// The raster as a [`LazyRaster`]: a raster decoded whole is held in memory.
    pub fn into_lazy(self) -> LazyRaster {
        match self {
            Self::Lazy(src) => src,
            Self::Whole(src) => LazyRaster::from(*src),
        }
    }

    fn translate(self, options: &TranslateOptions, overview: OverviewSelection) -> Result<RasterDataset> {
        match self {
            Self::Lazy(mut src) => translate_lazy(&mut src, options, overview),
            Self::Whole(src) => translate_with_overview(&src, options, overview),
        }
    }
}

/// Translates a path using lazy window/overview reads, with a whole-read fallback when needed.
/// Uses the shared policy of `terrio translate`. Invalid arguments, HTTP failures,
/// resource refusals and missing local files are terminal. Explicit overview levels
/// need a lazy reader and are refused before a whole-read fallback.
///
/// # Errors
///
/// Returns input-opening errors or errors from [`translate_lazy`] or [`translate`].
pub fn translate_path(path: &str, options: &TranslateOptions, overview: OverviewSelection) -> Result<RasterDataset> {
    open_path(path, overview)?.translate(options, overview)
}

/// [`translate_path`], streaming the destination when [`translate_lazy_to_file`] can do so.
///
/// # Errors
///
/// Returns input-opening, translation or destination-writing errors.
pub fn translate_path_to_file(
    source: &str,
    options: &TranslateOptions,
    overview: OverviewSelection,
    destination: &str,
    write_options: &crate::RasterWriteOptions,
) -> Result<()> {
    match open_path(source, overview)? {
        OpenedRaster::Lazy(mut src) => translate_lazy_to_file(&mut src, options, overview, destination, write_options),
        OpenedRaster::Whole(src) => translate_whole_to_file(&src, source, options, overview, destination, write_options).map(drop),
    }
}

/// [`translate_path`], its output also written to `destination` as [`translate_path_to_file`]
/// writes it. The source is read once: see [`translate_lazy_and_write`].
///
/// # Errors
///
/// As [`translate_path_to_file`].
pub fn translate_path_and_write(
    source: &str,
    options: &TranslateOptions,
    overview: OverviewSelection,
    destination: &str,
    write_options: &crate::RasterWriteOptions,
) -> Result<RasterDataset> {
    match open_path(source, overview)? {
        OpenedRaster::Lazy(mut src) => translate_lazy_and_write(&mut src, options, overview, destination, write_options),
        OpenedRaster::Whole(src) => translate_whole_to_file(&src, source, options, overview, destination, write_options),
    }
}

/// Translates a raster decoded whole, writes the output to `path` and returns it.
fn translate_whole_to_file(
    src: &RasterDataset,
    source_path: &str,
    o: &TranslateOptions,
    overview: OverviewSelection,
    path: &str,
    options: &crate::RasterWriteOptions,
) -> Result<RasterDataset> {
    let mut options = options.clone();
    if o.assign_ullr.is_none() {
        crate::drivers::common::keep_unreferenced(&mut options, path, src.geotransform_present.unwrap_or(true));
    }
    options.keep_source_mask(path, &[source_path]);
    let out = translate_with_overview(src, o, overview)?;
    crate::write_raster_dataset(&out, path, &options)?;
    Ok(out)
}

/// Translates owned input bytes, sharing them with the lazy reader without a second input copy.
/// A TIFF the lazy reader refuses may be decoded whole. The same terminal-error and explicit
/// overview policy as [`translate_path`] applies before that fallback. Non-TIFF bytes are
/// decoded in memory by the initial opener and do not get a second whole-read attempt:
/// a GDAL-only non-TIFF file may therefore translate by path but fail from bytes.
///
/// # Errors
///
/// Returns input-opening errors or errors from [`translate_lazy`] or [`translate`].
pub fn translate_bytes(bytes: Vec<u8>, name: &str, options: &TranslateOptions, overview: OverviewSelection) -> Result<RasterDataset> {
    open_bytes(bytes, name, overview)?.translate(options, overview)
}

/// Whether a failed lazy open must not be retried as a whole read.
fn terminal_open_error(error: &Error, name: &str) -> bool {
    matches!(error, Error::InvalidArgument(_) | Error::Http(_) | Error::Tls(_))
        || matches!(error, Error::Io(e) if crate::error::is_http_io(e))
        || error.is_resource_refusal()
        || matches!(error, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound && !crate::vfs::is_gdal_name(name))
}

/// A missing plain local input reads as `info` reports it, not as the bare OS error. An input that
/// exists keeps its error: the `NotFound` then came from a file it needs, such as a sidecar.
fn missing_local_file(error: Error, path: &str) -> Error {
    match error {
        Error::Io(e)
            if e.kind() == std::io::ErrorKind::NotFound && !crate::vfs::is_gdal_name(path) && !std::path::Path::new(path).exists() =>
        {
            Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("'{path}' does not exist")))
        }
        other => other,
    }
}

/// Refuses a stored-level selector before allocating a whole raster.
fn require_whole_read(overview: OverviewSelection, name: &str, cause: Option<&Error>) -> Result<()> {
    if matches!(overview, OverviewSelection::Level(_) | OverviewSelection::AutoOffset(1..)) {
        let cause = cause.map(|e| format!(" ({})", crate::vsi::listing::redact_url(&e.to_string()))).unwrap_or_default();
        return Err(Error::Unsupported(format!(
            "overview needs a raster read by window; '{}' is read whole{cause}",
            crate::vsi::listing::redact_url(name)
        )));
    }
    Ok(())
}

/// Opens a raster to read by window, as `terrio translate` does: lazily, or whole (as
/// [`crate::open_raster`] reads it) when the lazy reader refuses it or the path is a `GDAL:` path,
/// in any case. Invalid arguments, HTTP and TLS failures, resource refusals and missing local files
/// are returned without a whole read. [`crate::memory::open_raster_lazy_bytes_or_whole`] is its
/// counterpart for a file's bytes.
///
/// # Errors
///
/// The lazy reader's terminal errors, or [`crate::open_raster`]'s after a fallback.
pub fn open_raster_lazy_or_whole(path: &str) -> Result<OpenedRaster> {
    open_path(path, OverviewSelection::Auto)
}

pub(crate) fn open_path(path: &str, overview: OverviewSelection) -> Result<OpenedRaster> {
    let cause = if path.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("gdal:")) {
        None
    } else {
        match crate::open_raster_lazy(path) {
            Ok(src) => return Ok(OpenedRaster::Lazy(src)),
            Err(error) if terminal_open_error(&error, path) => return Err(missing_local_file(error, path)),
            Err(error) => Some(error),
        }
    };
    require_whole_read(overview, path, cause.as_ref())?;
    crate::open_raster(path).map(|src| OpenedRaster::Whole(Box::new(src)))
}

/// Shared byte-opening policy, also used by the legacy memory entry point.
pub(crate) fn open_bytes(bytes: Vec<u8>, name: &str, overview: OverviewSelection) -> Result<OpenedRaster> {
    if crate::tiles::archive_kind(name).is_some() || !crate::memory::codec::is_tiff(&bytes) {
        return match crate::memory::open_raster_lazy_bytes(bytes, name) {
            Ok(src) => Ok(OpenedRaster::Lazy(src)),
            Err(error) if terminal_open_error(&error, name) => Err(error),
            Err(error) => {
                require_whole_read(overview, name, Some(&error))?;
                Err(error)
            }
        };
    }
    crate::formats::check_allowed_bytes(name, &bytes, Some(crate::formats::Kind::Raster))?;
    let shared = std::sync::Arc::new(bytes);
    let cause = match LazyRaster::from_tiff_shared_bytes(shared.clone()) {
        Ok(Some(src)) => return Ok(OpenedRaster::Lazy(src)),
        Err(error) if terminal_open_error(&error, name) => return Err(error),
        Err(error) => Some(error),
        Ok(None) => None,
    };
    require_whole_read(overview, name, cause.as_ref())?;
    // The failed reader has dropped its reference; take back the original owned input.
    let bytes = std::sync::Arc::unwrap_or_clone(shared);
    crate::memory::open_raster_bytes(bytes, name).map(|src| OpenedRaster::Whole(Box::new(src)))
}

/// An output dimension: pixels or a percentage of the source window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Size {
    /// A number of pixels; 0 keeps the aspect ratio of the other dimension.
    Pixels(usize),
    /// A percentage of the source window.
    Percent(f64),
}

impl Size {
    /// Parses `512` or `50%`.
    pub fn parse(s: &str) -> Result<Self> {
        let bad = || Error::InvalidArgument(format!("invalid size '{s}'"));
        match s.strip_suffix('%') {
            Some(p) => Ok(Self::Percent(p.trim().parse().map_err(|_| bad())?)),
            None => Ok(Self::Pixels(s.trim().parse().map_err(|_| bad())?)),
        }
    }

    fn is_zero(&self) -> bool {
        matches!(self, Self::Pixels(0)) || matches!(self, Self::Percent(p) if *p == 0.0)
    }
}

/// Linear rescaling: `[src_min, src_max]` maps to `[dst_min, dst_max]`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Scale {
    /// The source range; the band's minimum and maximum when `None`.
    pub src: Option<(f64, f64)>,
    /// The output range; the output type's range (0–1 for floating-point types) when `None`.
    pub dst: Option<(f64, f64)>,
}

/// Options for [`translate`], named after `gdal_translate`'s.
#[derive(Debug, Clone, Default)]
pub struct TranslateOptions {
    /// The bands to keep, from 1 (`-b`). All when empty.
    pub bands: Vec<usize>,
    /// The output data type (`-ot`).
    pub output_type: Option<DataType>,
    /// The source window `(x_off, y_off, x_size, y_size)` in pixels (`-srcwin`).
    pub src_win: Option<(f64, f64, f64, f64)>,
    /// The source window `(ulx, uly, lrx, lry)` in georeferenced coordinates (`-projwin`): the
    /// corners of its first and last pixels, so `ulx > lrx` for an east-west mirrored source and
    /// `uly < lry` for a south-up one, as GDAL takes them. In another CRS than the source's
    /// ([`TranslateOptions::proj_win_srs`]), its bounds, which are placed along the source's axes.
    pub proj_win: Option<(f64, f64, f64, f64)>,
    /// The CRS of [`TranslateOptions::proj_win`] (`-projwin_srs`).
    pub proj_win_srs: Option<SpatialRef>,
    /// The output size (`-outsize`).
    pub out_size: Option<(Size, Size)>,
    /// The output resolution `(x, y)` (`-tr`). As in GDAL, `x` has the sign of the source's pixel
    /// width (negative for an east-west mirrored raster) and `y` is positive. Refused, as is
    /// [`TranslateOptions::proj_win`], for a rotated raster.
    pub resolution: Option<(f64, f64)>,
    /// The resampling method when the size changes (`-r`). Nearest by default.
    pub resampling: Option<Resampling>,
    /// Linear rescaling (`-scale`), applied to all bands.
    pub scale: Option<Scale>,
    /// Apply a power function after scaling: `dst_min + (dst_max - dst_min) * t^exponent`, with
    /// `t` the clipped position in the source range (`-exponent`).
    pub exponent: Option<f64>,
    /// The nodata value to assign (`-a_nodata`): `Some(None)` removes it.
    pub assign_nodata: Option<Option<f64>>,
    /// The CRS to assign (`-a_srs`).
    pub assign_srs: Option<SpatialRef>,
    /// The bounds to assign `(ulx, uly, lrx, lry)` (`-a_ullr`).
    pub assign_ullr: Option<(f64, f64, f64, f64)>,
}

/// The geometry of a translation: the source window, the output size and geotransform, and the
/// source and destination rectangles once the window is clamped to the raster
/// (`FixSrcDstWindow`), `None` when it does not intersect it.
#[derive(Debug, Clone, Copy)]
struct Geometry {
    win: (f64, f64, f64, f64),
    size: (usize, usize),
    gt: [f64; 6],
    rects: Option<([f64; 4], [f64; 4])>,
}

/// The geometry `gdal_translate` gives a translation of `ds` (whose pixels it does not read).
fn geometry(ds: &RasterDataset, o: &TranslateOptions) -> Result<Geometry> {
    let r = &ds.raster;
    let (w, h) = (r.cols as f64, r.rows as f64);
    let src_gt = ds.geo_transform();
    let nearest = o.resampling.is_none_or(|m| m == Resampling::Nearest);

    // As GDAL, whose windows and resolutions in ground units follow the pixels' axes.
    if src_gt[2] != 0.0 || src_gt[4] != 0.0 {
        let refused = |option| Err(Error::Unsupported(format!("{option} is not supported for a raster with a rotated geotransform")));
        if o.proj_win.is_some() {
            return refused("a window in georeferenced coordinates (projwin)");
        }
        if o.resolution.is_some() {
            return refused("an output resolution (tr)");
        }
    }

    // The source window.
    let mut win = o.src_win.unwrap_or((0.0, 0.0, w, h));
    if let Some((mut ulx, mut uly, mut lrx, mut lry)) = o.proj_win {
        if let Some(srs) = &o.proj_win_srs {
            let ds_srs = ds.crs();
            if !ds_srs.is_unknown() && !srs.same_as(&ds_srs) {
                let b = super::transform_bounds(&Transformer::new(srs, &ds_srs)?, (ulx, lry, lrx, uly), 21)?;
                (ulx, lry, lrx, uly) = b;
                // Bounds have no order of their own: from the raster's first pixel to its last.
                // GDAL keeps the north-up order, and so refuses every such window of a south-up or
                // mirrored raster.
                if src_gt[1] < 0.0 {
                    (ulx, lrx) = (lrx, ulx);
                }
                if src_gt[5] > 0.0 {
                    (uly, lry) = (lry, uly);
                }
            }
        }
        let mut xoff = (ulx - src_gt[0]) / src_gt[1];
        let mut yoff = (uly - src_gt[3]) / src_gt[5];
        if nearest {
            xoff = (xoff + 0.001).floor();
            yoff = (yoff + 0.001).floor();
            ulx = xoff * src_gt[1] + src_gt[0];
            uly = yoff * src_gt[5] + src_gt[3];
        }
        let mut xs = (lrx - ulx) / src_gt[1];
        let mut ys = (lry - uly) / src_gt[5];
        if nearest {
            xs = (xs - 0.001).ceil();
            ys = (ys - 0.001).ceil();
        }
        win = (xoff, yoff, xs, ys);
    }
    if win.2 <= 0.0 || win.3 <= 0.0 {
        return Err(Error::InvalidArgument(format!("the source window {win:?} is empty")));
    }
    if win.0 + win.2 <= 0.0 || win.1 + win.3 <= 0.0 || win.0 >= w || win.1 >= h {
        return Err(Error::InvalidArgument(format!("the source window {win:?} falls completely outside the raster")));
    }

    // The output size.
    let (ow, oh) = if let Some((xr, yr)) = o.resolution {
        if xr * src_gt[1] < 0.0 {
            return Err(Error::InvalidArgument(format!(
                "the horizontal resolution {xr} must have the sign of the raster's pixel width, {}",
                src_gt[1]
            )));
        }
        ((win.2 / xr * src_gt[1] + 0.5) as usize, (win.3 / yr * src_gt[5].abs() + 0.5) as usize)
    } else if let Some((sx, sy)) = o.out_size {
        let dim = |s: Size, len: f64| match s {
            Size::Pixels(p) => p,
            Size::Percent(p) => (p / 100.0 * len) as usize,
        };
        let (mut ow, mut oh) = (dim(sx, win.2), dim(sy, win.3));
        if sx.is_zero() {
            ow = (oh as f64 * win.2 / win.3 + 0.5) as usize;
        } else if sy.is_zero() {
            oh = (ow as f64 * win.3 / win.2 + 0.5) as usize;
        }
        (ow, oh)
    } else {
        ((win.2 - 0.001).ceil() as usize, (win.3 - 0.001).ceil() as usize)
    };
    if ow == 0 || oh == 0 {
        return Err(Error::InvalidArgument(format!("the output size {ow}x{oh} is empty")));
    }

    // The output geotransform.
    let gt = if let Some((ulx, uly, lrx, lry)) = o.assign_ullr {
        [ulx, (lrx - ulx) / ow as f64, 0.0, uly, 0.0, (lry - uly) / oh as f64]
    } else {
        let mut g = src_gt;
        g[0] += win.0 * g[1] + win.1 * g[2];
        g[3] += win.0 * g[4] + win.1 * g[5];
        let (rx, ry) = (win.2 / ow as f64, win.3 / oh as f64);
        g[1] *= rx;
        g[2] *= ry;
        g[4] *= rx;
        g[5] *= ry;
        if let Some((xr, yr)) = o.resolution {
            g[1] = xr;
            g[5] = if g[5] > 0.0 { yr } else { -yr };
        }
        g
    };

    // The destination window, after clamping the source window to the raster (FixSrcDstWindow).
    let (mut s, mut d) = ([win.0, win.1, win.2, win.3], [0.0, 0.0, ow as f64, oh as f64]);
    if o.resolution.is_some() && !nearest {
        d[2] = win.2 * src_gt[1] / gt[1];
        d[3] = win.3 * (src_gt[5] / gt[5]).abs();
    }
    let rects = fix_windows(&mut s, &mut d, w, h).then_some((s, d));
    Ok(Geometry { win, size: (ow, oh), gt, rects })
}

/// The band and suffix (`SCALE` or `OFFSET`) of an internal packing item
/// (`TERRIO#BAND_<n>_SCALE`, `TERRIO#BAND_<n>_OFFSET`).
fn internal_packing_item(key: &str) -> Option<(usize, &str)> {
    let rest = key.strip_prefix(crate::info::INTERNAL)?.strip_prefix("BAND_")?;
    let (band, what) = rest.split_once('_')?;
    matches!(what, "SCALE" | "OFFSET").then_some((band.parse().ok()?, what))
}

/// The dataset `items` of a source for an output that has its `bands` (from 1): the `BAND_<n>#<key>`
/// and internal `TERRIO#BAND_<n>_SCALE`/`OFFSET` items, which describe a band, are numbered by the
/// output's bands, and those of other bands left out.
pub(super) fn select_band_items(items: &[(String, String)], bands: &[usize]) -> Vec<(String, String)> {
    let mut outputs = std::collections::HashMap::<usize, Vec<usize>>::new();
    for (i, band) in bands.iter().enumerate() {
        outputs.entry(*band).or_default().push(i + 1);
    }
    let mut out = Vec::with_capacity(items.len());
    for (k, v) in items {
        if let Some((band, key)) = super::compare::band_item(k) {
            out.extend(outputs.get(&band).into_iter().flatten().map(|n| (format!("BAND_{n}#{key}"), v.clone())));
        } else if let Some((band, what)) = internal_packing_item(k) {
            out.extend(outputs.get(&band).into_iter().flatten().map(|n| (format!("{}BAND_{n}_{what}", crate::info::INTERNAL), v.clone())));
        } else {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

/// The default-domain dataset items a translation copies from `items`, as `gdal_translate`
/// (GDAL 3.13.3, `GDALTranslate`) copies them: all of them, those of a band numbered by the output's
/// bands ([`select_band_items`]), but terrio's own (`TERRIO#`) and the subdatasets, which the PAM
/// writers leave out too, and
///
/// - `TIFFTAG_MINSAMPLEVALUE` and `TIFFTAG_MAXSAMPLEVALUE` when the values may change (`-ot`, even
///   to the source's type, `-scale` or `-exponent`);
/// - `NITF_BLOCKA_*` when the georeferencing changes: a window other than the whole raster
///   (`-srcwin`, `-projwin`) or assigned bounds (`-a_ullr`), but not a resized output;
/// - `NODATA_VALUES` unless the output has every band in order;
/// - `CACHE_PATH` (the WMS driver's cache) unless the source is copied as it is (`copy`):
///   gdal_translate then copies it with the driver's `CreateCopy`, not through its virtual dataset.
///
/// `win` is the source window and `size` the size of the raster it is in (the level read alone,
/// with `-ovr`), compared exactly as `GDALTranslate` compares them; `bands` are the output's bands
/// of the `source`, and `overview` the stored resolution selected.
pub(super) fn translated_items(
    source: &RasterDataset,
    o: &TranslateOptions,
    win: (f64, f64, f64, f64),
    size: (usize, usize),
    bands: &[usize],
    overview: OverviewSelection,
) -> Vec<(String, String)> {
    let whole = win == (0.0, 0.0, size.0 as f64, size.1 as f64);
    let in_order = bands.iter().copied().eq(1..=source.raster.bands);
    let copy = copies_as_is(o, whole, in_order, overview);
    let values_change = o.output_type.is_some() || o.scale.is_some() || o.exponent.is_some();
    let georeferencing_changes = !whole || o.assign_ullr.is_some();
    let items = &source.raster.metadata;
    // Items name a complex band by its own number, `bands` by those of its two components.
    let complex = source.complex && crate::dataset::stays_complex(bands, o.output_type.unwrap_or(source.raster.data_type));
    let items = if in_order && complex == source.complex {
        items.clone()
    } else if source.complex {
        let numbers: Vec<usize> = bands.iter().step_by(if complex { 2 } else { 1 }).map(|b| b.div_ceil(2)).collect();
        select_band_items(items, &numbers)
    } else {
        select_band_items(items, bands)
    };
    crate::drivers::common::pam_dataset_items(&items)
        .filter(|(k, _)| {
            let sample_range = k.eq_ignore_ascii_case("TIFFTAG_MINSAMPLEVALUE") || k.eq_ignore_ascii_case("TIFFTAG_MAXSAMPLEVALUE");
            let dropped = (values_change && sample_range)
                || (georeferencing_changes && crate::drivers::has_prefix(k, "NITF_BLOCKA_"))
                || (!copy && k.eq_ignore_ascii_case("CACHE_PATH"))
                || (!in_order && k.eq_ignore_ascii_case("NODATA_VALUES"));
            !dropped
        })
        .cloned()
        .collect()
}

/// Whether `gdal_translate` copies the source as it is, with the output driver's `CreateCopy`
/// (GDAL 3.13.3): every band in order, the whole raster at its own size from the resolution
/// `RasterIO` chooses (`AUTO`, or `AUTO-0`, which GDAL parses as `AUTO`), its values and
/// georeferencing unchanged.
fn copies_as_is(o: &TranslateOptions, whole: bool, in_order: bool, overview: OverviewSelection) -> bool {
    whole
        && in_order
        && matches!(overview, OverviewSelection::Auto | OverviewSelection::AutoOffset(0))
        && o.output_type.is_none()
        && o.scale.is_none()
        && o.exponent.is_none()
        && o.out_size.is_none()
        && o.resolution.is_none()
        && o.assign_nodata.is_none()
        && o.assign_srs.is_none()
        && o.assign_ullr.is_none()
}

/// Copies a window of a raster to a new one, optionally resized, rescaled, retyped and with new
/// georeferencing, as `gdal_translate` does.
///
/// The dataset's default-domain items are copied as `gdal_translate` copies them, the raster
/// being read at its own resolution (`-ovr AUTO`): see [`translate_lazy`] for a stored level.
///
/// This direct in-memory operation resamples numeric samples, including palette indices.
/// Use [`translate_path`] for palette-color Average/RMS resampling through the window reader.
pub fn translate(ds: &RasterDataset, o: &TranslateOptions) -> Result<RasterDataset> {
    translate_pixels(ds, o, None, OverviewSelection::Auto, None)
}

/// [`translate`], with the dataset items `gdal_translate` copies to an output read with
/// `overview` (`-ovr NONE` is not a copy as it is). The pixels are those of `ds`.
fn translate_with_overview(ds: &RasterDataset, o: &TranslateOptions, overview: OverviewSelection) -> Result<RasterDataset> {
    translate_pixels(ds, o, None, overview, None)
}

/// [`translate`] of a dataset it takes: an output that copies the whole of it, every band in
/// order, in its type, by nearest neighbour and not rescaled, has its pixels converted where they
/// are instead of copied.
fn translate_owned(mut ds: RasterDataset, o: &TranslateOptions) -> Result<RasterDataset> {
    let r = &ds.raster;
    let whole = [0.0, 0.0, r.cols as f64, r.rows as f64];
    let copies = o.scale.is_none()
        && o.exponent.is_none()
        && o.resampling.is_none_or(|m| m == Resampling::Nearest)
        && o.output_type.is_none_or(|t| t == r.data_type)
        && (o.bands.is_empty() || o.bands.iter().copied().eq(1..=r.bands))
        && geometry(&ds, o).is_ok_and(|g| g.size == (r.cols, r.rows) && g.rects == Some((whole, whole)));
    if !copies {
        return translate(&ds, o);
    }
    let empty = RasterData::new_filled(r.data_type, 0, 0.0);
    let pixels = std::mem::replace(&mut ds.raster.data, empty);
    translate_pixels(&ds, o, Some(pixels), OverviewSelection::Auto, None)
}

/// Where the pixels of a dataset translated lie in a larger raster, of which they are a
/// rectangle: the larger raster's header (its size, geotransform and GCPs) and the
/// rectangle's first column and row in it.
#[derive(Clone, Copy)]
struct Placement<'a> {
    whole: &'a RasterDataset,
    col0: usize,
    row0: usize,
}

/// [`translate`], with the pixels of `ds` taken out as `pixels` when the output copies them all
/// ([`translate_owned`]). With `placement`, `ds` holds only a rectangle of the raster translated:
/// the window, the output's geometry and the edges kernels stop at are those of the whole raster,
/// and the rectangle must hold every pixel the output reads.
fn translate_pixels(
    ds: &RasterDataset,
    o: &TranslateOptions,
    pixels: Option<RasterData>,
    overview: OverviewSelection,
    placement: Option<Placement>,
) -> Result<RasterDataset> {
    let r = &ds.raster;
    let whole = placement.map_or(ds, |p| p.whole);
    let (col0, row0) = placement.map_or((0, 0), |p| (p.col0, p.row0));
    let (full_cols, full_rows) = (whole.raster.cols, whole.raster.rows);
    let (w, h) = (full_cols as f64, full_rows as f64);
    let nearest = o.resampling.is_none_or(|m| m == Resampling::Nearest);
    let Geometry { win, size: (ow, oh), gt, rects } = geometry(whole, o)?;

    let bands: Vec<usize> = if o.bands.is_empty() { (1..=r.bands).collect() } else { o.bands.clone() };
    if let Some(b) = bands.iter().find(|b| **b == 0 || **b > r.bands) {
        return Err(Error::InvalidArgument(format!("band {b} does not exist (the raster has {})", r.bands)));
    }
    let out_type = o.output_type.unwrap_or(r.data_type);
    let out_nodata: Vec<Option<f64>> = bands.iter().map(|b| o.assign_nodata.unwrap_or_else(|| ds.band_nodata(*b))).collect();
    let Some((s, d)) = rects else {
        return Err(Error::InvalidArgument("the source window does not intersect the raster".into()));
    };
    // A part must hold the pixels the windows mapped read: `window_part` of them, the clamped
    // window and the margin its kernels reach. This checks that rectangle against the part once,
    // not each read; within it no tap leaves the part. A tap past the rectangle (a kernel wider
    // than the margin) is caught only by `SourceRead::at`'s debug assertion, so the margin must
    // cover every kernel.
    if let Some(p) = placement {
        let needed = window_part(s, d, (full_cols, full_rows), (ow, oh)).unwrap_or(crate::Window::full(full_cols, full_rows));
        let holds = |start: usize, len: usize, from: usize, n: usize| start >= from && start + len <= from + n;
        if !holds(needed.x, needed.width, p.col0, r.cols) || !holds(needed.y, needed.height, p.row0, r.rows) {
            return Err(Error::InvalidData(format!(
                "the part read ({} x {} pixels at {}, {}) does not hold the {} x {} pixels at {}, {} that the window reads",
                r.cols, r.rows, p.col0, p.row0, needed.width, needed.height, needed.x, needed.y
            )));
        }
    }

    let complex = o.scale.is_some() || o.exponent.is_some();
    let convolution = matches!(o.resampling, Some(Resampling::Cubic | Resampling::CubicSpline | Resampling::Lanczos));
    // GDAL 3.12 converts resampled values to the source type before VRT scaling
    // or output conversion. GDAL 3.13 preserves the floating working values.
    let modern = KernelVersion::configured() == KernelVersion::Gdal313;
    let legacy_convolution = convolution && !modern;
    let n = crate::dataset::fallible::len(&[ow, oh], "a translated raster")?;
    let in_place = pixels.is_some();
    let mut out = match pixels {
        Some(pixels) => pixels,
        None => {
            crate::dataset::fallible::check_raster_buffer("a translated raster", ow, oh, bands.len(), out_type)?;
            let samples = crate::dataset::fallible::len(&[n, bands.len()], "a translated raster")?;
            crate::dataset::fallible::raster_data(out_type, samples, 0.0, "a translated raster")?
        }
    };
    let retained = crate::dataset::fallible::len(&[n, bands.len().saturating_sub(1), out_type.size_bytes()], "translated bands")?;
    let exact_integer = !matches!(out_type, DataType::F32 | DataType::F64);
    for (k, &b) in bands.iter().enumerate() {
        if in_place {
            // Converted as the copy below converts them: integers keep their native values.
            if exact_integer {
                continue;
            }
            crate::pixel::with_data!(&mut out, v => {
                crate::par::chunks_mut(&mut v[k * n..(k + 1) * n], crate::par::chunk_len(n, 1 << 16), |_, chunk| {
                    chunk.iter_mut().for_each(|x| *x = convert_value(crate::pixel::Pixel::to_f64(*x), out_type) as _);
                });
            });
            continue;
        }
        let src_nodata = ds.band_nodata(b);
        let values = super::BandView::of(r, b - 1);
        // Rescaling and resampling skip invalid pixels; a nearest-neighbour read copies them.
        let valid: Option<Vec<bool>> = if complex || !nearest { src_nodata.map(|nd| values.valid(nd)) } else { None };
        let read = SourceRead {
            values,
            valid: valid.as_deref(),
            width: full_cols,
            height: full_rows,
            row0,
            col0,
            stride: r.cols,
            src_type: r.data_type,
            src_rect: s,
            dst_rect: d,
            resampling: o.resampling.unwrap_or_default(),
            working_float: modern && (complex || out_type != r.data_type),
            invalid_value: if complex { None } else { src_nodata },
            within_rects: false,
        };
        // Scaling parameters, as gdal_translate derives them.
        let scaling = if complex {
            let sc = o.scale.unwrap_or_default();
            let (smin, mut smax) = match sc.src {
                Some(r) => r,
                None => min_max(values, valid.as_deref()).unwrap_or((0.0, 0.0)),
            };
            if smax == smin {
                smax += 0.1;
            }
            let (dmin, dmax) = sc.dst.unwrap_or_else(|| match out_type {
                DataType::F32 | DataType::F64 => (0.0, 1.0),
                DataType::U64 => (0.0, 18446744073709549568.0),
                DataType::I64 => (-9223372036854774784.0, 9223372036854773760.0),
                t => type_range(t),
            });
            Some((smin, smax, dmin, dmax))
        } else {
            None
        };
        let float_working = matches!(r.data_type, DataType::F64 | DataType::I32 | DataType::U32 | DataType::I64 | DataType::U64);
        let fill = convert_value(out_nodata[k].unwrap_or(0.0), out_type);
        let scaled = |v: f64| match scaling {
            None => v,
            Some((smin, smax, dmin, dmax)) => {
                let s = match o.exponent {
                    Some(e) if e != 1.0 => {
                        let t = ((v - smin) / (smax - smin)).clamp(0.0, 1.0);
                        (dmax - dmin) * t.powf(e) + dmin
                    }
                    _ => {
                        let ratio = (dmax - dmin) / (smax - smin);
                        v * ratio + (dmin - smin * ratio)
                    }
                };
                if float_working { s } else { s as f32 as f64 }
            }
        };
        // GDAL 3.13.3 resamples SimpleSource unsigned outputs in their packed domain.
        // ComplexSource scaling and signed/floating outputs keep their working overshoot.
        // GDAL 3.12.1 instead clamps to source NBITS before scaling or retyping.
        let maximum = (convolution && (legacy_convolution || !complex)).then(|| ds.band_sample_bits(b - 1)).flatten().and_then(|bits| {
            crate::drivers::gdal_overview::nbits_max(u32::from(bits), if legacy_convolution { r.data_type } else { out_type })
        });
        let packed = |value: f64| match maximum {
            Some(maximum) if !src_nodata.is_some_and(|nd| value == nd || (value.is_nan() && nd.is_nan())) => value.clamp(0.0, maximum),
            _ => value,
        };
        // Float64 values stored as Float32 saturate at its largest value, infinities included, as
        // `GDALCopyWords` stores them from GDAL 3.13 (3.12.2 stores them as infinities, so the 3.12
        // profile does); rescaled values (`-scale`) are not saturated. The fill and the nodata
        // value stay as GDAL keeps them: the fill converted as a cast, the nodata as given.
        let saturate = modern && !complex && r.data_type == DataType::F64 && out_type == DataType::F32;
        // Written in the output's type, converted as they are stored. Nearest same-type copies of
        // 64-bit integers bypass `f64` so values above `2^53` (and exact nodata fills) stay exact.
        let src_band_len = r.cols * r.rows;
        let src_band_start = (b - 1) * src_band_len;
        if !complex && nearest && out_type == r.data_type && matches!(out_type, DataType::I64 | DataType::U64) {
            let exact_nd = o.assign_nodata.is_none().then(|| ds.band_integer_nodata(b)).flatten();
            match (&r.data, &mut out) {
                (RasterData::I64(src_vals), RasterData::I64(dst_vals)) => {
                    let fill_i64 = exact_nd.and_then(|v| i64::try_from(v).ok()).unwrap_or(fill as i64);
                    let band = &mut dst_vals[k * n..(k + 1) * n];
                    band.fill(fill_i64);
                    read.read_native_nearest(&src_vals[src_band_start..src_band_start + src_band_len], ow, oh, band)?;
                }
                (RasterData::U64(src_vals), RasterData::U64(dst_vals)) => {
                    let fill_u64 = exact_nd.and_then(|v| u64::try_from(v).ok()).unwrap_or(fill as u64);
                    let band = &mut dst_vals[k * n..(k + 1) * n];
                    band.fill(fill_u64);
                    read.read_native_nearest(&src_vals[src_band_start..src_band_start + src_band_len], ow, oh, band)?;
                }
                _ => unreachable!("output type matches source 64-bit integer type"),
            }
            continue;
        }
        // GDAL's `RasterIO` kernels, as [`translate_lazy`] reads with them. Rescaling resamples in
        // floating point, as a `ComplexSource` does. `read` averages into the source's type as those
        // kernels do, holding a row per thread instead of the band.
        let kernel_type = if modern { out_type } else { r.data_type };
        let averages_by_row = read.resampling == Resampling::Average && kernel_type == r.data_type;
        if !complex
            && !ds.complex
            && !averages_by_row
            && crate::resampled_read::has_kernel(read.resampling)
            && read.plain_copy(ow, oh).is_err()
        {
            crate::pixel::with_data!(&mut out, v => v[k * n..(k + 1) * n].iter_mut().for_each(|x| *x = fill as _));
            let request = (0.0, 0.0, ow as f64, oh as f64);
            let window = super::vrt::src_dst_window(s, d, (full_cols, full_rows), false, request, (ow, oh));
            if let Some(window) = window.filter(|w| w.out_size.0 > 0 && w.out_size.1 > 0) {
                let resampled = crate::resampled_read::resample_held(
                    &r.data,
                    b - 1,
                    (col0, row0, r.cols, r.rows),
                    (full_cols, full_rows),
                    &window,
                    read.resampling,
                    (src_nodata, ds.band_integer_nodata(b)),
                    ds.band_sample_bits(b - 1),
                    kernel_type,
                    crate::dataset::fallible::len(&[n, bands.len(), out_type.size_bytes()], "translated bands")?,
                )?;
                let resampled = crate::drivers::gdal_overview::converted(resampled, out_type);
                let ((x0, y0), (cols, rows)) = (window.out_off, window.out_size);
                for row in 0..rows {
                    crate::resampled_read::copy_into(&mut out, k * n + (y0 + row) * ow + x0, &resampled, row * cols, cols);
                }
            }
            continue;
        }
        crate::pixel::with_data!(&mut out, v => {
            let band = &mut v[k * n..(k + 1) * n];
            band.iter_mut().for_each(|x| *x = fill as _);
            read.read_with_retained(ow, oh, band, retained, |x| {
                let x = scaled(packed(x));
                convert_value(if saturate { x.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) } else { x }, out_type) as _
            })?;
        });
    }
    let grid = Grid { width: ow, height: oh, geo_transform: gt };
    let srs = o.assign_srs.clone().unwrap_or_else(|| ds.crs());
    let mut res = super::build_affine_raster_data(grid, out, bands.len(), out_nodata.first().copied().flatten(), &srs)?;
    let mut profile = if !ds.complex {
        let mut p = ds.profile().derive_for_band_subset(&bands);
        if p.band_metadata.len() < bands.len() {
            p.band_metadata.resize_with(bands.len(), crate::BandMetadata::default);
        }
        p
    } else {
        ds.profile().derive_for_complex_subset(&bands, out_type)
    };
    let retain_color_tables = retains_color_tables(r.data_type, out_type, o.scale.is_some(), o.exponent.is_some(), nearest, ds.complex);
    if !retain_color_tables {
        profile.clear_color_tables();
    }
    if out_type == r.data_type && o.scale.is_none() && o.exponent.is_none() {
        // Aggregations such as SUM can leave the source's packed domain.
        // Inherit a width only when every output sample in that band still fits.
        profile.metadata_domains.retain(|(band, _, items)| {
            let Some(band) = *band else { return false };
            let Some(maximum) = items
                .iter()
                .find(|(key, _)| key == "NBITS")
                .and_then(|(_, value)| value.parse().ok())
                .and_then(|bits| crate::drivers::gdal_overview::nbits_max(bits, out_type))
            else {
                return false;
            };
            let range = band * n..(band + 1) * n;
            match &res.raster.data {
                RasterData::U8(values) => values.get(range).is_some_and(|v| v.iter().all(|&v| f64::from(v) <= maximum)),
                RasterData::U16(values) => values.get(range).is_some_and(|v| v.iter().all(|&v| f64::from(v) <= maximum)),
                RasterData::U32(values) => values.get(range).is_some_and(|v| v.iter().all(|&v| f64::from(v) <= maximum)),
                _ => false,
            }
        });
    } else {
        profile.metadata_domains.clear();
    }

    if win != (0., 0., w, h)
        || ow != full_cols
        || oh != full_rows
        || out_type != r.data_type
        || o.scale.is_some()
        || o.exponent.is_some()
        || o.assign_nodata.is_some()
    {
        profile.strip_band_statistics();
    }

    profile.gcps = if o.assign_ullr.is_none() {
        whole
            .gcps
            .iter()
            .cloned()
            .map(|mut g| {
                g.pixel = (g.pixel - win.0) * ow as f64 / win.2;
                g.line = (g.line - win.1) * oh as f64 / win.3;
                g
            })
            .collect()
    } else {
        Vec::new()
    };
    profile.band_nodata = out_nodata;
    if o.assign_nodata.is_some() || out_type != r.data_type || o.scale.is_some() || o.exponent.is_some() || !nearest {
        profile.integer_nodata = None;
        profile.band_integer_nodata.clear();
    } else {
        profile.band_integer_nodata = bands.iter().map(|&b| ds.band_integer_nodata(b)).collect();
        profile.integer_nodata = profile.band_integer_nodata.first().copied().flatten();
    }
    // `plan_lazy` sets the items of outputs read from a `LazyRaster` itself, with the overview
    // selected.
    res.raster.metadata = translated_items(ds, o, win, (full_cols, full_rows), &bands, overview);
    profile.apply_to(&mut res);
    res.driver = ds.driver;
    Ok(if o.assign_ullr.is_none() { res.unreferenced_as(ds) } else { res })
}

/// [`translate`] of a raster read on demand, as `gdal_translate` reads it: the window into the
/// output's size, from the stored resolution `overview` selects as `-ovr` does
/// ([`LazyRaster::read_resampled`]: by default the overview `RasterIO` chooses; `AUTO-n`, `NONE`
/// or a level, that level alone), reading only what the output needs. Bands are read through
/// the dataset when they are its first ones in order, as `gdal_translate`'s virtual dataset
/// reads them, else band by band.
///
/// An output type other than the source's is read the same way, from the overview chosen: from
/// GDAL 3.13, the kernels' results go to the output's type without being rounded to the source's,
/// and valid ones are kept off the nodata value as the output's type stores it.
///
/// Rescaling, a window past the raster's edges, a
/// destination window of a fraction of a pixel (`-tr` with resampling other than nearest
/// neighbour) fall back to [`translate`] from the window's level read whole. In-memory
/// palettes use the window reader for Average and RMS. Other in-memory rasters use [`translate`].
///
/// # Errors
///
/// As [`translate`].
pub fn translate_lazy(src: &mut LazyRaster, o: &TranslateOptions, overview: OverviewSelection) -> Result<RasterDataset> {
    match plan_lazy(src, o, overview, MaskPlan::Skip)? {
        Planned::Translated(ds, _) => Ok(ds),
        Planned::Read(read) => read.rows(src, 0, read.read.size.1),
    }
}

/// [`translate_lazy`], written to `path` as [`crate::write_raster_dataset`] writes its output
/// with `options`, the same file. An output read by window and written as a GeoTIFF, a COG or a
/// Zarr store (its `OVERVIEW_LEVELS` each resampled from the level above, a strip at a time, by
/// [`crate::ZarrWriter::finish`]) is read, converted and written a strip of rows at a time, so
/// that neither it nor the source is held whole (`gdal_translate` of GDAL 3.13.3 copies its
/// output in chunks too), from a source whose windows read only what they cover
/// ([`LazyRaster::reads_by_window`]), when it copies a window of the source or is resampled by
/// nearest neighbour or a bilinear, cubic or cubic spline kernel from the overview `RasterIO`
/// chooses (`OverviewSelection::Auto`). Other outputs (resampled by average, RMS, mode or
/// Lanczos, from a level read alone, of complex bands or of another format, and Zarr stores of
/// masked bands), those that [`translate_lazy`] translates from the source read whole, and
/// outputs that replace one of the source's files are written from the output translated whole.
/// A source without a geotransform of its own (an unreferenced GeoTIFF or JPEG 2000 file) gives
/// an output without one, unless `assign_ullr` gives it one ([`LazyRaster::keep_unreferenced`]).
///
/// # Errors
///
/// As [`translate_lazy`] and [`crate::write_raster_dataset`].
pub fn translate_lazy_to_file(
    src: &mut LazyRaster,
    o: &TranslateOptions,
    overview: OverviewSelection,
    path: &str,
    options: &crate::RasterWriteOptions,
) -> Result<()> {
    write_as_translated(src, o, overview, path, options, false).map(drop)
}

/// [`translate_lazy`], its output also written to `path` as [`translate_lazy_to_file`] writes it:
/// with the overviews, the dataset mask and the absent geotransform of the source, which the
/// output alone does not hold. The output is held whole, so that the source is read once, and is
/// returned as [`translate_lazy`] returns it (without the mask or overviews, which are in the file).
///
/// # Errors
///
/// As [`translate_lazy_to_file`].
pub fn translate_lazy_and_write(
    src: &mut LazyRaster,
    o: &TranslateOptions,
    overview: OverviewSelection,
    path: &str,
    options: &crate::RasterWriteOptions,
) -> Result<RasterDataset> {
    write_as_translated(src, o, overview, path, options, true)?
        .ok_or_else(|| crate::Error::InvalidData("the translated output was written in strips, not held to be returned".into()))
}

/// The write of [`translate_lazy_to_file`] and, with `keep`, of [`translate_lazy_and_write`].
fn write_as_translated(
    src: &mut LazyRaster,
    o: &TranslateOptions,
    overview: OverviewSelection,
    path: &str,
    options: &crate::RasterWriteOptions,
    keep: bool,
) -> Result<Option<RasterDataset>> {
    // A source without a geotransform gives an output without one, unless one is assigned.
    let mut options = options.clone();
    if o.assign_ullr.is_none() {
        src.keep_unreferenced(&mut options, path);
    }
    src.keep_source_mask(&mut options, path);
    if options.source_block_size.is_none() {
        options.source_block_size = vrt_source_block(src, o, overview);
    }
    // A COG's writer compresses with a thread's buffers each: under a memory limit, with as many
    // threads as the limit holds (the file is the same, written more slowly).
    if options.driver.or_else(|| crate::formats::RasterDriver::for_extension(path)) == Some(crate::formats::RasterDriver::Cog) {
        return super::strips::with_memory_threads(|| write_lazy_keeping(src, o, overview, path, &options, None, keep));
    }
    write_lazy_keeping(src, o, overview, path, &options, None, keep)
}

/// The block size `gdal_translate`'s virtual dataset takes from the source, which GDAL's COG driver
/// computes overviews in (Cubic and Lanczos read neighbours along a chunk row, so the chunk width
/// matters): the block of the level `plan_lazy` selects, when the output has the source's size (no
/// `-outsize` or `-tr`) and its window starts on a block of that level. Otherwise the dataset has
/// 128-pixel blocks (`None`). Reference: GDAL 3.13.3 (`gdal_translate_lib.cpp`, `gdaloverviewdataset.cpp`).
fn vrt_source_block(src: &LazyRaster, o: &TranslateOptions, overview: OverviewSelection) -> Option<(usize, usize)> {
    if o.out_size.is_some() || o.resolution.is_some() {
        return None;
    }
    let header = src.header();
    let full = geometry(&header, o).ok()?;
    let (x, y, _, _) = full.win;
    let overviews = src.overviews();
    let level = match crate::resampled_read::fixed_level(overview, &overviews, full.size.0) {
        Some(Some(i)) => Some(i),
        _ => None,
    };
    let (x, y) = level.map_or((x, y), |i| {
        let (lw, lh) = overviews[i];
        let (rx, ry) = (header.raster.cols as f64 / lw as f64, header.raster.rows as f64 / lh as f64);
        (x / rx, y / ry)
    });
    let (bw, bh) = src.level_block_size(level)?;
    (x % bw as f64 == 0.0 && y % bh as f64 == 0.0).then_some((bw, bh))
}

/// [`translate_lazy_to_file`], in strips of `rows_per_strip` rows (by default, about 64 MB). The
/// output is returned when it was held whole, which `keep` asks for instead of strips.
fn write_lazy_keeping(
    src: &mut LazyRaster,
    o: &TranslateOptions,
    overview: OverviewSelection,
    path: &str,
    options: &crate::RasterWriteOptions,
    rows_per_strip: Option<usize>,
    keep: bool,
) -> Result<Option<RasterDataset>> {
    let driver = options.driver.or_else(|| crate::formats::RasterDriver::for_extension(path));
    let mask_plan = if options.mask.is_some() {
        MaskPlan::Skip
    } else if matches!(driver, Some(crate::formats::RasterDriver::GTiff | crate::formats::RasterDriver::Cog)) {
        MaskPlan::Keep
    } else {
        MaskPlan::Refuse
    };
    let read = match plan_lazy(src, o, overview, mask_plan)? {
        Planned::Translated(ds, mask) => {
            if let Some(mask) = mask {
                let mut options = options.clone();
                options.mask = Some(mask);
                crate::write_raster_dataset(&ds, path, &options)?;
            } else {
                crate::write_raster_dataset(&ds, path, options)?;
            }
            return Ok(Some(ds));
        }
        Planned::Read(read) => read,
    };
    // A Zarr store is written a strip of rows at a time, its overviews from the levels written. A 64-bit
    // integer source or output is written whole, as `LazyRaster::write` writes it.
    #[cfg(feature = "zarr")]
    if !keep
        && driver == Some(crate::formats::RasterDriver::Zarr)
        && options.mask.is_none()
        && ![src.data_type(), o.output_type.unwrap_or(src.data_type())].iter().any(|t| matches!(t, DataType::U64 | DataType::I64))
        && read.by_strips
        && !read.has_mask
        && !src.is_complex()
        && src.input_paths().is_ok_and(|inputs| !super::strips::overwrites(path, &inputs))
    {
        return write_zarr_by_strips(src, &read, path, options, rows_per_strip).map(|()| None);
    }
    let (ow, oh) = read.read.size;
    let source_mask = read.has_mask;
    let streams = !keep
        && matches!(driver, Some(crate::formats::RasterDriver::GTiff | crate::formats::RasterDriver::Cog))
        && !src.is_complex()
        && src.input_paths().is_ok_and(|inputs| !super::strips::overwrites(path, &inputs));
    // A COG that is the whole source as it is copies the source's overviews, as GDAL's COG driver does
    // with the dataset `gdal_translate` gives it (without general options: no virtual dataset).
    let whole_copy = is_whole_copy(src, &read, o, overview);
    let as_is = whole_copy && !src.has_mask();
    // Translate writes no masks for the overviews of a masked source, which `OVERVIEWS=FORCE_USE_EXISTING`
    // cannot do without (`AUTO` computes them).
    let with_none;
    let options = if whole_copy
        && src.has_mask()
        && driver == Some(crate::formats::RasterDriver::Cog)
        && crate::drivers::gtiff_write::OverviewsMode::from_options(options)?
            == crate::drivers::gtiff_write::OverviewsMode::ForceUseExisting
        && !src.overviews().is_empty()
    {
        // `OVERVIEW_COUNT=0` (read as the COG writer reads it) asks for no overview, and so no
        // overview mask: written as `AUTO`, without the warning that the source has none to copy.
        let count = options.creation_options.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("OVERVIEW_COUNT"));
        if count.map(|(_, v)| v.trim().parse::<i64>()) != Some(Ok(0)) {
            return Err(Error::Unsupported(
                "OVERVIEWS=FORCE_USE_EXISTING cannot write the source's overviews: the masks of its overviews are not copied by this write"
                    .into(),
            ));
        }
        with_none = crate::RasterWriteOptions {
            creation_options: [options.creation_options.clone(), vec![("OVERVIEWS".into(), "AUTO".into())]].concat(),
            ..options.clone()
        };
        &with_none
    } else {
        options
    };
    // An output that is not a copy of the source takes the virtual overviews of GDAL's VRT.
    let levels = virtual_levels(src, &read, o, overview, driver, options, source_mask)?;
    if !streams || !read.by_strips {
        // Written whole, the overviews are read whole too and written with the raster (an output
        // that replaces the source reads it before it is written, and one to keep is returned).
        if as_is && !src.is_complex() {
            let options = src.with_copied_overviews(path, options)?;
            let ds = read.rows(src, 0, oh)?;
            crate::write_raster_dataset(&ds, path, &options)?;
            return Ok(Some(ds));
        }
        let mut ds = read.rows(src, 0, oh)?;
        if !levels.is_empty() {
            // The sample width of the levels is the file's, not the output's.
            let domains = ds.metadata_domains.clone();
            ds = src.copy_header(ds);
            crate::write_raster_dataset(&ds, path, &options_with_virtual_levels(src, &read, &levels, options)?)?;
            ds.metadata_domains = domains;
            return Ok(Some(ds));
        }
        if source_mask {
            let mut options = options.clone();
            options.mask = Some(read.mask_rows(src, 0, oh)?);
            crate::write_raster_dataset(&ds, path, &options)?;
            return Ok(Some(ds));
        }
        crate::write_raster_dataset(&ds, path, options)?;
        return Ok(Some(ds));
    }
    // About 64 MB of values per strip, counted as the 8-byte values sources such as VRTs read in;
    // a copy's strips are rows of the source's blocks (a VRT's sources'), so that each is read
    // once, when the window starts on one and a row of blocks holds at most 2 GB of values (512 rows
    // of a 98304-wide RGB mosaic are 1.2 GB); taller rows of blocks are split.
    let start = read.read.window.map_or(0.0, |w| w.1);
    let block = if read.copy { src.row_alignment().filter(|h| start % *h as f64 == 0.0) } else { None };
    let block = super::strips::bounded_alignment(ow, read.read.bands.len(), 8, block);
    let rows = rows_per_strip.unwrap_or_else(|| rows_of_strips(src, read.copy, ow, read.read.bands.len(), block)).clamp(1, oh);
    let copy = if as_is { src.overviews_to_copy_in_rows(path, options)? } else { None };
    let copy = copy.or_else(|| {
        let sizes: Vec<_> = levels.iter().map(|l| l.0).collect();
        (!sizes.is_empty()).then_some(super::strips::OverviewCopy { sizes, resampling: None, whole_source: None })
    });
    let without_resampling;
    let options = if levels.is_empty() {
        options
    } else {
        without_resampling = without_overview_resampling(options);
        &without_resampling
    };
    let with_auto;
    let options = match &copy {
        Some(copy) => {
            with_auto = copy.options(options);
            &with_auto
        }
        None => options,
    };
    let mut first = read.rows(src, 0, rows)?;
    let first_mask = source_mask.then(|| read.mask_rows(src, 0, rows)).transpose()?;
    let data = std::mem::replace(&mut first.raster.data, RasterData::new_filled(first.raster.data_type, 0, 0.0));
    let mut header = read.header(src, first, oh);
    // As the copy of the source's overviews, with a sample width that keeps the values of the widest level.
    if (as_is && copy.is_some()) || !levels.is_empty() {
        header = src.copy_header(header);
    }
    // Each strip is read on this thread while the writer's thread writes the one before, and none waits
    // between them: two strips in flight. A thread that reads ahead of both, or a queue, would only hold
    // more of them (up to five) wherever the strips are read faster than they are written. One for a COG,
    // whose rows of tiles are compressed on the pool while the next strip is read.
    let mut out = super::strips::StripWriter::create_copying_with_reader_extra(
        &header,
        path,
        options,
        source_mask,
        copy.as_ref(),
        0,
        read.reader_extra_elem(src),
    )?;
    out.write_masked(data, rows, first_mask)?;
    let rest = (oh - rows).div_ceil(rows);
    let cog = driver == Some(crate::formats::RasterDriver::Cog);
    for i in 0..rest {
        if cog {
            out.settle()?;
        }
        let y = (i + 1) * rows;
        let h = rows.min(oh - y);
        let data = read.rows(src, y, h)?.raster.data;
        let mask = source_mask.then(|| read.mask_rows(src, y, h)).transpose()?;
        out.write_masked(data, h, mask)?;
    }
    if as_is && let Some(copy) = &copy {
        src.write_overviews(copy, &mut out, source_mask)?;
    }
    for (i, &(size, reduction)) in levels.iter().enumerate() {
        let level = read.level(src, size, reduction);
        let (w, h) = size;
        // The strip size of the output's own rows, under the same memory policy.
        let rows = rows_per_strip.unwrap_or_else(|| super::strips::strip_rows(w, level.read.bands.len(), 8, None)).clamp(1, h);
        for y in (0..h).step_by(rows) {
            let n = rows.min(h - y);
            out.write_level(i + 1, level.rows(src, y, n)?.raster.data, n, None)?;
        }
    }
    out.finish().map(|()| None)
}

/// The rows of the strips of `width` pixels and `bands` bands that `src` is read in, in multiples of `block`. A
/// copy of local files takes half as many bytes, in about the same time; one of a remote file would take up to
/// twice the requests.
fn rows_of_strips(src: &LazyRaster, copy: bool, width: usize, bands: usize, block: Option<usize>) -> usize {
    let local = |paths: Vec<String>| !paths.is_empty() && paths.iter().all(|path| std::path::Path::new(path).is_file());
    if copy && src.input_paths().is_ok_and(local) {
        super::strips::strip_rows_of_blocks(width, bands, 8, block, None)
    } else {
        super::strips::strip_rows(width, bands, 8, block)
    }
}

/// [`write_lazy_keeping`] of an output that is not kept.
#[cfg(test)]
fn write_lazy(
    src: &mut LazyRaster,
    o: &TranslateOptions,
    overview: OverviewSelection,
    path: &str,
    options: &crate::RasterWriteOptions,
    rows_per_strip: Option<usize>,
) -> Result<()> {
    write_lazy_keeping(src, o, overview, path, options, rows_per_strip, false).map(drop)
}

/// [`write_lazy_keeping`] of a Zarr store, a strip of rows at a time: the store's metadata is written first
/// ([`crate::ZarrWriter`]), then each strip's chunks as it is read (in strips of `rows_per_strip`
/// rows rounded up to whole chunk rows, or shard rows in a sharded store: by default about 64 MB, or
/// one chunk or shard row when that is larger), then the overviews, each from the level above it.
/// A failed write removes the store.
#[cfg(feature = "zarr")]
fn write_zarr_by_strips(
    src: &mut LazyRaster,
    read: &LazyRead,
    path: &str,
    options: &crate::RasterWriteOptions,
    rows_per_strip: Option<usize>,
) -> Result<()> {
    let (ow, oh) = read.read.size;
    let bands = read.read.bands.len();
    // The header comes from a read: of one pixel of a copy, not a row, which would decode a whole row
    // of the source's blocks that is then read again.
    let mut first = if read.copy { read.columns(0, 1).rows(src, 0, 1)? } else { read.rows(src, 0, 1)? };
    first.raster.cols = ow;
    first.raster.data = RasterData::new_filled(first.raster.data_type, 0, 0.0);
    let header = read.header(src, first, oh);
    let out = crate::ZarrWriter::create(path, &header, options)?;
    // Strips of whole chunk rows, or shard rows: a shard is written at once.
    let [_, unit, unit_cols] = out.block_shape();
    let rows = rows_per_strip.unwrap_or_else(|| super::strips::strip_rows(ow, bands, 8, Some(unit))).clamp(1, oh).div_ceil(unit) * unit;
    // Strips that would cut the source's blocks are cut across instead, into a few whole blocks of
    // about the same bytes, so that each block is decoded once and no row of them is held whole. A
    // block of more than four strips' bytes (an image in one block) is still read by strips.
    let blocks = if read.copy && rows_per_strip.is_none() { src.block_alignment() } else { None };
    let (rows, cols) = blocks
        .filter(|&(w, h)| {
            let (x, y, ..) = read.read.window.unwrap_or_default();
            rows < oh
                && !rows.is_multiple_of(h)
                && h.is_multiple_of(unit)
                && w.is_multiple_of(unit_cols)
                && x % w as f64 == 0.0
                && y % h as f64 == 0.0
                && h <= 4 * super::strips::strip_rows(w, bands, 8, None)
        })
        .map_or((rows, ow), |(w, h)| (h, super::strips::strip_rows(h, bands, 8, Some(w))));
    let across = ow.div_ceil(cols);
    let written = super::strips::pipelined_queueing(
        oh.div_ceil(rows) * across,
        0,
        |i| {
            let (y, x) = (i / across * rows, i % across * cols);
            let (n, w) = (rows.min(oh - y), cols.min(ow - x));
            let data = if across == 1 { read.rows(src, y, n)? } else { read.columns(x, w).rows(src, y, n)? };
            Ok(([0, y, x], [bands, n, w], data.raster.data))
        },
        |_, (offset, shape, data)| out.write_block(offset, shape, &data),
    )
    .and_then(|()| out.finish());
    if let Err(e) = written {
        if let Err(cleanup) = out.remove() {
            let shown = crate::vfs::shown_local_path(path);
            crate::warnings::warn(format!("the incomplete Zarr store {shown} was not removed: {cleanup}"));
        }
        return Err(e);
    }
    Ok(())
}

/// Whether the output is the whole source as it is.
fn is_whole_copy(src: &LazyRaster, read: &LazyRead, o: &TranslateOptions, overview: OverviewSelection) -> bool {
    read.whole && read.copy && read.read.bands.iter().copied().eq(1..=src.band_count()) && copies_as_is(o, true, true, overview)
}

/// The virtual overviews ([`virtual_overview_sizes`]) a COG written from `read` copies: those of an
/// output that is not a copy of the source as it is, whose overviews are copied as they are.
fn virtual_levels(
    src: &LazyRaster,
    read: &LazyRead,
    o: &TranslateOptions,
    overview: OverviewSelection,
    driver: Option<crate::formats::RasterDriver>,
    options: &crate::RasterWriteOptions,
    source_mask: bool,
) -> Result<Vec<VirtualLevel>> {
    let as_is = is_whole_copy(src, read, o, overview) && !src.has_mask();
    if as_is || driver != Some(crate::formats::RasterDriver::Cog) {
        return Ok(Vec::new());
    }
    let Some(count) = virtual_overview_plan(src, read, options, source_mask)? else { return Ok(Vec::new()) };
    let mut levels = virtual_overview_sizes(src, read);
    // `OVERVIEW_COUNT` keeps the first levels, as GDAL's COG driver copies that many of the VRT's.
    if let Some(count) = count {
        levels.truncate(count);
    }
    Ok(levels)
}

/// `options` without the overview resampling, which GDAL ignores for the overviews it copies, as
/// the writer refuses it for overviews it is given.
fn without_overview_resampling(options: &crate::RasterWriteOptions) -> crate::RasterWriteOptions {
    let mut options = options.clone();
    options.overview_resampling = None;
    options.creation_options.retain(|(k, _)| !k.eq_ignore_ascii_case("OVERVIEW_RESAMPLING") && !k.eq_ignore_ascii_case("RESAMPLING"));
    options
}

/// `options` for a COG written whole that takes the virtual overviews `levels`
/// ([`virtual_overview_sizes`]) as the overviews it is given, which it writes as they are.
fn options_with_virtual_levels(
    src: &mut LazyRaster,
    read: &LazyRead,
    levels: &[VirtualLevel],
    options: &crate::RasterWriteOptions,
) -> Result<crate::RasterWriteOptions> {
    let mut options = without_overview_resampling(options);
    options.overview_data = levels
        .iter()
        .map(|&(size, reduction)| Ok(std::sync::Arc::new(read.level(src, size, reduction).rows(src, 0, size.1)?.raster)))
        .collect::<Result<_>>()?;
    Ok(options)
}

/// Whether GDAL's COG driver copies virtual overviews from the translated output ([`virtual_overview_sizes`]):
/// the output reads the source's own resolution choice, without a mask, explicit overview data or
/// factors, or a tiling scheme, and `OVERVIEWS` does not ask for computed ones or none. Returns
/// `Some(overview_count)` when virtual overviews apply.
fn virtual_overview_plan(
    src: &LazyRaster,
    read: &LazyRead,
    options: &crate::RasterWriteOptions,
    source_mask: bool,
) -> Result<Option<Option<usize>>> {
    use crate::drivers::gtiff_write::{OverviewsMode, TiffOptions};
    let tiling = options.creation_options.iter().any(|(k, _)| k.eq_ignore_ascii_case("TILING_SCHEME"));
    let mode = OverviewsMode::from_options(options)?;
    if read.read.overview != OverviewSelection::Auto
        || source_mask
        || options.mask.is_some()
        || tiling
        || src.is_complex()
        || src.overviews().is_empty()
        || !options.overview_data.is_empty()
        || !options.overviews.is_empty()
        || options.creation_options.iter().any(|(k, _)| k.eq_ignore_ascii_case("@COPY_SRC_OVERVIEWS"))
        || !mode.uses_existing()
    {
        return Ok(None);
    }
    // The options as they are written with the virtual overviews: without the overview resampling,
    // which GDAL ignores for them (area matched included), and with the overviews to copy.
    let mut probe = without_overview_resampling(options);
    probe.creation_options.push(("OVERVIEWS".into(), "AUTO".into()));
    let Some(parsed) = TiffOptions::from_write_options(&probe, true, None)? else {
        return Ok(None);
    };
    Ok(Some(parsed.overview_count))
}

/// How [`plan_lazy`] treats a source per-dataset mask.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MaskPlan {
    /// Do not read or check the source mask (`translate_lazy`, or an explicit `options.mask`).
    Skip,
    /// Propagate the source mask to the output (GeoTIFF or COG).
    Keep,
    /// Refuse a masked source when the output format cannot preserve dataset masks.
    Refuse,
}

/// How [`translate_lazy`] makes its output.
enum Planned {
    /// Translated from the source (or the level) read whole, with its translated per-dataset mask.
    Translated(RasterDataset, Option<Vec<u8>>),
    /// Read by window.
    Read(LazyRead),
}

/// The output of [`translate_lazy`] read by window: resampled from the source, then converted.
#[derive(Clone)]
struct LazyRead {
    /// The whole output's read.
    read: ResampledReadOptions,
    /// Whether the bands are read together (see [`translate_lazy`]).
    together: bool,
    /// The output's geotransform, before `-a_ullr`.
    gt: [f64; 6],
    /// The source's GCPs on the output's grid.
    gcps: Vec<crate::Gcp>,
    /// Whether the read is the whole image at full resolution, which keeps band statistics.
    whole: bool,
    /// Whether a strip of the output's rows read alone holds the values the whole read gives
    /// them, from a source whose windows are its whole read's ([`LazyRaster::reads_by_window`]):
    /// an output that copies a window of the source, or one resampled by nearest
    /// neighbour or a bilinear, cubic or cubic spline kernel from the overview `RasterIO`
    /// chooses. Other resamplings (average, RMS, mode, Lanczos) of a strip starting within a
    /// source row differ from the whole read's, as may a level read alone.
    by_strips: bool,
    /// Whether the output copies a window of the source, pixel for pixel.
    copy: bool,
    /// The selected TIFF image's packed width, retained while values stay in their type.
    sample_bits: Option<u16>,
    /// The conversion of the values read: type, nodata and georeferencing.
    values: TranslateOptions,
    /// The output's dataset items ([`translated_items`]), the same for every strip of rows.
    metadata: Vec<(String, String)>,
    /// Whether the selected level carries a per-dataset mask to propagate to the output.
    has_mask: bool,
}

/// A virtual overview: its size, and its reduction of the output's size before rounding.
type VirtualLevel = ((usize, usize), (f64, f64));

/// The overviews GDAL's COG driver copies from a `gdal_translate` output that is not a plain copy
/// of the source: the virtual overviews of its VRT (`VRTDataset::BuildVirtualOverviews`, GDAL
/// 3.13.3), one per overview of the source that is smaller than the output relative to the
/// window it reads, at that overview's reduction of the output's size rounded to the nearest pixel
/// (a size within a pixel of the source's own keeps it). The first level with a side under 128
/// pixels (either side) stops the list, unless it matches a source size. Each level is the same
/// read as the output's, at its size ([`LazyRead::level`]); an output with none of them gets
/// computed ones.
fn virtual_overview_sizes(src: &LazyRaster, read: &LazyRead) -> Vec<VirtualLevel> {
    let (fw, fh) = (src.header().raster.cols as f64, src.header().raster.rows as f64);
    let (ow, oh) = read.read.size;
    let (_, _, sw, sh) = read.read.window.unwrap_or((0.0, 0.0, fw, fh));
    let overviews = src.overviews();
    let mut known: Vec<(usize, usize)> = overviews.clone();
    known.push((fw as usize, fh as usize));
    known.sort_unstable();
    let mut sizes = Vec::new();
    for (lw, lh) in overviews {
        let (rx, ry) = (lw as f64 / fw, lh as f64 / fh);
        if rx >= ow as f64 / sw || ry >= oh as f64 / sh {
            continue;
        }
        let (mut w, mut h) = ((0.5 + ow as f64 * rx) as usize, (0.5 + oh as f64 * ry) as usize);
        match known.iter().find(|k| k.0.abs_diff(w) <= 1 && k.1.abs_diff(h) <= 1) {
            Some(&k) => (w, h) = k,
            None if w < 128 || h < 128 => break,
            None => {}
        }
        let prev = sizes.last().map_or((ow, oh), |&(s, _)| s);
        if w == 0 || h == 0 || w > prev.0 || h > prev.1 || (w == prev.0 && h == prev.1) {
            continue;
        }
        sizes.push(((w, h), (rx, ry)));
    }
    sizes
}

impl LazyRead {
    /// The read at `size`, one of the virtual overviews of the output ([`virtual_overview_sizes`]):
    /// the output's window over the source, mapped to the level as the VRT maps it: onto
    /// `reduction` times the output's size, which `size` rounds, so the window is `size` pixels
    /// of that scale, and may end past the source's edge by less than a pixel, as a VRT's does.
    /// The VRT's overview sources do not take the output's resampling: they read by nearest
    /// neighbour.
    fn level(&self, src: &LazyRaster, size: (usize, usize), reduction: (f64, f64)) -> LazyRead {
        let header = src.header();
        let (ow, oh) = self.read.size;
        let (x, y, w, h) = self.read.window.unwrap_or((0.0, 0.0, header.raster.cols as f64, header.raster.rows as f64));
        let (fx, fy) = (size.0 as f64 / (ow as f64 * reduction.0), size.1 as f64 / (oh as f64 * reduction.1));
        let (mut lw, mut lh) = (w * fx, h * fy);
        // A size snapped to a source overview's can ask for more than a pixel of the level past the
        // source's edge, which a read does not give: the window then ends at the edge.
        let (width, height) = (header.raster.cols as f64, header.raster.rows as f64);
        // The comparison leaves a part in a billion, as a strip's own window rounds its overrun.
        let near = 1.0 - 1e-9;
        if x + lw - width >= lw / size.0 as f64 * near {
            lw = width - x;
        }
        if y + lh - height >= lh / size.1 as f64 * near {
            lh = height - y;
        }
        let window = if self.read.window.is_none() && lw == w && lh == h { None } else { Some((x, y, lw, lh)) };
        LazyRead { read: ResampledReadOptions { window, size, resampling: Resampling::Nearest, ..self.read.clone() }, ..self.clone() }
    }

    /// The read of columns `x..x + w` of an output that copies a window of the source, for their
    /// pixels: the georeferencing stays the whole output's.
    fn columns(&self, x: usize, w: usize) -> LazyRead {
        let (ow, oh) = self.read.size;
        let (wx, wy, ..) = self.read.window.unwrap_or_default();
        let window = if (x, w) == (0, ow) { self.read.window } else { Some((wx + x as f64, wy, w as f64, oh as f64)) };
        LazyRead { read: ResampledReadOptions { window, size: (w, oh), ..self.read.clone() }, ..self.clone() }
    }

    fn strip_window(&self, y: usize, h: usize) -> Option<(f64, f64, f64, f64)> {
        let (_, oh) = self.read.size;
        if (y, h) == (0, oh) {
            self.read.window
        } else {
            self.read.window.map(|(wx, wy, wxs, wys)| {
                let ry = wys / oh as f64;
                (wx, wy + y as f64 * ry, wxs, h as f64 * ry)
            })
        }
    }

    /// Extra bytes per output sample held by [`Self::rows`] while converting a strip (a source
    /// strip kept live beside the allocated output strip during type conversion, scaling, or band
    /// remapping).
    fn reader_extra_elem(&self, src: &LazyRaster) -> usize {
        let o = &self.values;
        if self.kernel_buffer_type(src).is_some() {
            // The kernels' `f64` results.
            return crate::resampled_read::KERNEL_RESULT_BYTES;
        }
        let converts = o.scale.is_some()
            || o.exponent.is_some()
            || o.output_type.is_some_and(|t| t != src.data_type())
            || (!o.bands.is_empty() && !o.bands.iter().copied().eq(1..=self.read.bands.len()));
        if converts { src.data_type().size_bytes() } else { 0 }
    }

    /// The type the source is resampled into when it is the output's and not the source's.
    fn kernel_buffer_type(&self, src: &LazyRaster) -> Option<DataType> {
        self.values
            .output_type
            .filter(|_| !self.copy && self.read.resampling != Resampling::Nearest)
            .and_then(|t| crate::resampled_read::kernel_buffer_type(src.data_type(), t))
    }

    /// Rows `y..y + h` of the output, as the whole output holds them: the window of the source
    /// they cover read into them, as GDAL reads a chunk of a virtual dataset's rows. The rows of
    /// the whole output are its whole read.
    fn rows(&self, src: &mut LazyRaster, y: usize, h: usize) -> Result<RasterDataset> {
        let (ow, oh) = self.read.size;
        let read = if (y, h) == (0, oh) {
            self.read.clone()
        } else {
            ResampledReadOptions { window: self.strip_window(y, h), size: (ow, h), ..self.read.clone() }
        };
        let (mut resized, pixels) = match self.kernel_buffer_type(src) {
            Some(buffer) => {
                let (header, pixels) = src.read_resampled_into(&read, self.together, buffer)?;
                (header, Some(pixels))
            }
            None if self.together => (src.read_resampled(&read)?, None),
            None => (src.read_resampled_by_band(&read)?, None),
        };
        if let Some(bits) = self.sample_bits {
            resized.set_sample_bits(bits);
        }
        let mut gt = self.gt;
        gt[0] += y as f64 * gt[2];
        gt[3] += y as f64 * gt[5];
        resized.set_geo_transform(gt);
        resized.gcps = self
            .gcps
            .iter()
            .cloned()
            .map(|mut g| {
                g.line -= y as f64;
                g
            })
            .collect();
        let mut out = match pixels {
            Some(pixels) => translate_pixels(&resized, &self.values, Some(pixels), OverviewSelection::Auto, None)?,
            None => translate_owned(resized, &self.values)?,
        };
        out.raster.metadata.clone_from(&self.metadata);
        self.keep_unreferenced(src, &mut out);
        Ok(out)
    }

    /// Marks `out` as having no geotransform when `src` has none and `-a_ullr` gives it none.
    fn keep_unreferenced(&self, src: &LazyRaster, out: &mut RasterDataset) {
        if self.values.assign_ullr.is_none() && !src.geotransform_present() {
            out.geotransform_present = Some(false);
        }
    }

    /// Rows `y..y + h` of the output's per-dataset mask, resampled by nearest neighbour as
    /// `gdal_translate` resamples a VRT's `GMF_PER_DATASET` mask band (GDAL 3.12+).
    fn mask_rows(&self, src: &mut LazyRaster, y: usize, h: usize) -> Result<Vec<u8>> {
        let (ow, _) = self.read.size;
        let read = ResampledReadOptions {
            bands: vec![1],
            window: self.strip_window(y, h),
            size: (ow, h),
            resampling: Resampling::Nearest,
            overview: self.read.overview,
        };
        src.read_resampled_dataset_mask(&read)
    }

    /// The header of the whole output, of `oh` rows, from `first`, its first rows (their pixels
    /// taken out): their description, with the whole output's georeferencing, GCPs and band
    /// statistics.
    fn header(&self, src: &LazyRaster, first: RasterDataset, oh: usize) -> RasterDataset {
        let mut header = first;
        header.raster.rows = oh;
        let ow = self.read.size.0;
        let gt = match self.values.assign_ullr {
            Some((ulx, uly, lrx, lry)) => [ulx, (lrx - ulx) / ow as f64, 0.0, uly, 0.0, (lry - uly) / oh as f64],
            None => self.gt,
        };
        header.set_geo_transform(gt);
        self.keep_unreferenced(src, &mut header);
        // `-a_ullr` drops the GCPs, as `translate` does.
        if self.values.assign_ullr.is_none() {
            header.gcps = self.gcps.clone();
        }
        // A whole read keeps the source's band statistics, unless the values change.
        if self.whole {
            header.band_metadata = src.bands_metadata(&self.read.bands);
            if self.values.output_type.is_some_and(|t| t != src.data_type()) || self.values.assign_nodata.is_some() {
                for band in &mut header.band_metadata {
                    band.items.retain(|(key, _)| !key.starts_with("STATISTICS_"));
                }
            }
            if retains_color_tables(
                src.data_type(),
                self.values.output_type.unwrap_or(src.data_type()),
                self.values.scale.is_some(),
                self.values.exponent.is_some(),
                self.read.resampling == Resampling::Nearest,
                src.is_complex(),
            ) {
                if let Some(&first_band) = self.read.bands.first() {
                    header.color_table = src.band_color_table(first_band).to_vec();
                }
                if let Some(first) = header.band_metadata.first_mut() {
                    first.color_table.clear();
                }
                for (out_idx, &src_band) in self.read.bands.iter().enumerate().skip(1) {
                    if let Some(md) = header.band_metadata.get_mut(out_idx) {
                        md.color_table = src.band_color_table(src_band).to_vec();
                    }
                }
            } else {
                header.color_table.clear();
                for band in &mut header.band_metadata {
                    band.color_table.clear();
                    if band.color_interp.as_deref().is_some_and(|c| c.eq_ignore_ascii_case("Palette")) {
                        band.color_interp = Some("Gray".into());
                    }
                }
            }
        }
        header
    }
}

fn retains_color_tables(
    src_type: DataType,
    out_type: DataType,
    scale_present: bool,
    exponent_present: bool,
    nearest: bool,
    complex: bool,
) -> bool {
    out_type == src_type && !scale_present && !exponent_present && nearest && !complex
}

/// Plans [`translate_lazy`]: the output translated from the source read whole, or its read.
fn plan_lazy(src: &mut LazyRaster, o: &TranslateOptions, overview: OverviewSelection, mask_plan: MaskPlan) -> Result<Planned> {
    let header = src.header();
    let full = geometry(&header, o)?;
    let count = header.raster.bands;
    let bands: Vec<usize> = if o.bands.is_empty() { (1..=count).collect() } else { o.bands.clone() };
    if let Some(b) = bands.iter().find(|b| **b == 0 || **b > count) {
        return Err(Error::InvalidArgument(format!("band {b} does not exist (the raster has {count})")));
    }
    let overviews = src.overviews();
    let fixed = crate::resampled_read::fixed_level(overview, &overviews, full.size.0);
    let (selection, level) = match fixed {
        Some(Some(i)) => (OverviewSelection::Level(i), Some(i)),
        Some(None) => (OverviewSelection::None, None),
        None => (OverviewSelection::Auto, None),
    };
    // A level read alone (`-ovr`): the window on its grid (scaled to it, or converted through
    // ground coordinates for a level placed apart), the output's geotransform from its own, and,
    // without an output size, explicit level numbers use its resolution.
    // AUTO-n keeps the full-resolution output size, as GDAL 3.13.3 does.
    // The level's header keeps the source's GCPs on the level's grid, as its window reads
    // (`read_window`) and GDAL's overview datasets give them. `set_geo_transform` clears them, so
    // they are scaled before and set back after.
    let (level_header, level_options, own_grid) = match level {
        Some(i) => {
            let (lw, lh) = overviews[i];
            let (w, h) = (header.raster.cols as f64, header.raster.rows as f64);
            let (rx, ry) = (w / lw as f64, h / lh as f64);
            let mut lh_ds = header.clone();
            (lh_ds.raster.cols, lh_ds.raster.rows) = (lw, lh);
            let level_gcps: Vec<_> = header
                .gcps
                .iter()
                .cloned()
                .map(|mut g| {
                    (g.pixel, g.line) = (g.pixel * lw as f64 / w, g.line * lh as f64 / h);
                    g
                })
                .collect();
            lh_ds.set_geo_transform(src.level_geo_transform(Some(i))?);
            lh_ds.gcps = level_gcps;
            let (x, y, xs, ys) = full.win;
            // The window on the level's own grid: scaled, or, for an explicit window of a level
            // placed apart from the scaled full resolution (a GeoZarr multiscales level's own
            // `spatial:transform`), the same ground window on its grid. The whole level is copied
            // on its own grid.
            let (bgt, lgt) = (header.geo_transform(), lh_ds.geo_transform());
            let scaled = [bgt[0], bgt[1] * rx, bgt[2] * ry, bgt[3], bgt[4] * rx, bgt[5] * ry];
            let windowed = o.src_win.is_some() || o.proj_win.is_some();
            // A rotated grid's window is scaled: the conversion to the level's grid below maps each
            // axis on its own, ignoring the off-diagonal terms. A level placed as scaled to within
            // rounding is scaled too (`placed_apart`).
            let own_grid = windowed && crate::cog::placed_apart(&lgt, &scaled);
            let src_win = if !own_grid {
                (x / rx, y / ry, xs / rx, ys / ry)
            } else {
                let (px, py) = (|g: f64| (g - lgt[0]) / lgt[1], |g: f64| (g - lgt[3]) / lgt[5]);
                let (x0, y0) = (px(bgt[0] + x * bgt[1]), py(bgt[3] + y * bgt[5]));
                (x0, y0, px(bgt[0] + (x + xs) * bgt[1]) - x0, py(bgt[3] + (y + ys) * bgt[5]) - y0)
            };
            // Without an output size, the level's resolution: the full resolution's size over the
            // size ratio, or, on the level's own grid, the window's size in its pixels (whose size
            // need not be the full resolution's times the ratio).
            let level_pixels = |n: f64| ((n - 0.001).ceil() as usize).max(1);
            let (ow, oh) = if o.out_size.is_some() || o.resolution.is_some() || matches!(overview, OverviewSelection::AutoOffset(_)) {
                full.size
            } else if own_grid {
                (level_pixels(src_win.2), level_pixels(src_win.3))
            } else {
                (level_pixels(full.size.0 as f64 / rx), level_pixels(full.size.1 as f64 / ry))
            };
            let lo = TranslateOptions {
                src_win: Some(src_win),
                proj_win: None,
                proj_win_srs: None,
                out_size: Some((Size::Pixels(ow), Size::Pixels(oh))),
                ..o.clone()
            };
            (lh_ds, lo, own_grid)
        }
        None => (header, o.clone(), false),
    };
    let resampling = o.resampling.unwrap_or_default();
    let nearest = resampling == Resampling::Nearest;
    let geom = match level {
        Some(_) => {
            // The output's size, set above; `-tr` sets the output's resolution.
            let mut g = geometry(&level_header, &TranslateOptions { resolution: None, ..level_options.clone() })?;
            if let Some((xr, yr)) = o.resolution {
                g.gt[1] = xr;
                g.gt[5] = if g.gt[5] > 0.0 { yr } else { -yr };
                if !nearest && let Some((_, d)) = &mut g.rects {
                    // With resampling, GDAL maps the window to the output at the resolution.
                    let src_gt = level_header.geo_transform();
                    d[2] = g.win.2 * src_gt[1] / xr;
                    d[3] = g.win.3 * (src_gt[5] / g.gt[5]).abs();
                }
            }
            g
        }
        None => full,
    };
    let (ow, oh) = geom.size;
    let (x, y, xs, ys) = geom.win;
    // The dataset items of the source, which a window read may not carry: an explicit level
    // (`-ovr`) keeps them too, `level_header` taking only the level's size, geotransform and GCPs. The
    // window is compared with the level's size exactly, as `GDALTranslate` compares its window
    // scaled to the level (by the same divisions) with it.
    let level_size = (level_header.raster.cols, level_header.raster.rows);
    let metadata = translated_items(&level_header, o, geom.win, level_size, &bands, overview);
    // The window within the raster, mapped onto the whole output (or, with `-tr` and resampling,
    // most of its last row or column): the window of the output requested from the source, as
    // `gdal_translate`'s VRT source requests it (`VRTSimpleSource::GetSrcDstWindow`), possibly
    // past the raster's edge by less than an output pixel.
    // `s` and `d` are the window and its destination clamped to the raster (`fix_windows`): a
    // window past the raster's edge maps onto part of the output. A level read alone (`-ovr`,
    // including `NONE`) scales and clamps its request to the level again (`fixed_request`), so a
    // window past its edge is translated from the level read whole.
    let request = geom.rects.and_then(|(s, d)| {
        if fixed.is_some() && s != [x, y, xs, ys] {
            return None;
        }
        if d == [0.0, 0.0, ow as f64, oh as f64] {
            return Some((s[0], s[1], s[2], s[3]));
        }
        // The output's pixels the destination reaches into, as GDAL counts them (to within
        // 0.001): all of them, the window then requested past its end in proportion.
        let reaches = |end: f64, n: usize| (end - 1e-3).ceil() >= n as f64;
        let covers = d[0] <= 0.0 && d[1] <= 0.0 && reaches(d[0] + d[2], ow) && reaches(d[1] + d[3], oh);
        let (rx, ry) = (s[2] / d[2], s[3] / d[3]);
        covers.then(|| (s[0] - d[0] * rx, s[1] - d[1] * ry, ow as f64 * rx, oh as f64 * ry))
    });
    let source_type = src.data_type();
    let palette_read =
        matches!(resampling, Resampling::Average | Resampling::Rms) && bands.iter().any(|&b| src.level_band_has_color_table(b, level));
    let reads_lazily = (src.is_lazy() || !overviews.is_empty() || palette_read)
        && o.scale.is_none()
        && o.exponent.is_none()
        && (nearest || !src.is_complex())
        && matches!(
            resampling,
            Resampling::Nearest
                | Resampling::Bilinear
                | Resampling::Cubic
                | Resampling::CubicSpline
                | Resampling::Lanczos
                | Resampling::Average
                | Resampling::Rms
                | Resampling::Mode
        );
    let lazy = reads_lazily && request.is_some();
    // A window past the raster's edge (or, for a level read alone, clamped to the level) has no
    // request: it is translated from the part of the raster or level the clamped window and its
    // kernels reach (`crop`), not from the raster or level read whole. Rows and columns of margin
    // cover the taps of any kernel and the chunks GDAL's average reads; the pixels translated
    // keep their place, so the output is the one translated from the whole.
    // Only two kinds of source are cut. One is a source whose windows read the parts they cover
    // (`reads_by_window`): a GeoTIFF, a COG, PNG, JPEG, GeoPackage, HFA, or a VRT of such sources
    // copied or read by nearest neighbour. The other is a Zarr store: a window reads only the chunks it
    // covers, even in a group that lists its arrays (which reports `false` because it is written
    // from the whole read). Any other source is still read whole, at a level too. That includes
    // a VRT of warped or pansharpened sources, since a warp of part of it need not be the part of
    // its warp. A raster held in memory is translated as it is.
    let windows_read_parts = src.reads_by_window() || src.driver() == crate::formats::RasterDriver::Zarr;
    let held_in_memory = level.is_none() && src.dataset().is_some();
    // The part is cut for the source and destination windows `translate_pixels` will map, which it
    // computes from `level_header` and `level_options`. `geom` can differ: with `-tr` and
    // resampling it maps the window at the resolution, a different destination and so a different
    // downsampling ratio. Cut from `translate_pixels`' own windows, every kernel tap is in the part.
    let crop = match geom.rects {
        Some(_) if reads_lazily && !lazy && !palette_read && windows_read_parts && !held_in_memory => {
            let g = geometry(&level_header, &level_options)?;
            g.rects.and_then(|(s, d)| window_part(s, d, level_size, g.size))
        }
        _ => None,
    };
    let level_has_mask = level.map_or_else(|| src.has_mask(), |i| src.level_has_own_mask(i));
    if mask_plan == MaskPlan::Refuse && level_has_mask {
        return Err(Error::InvalidArgument("this output format does not preserve dataset masks; write GeoTIFF or COG".into()));
    }
    let keep_mask = mask_plan == MaskPlan::Keep && level_has_mask;
    if !lazy {
        if palette_read {
            return Err(Error::Unsupported("palette Average/RMS translation does not support partial output coverage or scaling".into()));
        }
        let mut out = match (crop, level) {
            (Some(c), _) => {
                let part = src.read_window(c, &crate::WindowOptions { bands: Vec::new(), overview: level })?;
                let placement = Placement { whole: &level_header, col0: c.x, row0: c.y };
                translate_pixels(&part, &level_options, None, OverviewSelection::Auto, Some(placement))?
            }
            (None, Some(i)) => {
                let (lw, lh) = overviews[i];
                let ds = src.read_window(crate::Window::full(lw, lh), &crate::WindowOptions { bands: Vec::new(), overview: Some(i) })?;
                translate_owned(ds, &level_options)?
            }
            (None, None) => match src.dataset() {
                Some(ds) => translate(ds, o)?,
                None => translate_owned(src.read()?, o)?,
            },
        };
        out.raster.metadata = metadata;
        let mask = if keep_mask {
            let (lw, lh) = level_size;
            // The part of the mask the pixels were translated from.
            let part = crop.unwrap_or(crate::Window::full(lw, lh));
            match src.read_level_mask(part, level)? {
                Some(src_mask) => {
                    let n = crate::dataset::fallible::len(&[ow, oh], "a translated mask")?;
                    let mut dst_mask = crate::dataset::fallible::filled(n, 0u8, "a translated mask")?;
                    let (s, d) =
                        geom.rects.ok_or_else(|| Error::InvalidArgument("the source window does not intersect the raster".into()))?;
                    let mask_raster = crate::raster::Raster::from_data_native(
                        crate::raster::RasterConfig {
                            cols: part.width,
                            rows: part.height,
                            bands: 1,
                            data_type: DataType::U8,
                            ..Default::default()
                        },
                        RasterData::U8(src_mask),
                    )?;
                    let read = SourceRead {
                        values: super::BandView::of(&mask_raster, 0),
                        valid: None,
                        width: lw,
                        height: lh,
                        row0: part.y,
                        col0: part.x,
                        stride: part.width,
                        src_type: DataType::U8,
                        src_rect: s,
                        dst_rect: d,
                        resampling: Resampling::Nearest,
                        working_float: false,
                        invalid_value: None,
                        within_rects: false,
                    };
                    read.read_with_retained(ow, oh, &mut dst_mask, 0, |x| x as u8)?;
                    Some(dst_mask)
                }
                None => None,
            }
        } else {
            None
        };
        return Ok(Planned::Translated(out, mask));
    }
    // The request in full-resolution pixels, which `read_resampled` scales to a level read
    // alone as `gdal_translate -ovr` does, rounding it there as the VRT source does. A window on
    // the level's own grid is not the full-resolution window scaled: it is in level pixels, and is
    // converted here to full-resolution pixels (times the size ratio) for that read to divide back.
    let window = request.map(|r| match level {
        Some(_) if r == geom.win && !own_grid => full.win,
        Some(i) => {
            let (lw, lh) = overviews[i];
            let (sx, sy) = (src.width() as f64 / lw as f64, src.height() as f64 / lh as f64);
            (r.0 * sx, r.1 * sy, r.2 * sx, r.3 * sy)
        }
        None => (round_if_close(r.0), round_if_close(r.1), round_if_close(r.2), round_if_close(r.3)),
    });
    let read = ResampledReadOptions { bands: bands.clone(), window, size: geom.size, resampling, overview: selection };
    let gcps = level_header
        .gcps
        .iter()
        .cloned()
        .map(|mut g| {
            g.pixel = (g.pixel - x) * ow as f64 / xs;
            g.line = (g.line - y) * oh as f64 / ys;
            g
        })
        .collect();
    // As `LazyRaster::resampled_dataset` tells a read of the whole image at full resolution.
    let (w, h) = (src.width() as f64, src.height() as f64);
    let whole = level.is_none() && read.window == Some((0.0, 0.0, w, h)) && (ow as f64, oh as f64) == (w, h);
    let copy = level.is_none()
        && read
            .window
            .is_some_and(|(wx, wy, wxs, wys)| [wx, wy, wxs, wys].iter().all(|v| v.fract() == 0.0) && (wxs, wys) == (ow as f64, oh as f64));
    // gdal_translate's virtual dataset reads its bands together when they are the source's
    // first ones in order (`VRTDataset::CheckCompatibleForDatasetIO`). A copy reads the same
    // values either way, so its bands are read together: a Zarr chunk holding many bands is then
    // fetched and decoded once, not once per band. A VRT read whole is the exception: reading
    // several bands holds them all as 8-byte values at once, so its bands are read one by one.
    let whole_vrt = src.driver() == crate::formats::RasterDriver::VRT && !src.reads_by_window();
    let together = (copy && !whole_vrt) || bands.iter().enumerate().all(|(i, &b)| b == i + 1);
    // A level read alone (`--overview NONE` or a level) rounds each request's window to whole
    // pixels within 0.001 (`fixed_request`): a strip's own origin may round off the whole
    // output's sampling grid.
    // A source whose windows are not its whole read's (a VRT of resampled sources) is read whole.
    let by_strips = src.reads_by_window()
        && (copy
            || (fixed.is_none()
                && matches!(resampling, Resampling::Nearest | Resampling::Bilinear | Resampling::Cubic | Resampling::CubicSpline)));
    let values = TranslateOptions {
        output_type: o.output_type,
        assign_nodata: o.assign_nodata,
        assign_srs: o.assign_srs.clone(),
        assign_ullr: o.assign_ullr,
        ..Default::default()
    };
    let sample_bits = o
        .output_type
        .is_none_or(|t| t == source_type)
        .then(|| {
            if !copy && matches!(selection, OverviewSelection::Auto | OverviewSelection::AutoOffset(_)) {
                src.widest_sample_bits()
            } else {
                src.level_sample_bits(level)
            }
        })
        .flatten();
    Ok(Planned::Read(LazyRead {
        read,
        together,
        gt: geom.gt,
        gcps,
        whole,
        by_strips,
        copy,
        sample_bits,
        values,
        metadata,
        has_mask: keep_mask,
    }))
}

/// The part of a raster of `size` pixels that translating its source window `s` (clamped to it)
/// into the destination window `d` of an output of `out` pixels reads, with every resampling method:
/// what the widest of `RasterIO`'s kernels reads, and, for a rescaled output, the window and, around
/// it, as many pixels as the widest kernel (Lanczos, 3 pixels) stretched by the downsampling
/// ratio reaches, plus 3 for the pixels the chunked average and area methods round out to (the
/// chunks of `GDALRasterBand::RasterIOResampled()` in GDAL 3.13.3, as `ops::vrt` cuts them).
/// `None` when that is the whole raster (or nothing).
fn window_part(s: [f64; 4], d: [f64; 4], (w, h): (usize, usize), out: (usize, usize)) -> Option<crate::Window> {
    let span = |off: f64, len: f64, dst: f64, n: usize| {
        // A margin past the size is clamped to it anyway: capped there, and saturating, so it
        // cannot overflow (on 32-bit targets too).
        let margin = ((len / dst).max(1.0).ceil().min(n as f64) as usize).saturating_mul(3).saturating_add(3);
        let start = (off.floor().max(0.0) as usize).saturating_sub(margin).min(n);
        let end = ((off + len).ceil().max(0.0) as usize).saturating_add(margin).min(n);
        (start, end.max(start))
    };
    let ((mut x0, mut x1), (mut y0, mut y1)) = (span(s[0], s[2], d[2], w), span(s[1], s[3], d[3], h));
    // The output's pixels are whole: the kernels' downsampling ratio is not exactly `s` over `d`.
    if let Some(window) = super::vrt::src_dst_window(s, d, (w, h), false, (0.0, 0.0, out.0 as f64, out.1 as f64), out)
        && window.out_size.0 > 0
        && window.out_size.1 > 0
    {
        let (x, y, xs, ys) = crate::resampled_read::held_read((w, h), &window, Resampling::Lanczos, None).region();
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + xs), y1.max(y + ys));
    }
    (x1 > x0 && y1 > y0 && (x1 - x0, y1 - y0) != (w, h)).then(|| crate::Window::new(x0, y0, x1 - x0, y1 - y0))
}

/// A value within 0.001 of a whole number, rounded to it, as `gdal_translate`'s VRT source rounds
/// its request (`RoundIfCloseToInt`).
pub(crate) fn round_if_close(v: f64) -> f64 {
    let closest = (v + 0.5).floor();
    if (v - closest).abs() < 1e-3 { closest } else { v }
}

/// The smallest and largest valid values.
fn min_max(values: super::BandView, valid: Option<&[bool]>) -> Option<(f64, f64)> {
    let mut it = (0..values.len()).map(|i| (i, values.get(i))).filter(|(i, v)| !v.is_nan() && valid.is_none_or(|m| m[*i])).map(|(_, v)| v);
    let first = it.next()?;
    Some(it.fold((first, first), |(a, b), v| (a.min(v), b.max(v))))
}

/// GDAL's `FixSrcDstWindow()`: clamps the source window to the raster and shrinks the destination
/// window in proportion.
fn fix_windows(s: &mut [f64; 4], d: &mut [f64; 4], w: f64, h: f64) -> bool {
    let (mut modified_x, mut modified_y) = (false, false);
    let (mut sxo, mut syo, mut sxs, mut sys) = (s[0], s[1], s[2], s[3]);
    if sxo < 0.0 {
        sxs += sxo;
        sxo = 0.0;
        modified_x = true;
    }
    if syo < 0.0 {
        sys += syo;
        syo = 0.0;
        modified_y = true;
    }
    if sxo + sxs > w {
        sxs = w - sxo;
        modified_x = true;
    }
    if syo + sys > h {
        sys = h - syo;
        modified_y = true;
    }
    if !modified_x && !modified_y {
        return true;
    }
    if sxs <= 0.0 || sys <= 0.0 {
        return false;
    }
    let (dxo, dyo, dxs, dys) = (d[0], d[1], d[2], d[3]);
    if modified_x {
        let ratio = dxs / s[2];
        d[0] = dxo + (sxo - s[0]) * ratio;
        d[2] = sxs * ratio;
    }
    if modified_y {
        let ratio = dys / s[3];
        d[1] = dyo + (syo - s[1]) * ratio;
        d[3] = sys * ratio;
    }
    *s = [sxo, syo, sxs, sys];
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::{Raster, RasterConfig};

    /// GDAL 3.12.1 rounds Byte bilinear reads before retyping; nearest UInt32 stays exact.
    #[test]
    fn non_convolution_retyping_keeps_source_precision_in_the_legacy_profile() {
        let config = RasterConfig { cols: 8, rows: 1, bands: 1, data_type: DataType::U8, ..Default::default() };
        let source = RasterDataset::new(Raster::from_data_native(config, RasterData::U8(vec![0, 0, 0, 15, 15, 0, 0, 0])).unwrap(), false);
        let options = TranslateOptions {
            out_size: Some((Size::Pixels(32), Size::Pixels(1))),
            output_type: Some(DataType::F64),
            resampling: Some(Resampling::Bilinear),
            ..Default::default()
        };
        let output = crate::config::with_options(&[("TERRIO_GDAL_COMPAT", "3.12")], || translate(&source, &options).unwrap());
        let row = [
            0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 2., 6., 9., 13., 15., 15., 15., 15., 13., 9., 6., 2., 0., 0., 0., 0., 0., 0., 0., 0.,
            0., 0.,
        ];
        assert_eq!(output.raster.data.to_f64_vec(), row);
        let options = TranslateOptions { scale: Some(Scale { src: Some((0.0, 15.0)), dst: Some((0.0, 30.0)) }), ..options };
        let output = crate::config::with_options(&[("TERRIO_GDAL_COMPAT", "3.12")], || translate(&source, &options).unwrap());
        assert_eq!(output.raster.data.to_f64_vec(), row.map(|value| value * 2.0));

        let config = RasterConfig { cols: 1, rows: 1, bands: 1, data_type: DataType::U32, ..Default::default() };
        let source = RasterDataset::new(Raster::from_data_native(config, RasterData::U32(vec![16_777_217])).unwrap(), false);
        let options = TranslateOptions {
            out_size: Some((Size::Pixels(2), Size::Pixels(1))),
            output_type: Some(DataType::F64),
            resampling: Some(Resampling::Nearest),
            ..Default::default()
        };
        for version in ["3.12", "3.13"] {
            let output = crate::config::with_options(&[("TERRIO_GDAL_COMPAT", version)], || translate(&source, &options).unwrap());
            assert_eq!(output.raster.data.to_f64_vec(), [16_777_217.; 2]);
        }
    }

    /// A raster of one row, as [`translate`] takes it and as [`translate_lazy`] reads it from a file.
    fn translated_row(data: RasterData, nodata: Option<f64>, o: &TranslateOptions) -> Vec<f64> {
        let config = RasterConfig {
            cols: data.len(),
            rows: 1,
            bands: 1,
            data_type: data.data_type(),
            nodata: nodata.unwrap_or(-9999.0),
            ..Default::default()
        };
        let source = RasterDataset::new(Raster::from_data_native(config, data).unwrap(), nodata.is_some());
        let held = translate(&source, o).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("row.tif");
        crate::write_raster_dataset(&source, path.to_str().unwrap(), &Default::default()).unwrap();
        let mut lazy = LazyRaster::open(path.to_str().unwrap()).unwrap();
        let read = translate_lazy(&mut lazy, o, OverviewSelection::Auto).unwrap();
        assert_eq!(read.raster.data_type, o.output_type.unwrap());
        assert_eq!(read.raster.data.to_f64_vec(), held.raster.data.to_f64_vec());
        held.raster.data.to_f64_vec()
    }

    /// GDAL 3.13.3 resamples in a type the source sets and stores the results in the output's type,
    /// where valid ones that would be the nodata value take the next value.
    #[test]
    fn retyped_results_stay_off_the_nodata_value() {
        let options = |resampling, output_type, cols| TranslateOptions {
            out_size: Some((Size::Pixels(cols), Size::Pixels(1))),
            output_type: Some(output_type),
            resampling: Some(resampling),
            ..Default::default()
        };
        for (resampling, output_type, expected) in [
            (Resampling::Bilinear, DataType::U8, [1., 1., 1., 1., 3., 4., 6., 153., 255.]),
            (Resampling::Bilinear, DataType::I32, [-8., -6., -4., -4., 3., 4., 6., 153., 300.]),
            (Resampling::Bilinear, DataType::F32, [-8., -6., -4., -4., 3., 3.5, 5.5, 153., 300.]),
            (Resampling::Cubic, DataType::U8, [1., 1., 1., 1., 4., 1., 1., 162., 255.]),
            (Resampling::Cubic, DataType::I32, [-8., -6., -4., -10., 4., 1., -11., 162., 319.]),
            (Resampling::CubicSpline, DataType::U8, [1., 1., 1., 1., 3., 4., 34., 150., 255.]),
            (Resampling::Lanczos, DataType::U8, [1., 1., 1., 1., 22., 1., 1., 172., 255.]),
            (Resampling::Average, DataType::U8, [0., 0., 0., 0., 3., 3., 6., 153., 255.]),
            (Resampling::Rms, DataType::I32, [8., 6., 4., 0., 3., 3., 6., 212., 300.]),
            (Resampling::Mode, DataType::F32, [-8., -8., -4., 0., 3., 3., 6., 6., 300.]),
        ] {
            let row = translated_row(RasterData::I16(vec![-8, -4, 0, 3, 6, 300]), Some(0.0), &options(resampling, output_type, 9));
            assert_eq!(row, expected, "{resampling:?} {output_type:?}");
        }
        // Overshoot past the source's largest value fits the output's type.
        let bytes = RasterData::U8(vec![1, 255, 255, 0, 1, 255]);
        assert_eq!(
            translated_row(bytes.clone(), Some(0.0), &options(Resampling::Cubic, DataType::U16, 12)),
            [1., 49., 199., 272., 261., 263., 389., 1., 1., 54., 202., 277.]
        );
        assert_eq!(
            translated_row(bytes, Some(0.0), &options(Resampling::Cubic, DataType::I16, 12)),
            [-21., 49., 199., 272., 261., 263., 389., -178., -30., 54., 202., 277.]
        );
        // Results without a valid pixel are the 64-bit nodata value, clamped to the output's type.
        let long = RasterData::I64(vec![-9999, -9999, -9999, 3, 6, 300, -9999, 8]);
        for (resampling, output_type, expected) in [
            (Resampling::Bilinear, DataType::I32, [-9999., 4., 132., 81.]),
            (Resampling::Average, DataType::F32, [-9999., 3., 153., 8.]),
            (Resampling::Average, DataType::F64, [-9999., 3., 153., 8.]),
            (Resampling::Rms, DataType::U64, [0., 3., 212., 8.]),
            (Resampling::Rms, DataType::U8, [0., 3., 212., 8.]),
        ] {
            let row = translated_row(long.clone(), Some(-9999.0), &options(resampling, output_type, 4));
            assert_eq!(row, expected, "Int64 {resampling:?} {output_type:?}");
        }
        // The first of the values as frequent, as for an output of the source's type.
        let floats = RasterData::F32(vec![5.5, 1.25, 2.5, 2.5, 9.75, 4.0]);
        assert_eq!(translated_row(floats, None, &options(Resampling::Mode, DataType::F64, 3)), [5.5, 2.5, 9.75]);
    }

    /// A nodata value an `f64` cannot hold is stored exactly in the other 64-bit type, where GDAL
    /// 3.13.3 writes the nearest `f64`.
    #[test]
    fn retyped_64_bit_nodata_values_are_exact() {
        const NODATA: i64 = (1 << 53) + 1;
        let config = RasterConfig { cols: 4, rows: 1, bands: 1, data_type: DataType::I64, nodata: NODATA as f64, ..Default::default() };
        let data = RasterData::I64(vec![NODATA, NODATA, 4, 6]);
        let mut source = RasterDataset::new(Raster::from_data_native(config, data).unwrap(), true);
        source.integer_nodata = Some(NODATA.into());
        let options = TranslateOptions {
            out_size: Some((Size::Pixels(2), Size::Pixels(1))),
            output_type: Some(DataType::U64),
            resampling: Some(Resampling::Average),
            ..Default::default()
        };
        let out = translate(&source, &options).unwrap();
        assert!(matches!(&out.raster.data, RasterData::U64(v) if v[..] == [NODATA as u64, 5]), "{:?}", out.raster.data.to_f64_vec());
        // Mode picks a valid value, as exact.
        source.raster.data = RasterData::I64(vec![NODATA + 2, NODATA + 2, 4, 4]);
        let out = translate(&source, &TranslateOptions { resampling: Some(Resampling::Mode), ..options }).unwrap();
        assert!(matches!(&out.raster.data, RasterData::U64(v) if v[..] == [NODATA as u64 + 2, 4]), "{:?}", out.raster.data.to_f64_vec());
    }

    /// GDAL 3.13.3 reads a resized output of another type from the overview `RasterIO` chooses.
    #[test]
    fn retyped_outputs_are_read_from_overviews() {
        let config = RasterConfig { cols: 512, rows: 512, bands: 1, data_type: DataType::I16, ..Default::default() };
        let values = (0..512 * 512).map(|i: i32| (i.wrapping_mul(7919) % 1000) as i16).collect();
        let source = RasterDataset::new(Raster::from_data_native(config, RasterData::I16(values)).unwrap(), false);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cog.tif");
        let write = crate::RasterWriteOptions {
            creation_options: vec![("BLOCKSIZE".into(), "128".into()), ("OVERVIEW_RESAMPLING".into(), "NEAREST".into())],
            driver: Some(crate::formats::RasterDriver::Cog),
            ..Default::default()
        };
        crate::write_raster_dataset(&source, path.to_str().unwrap(), &write).unwrap();
        let mut lazy = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert!(!lazy.overviews().is_empty());
        let retyped = TranslateOptions {
            out_size: Some((Size::Pixels(128), Size::Pixels(128))),
            output_type: Some(DataType::F64),
            resampling: Some(Resampling::Average),
            ..Default::default()
        };
        let native = TranslateOptions { output_type: None, ..retyped.clone() };
        let read =
            |lazy: &mut LazyRaster, o: &TranslateOptions, overview| translate_lazy(lazy, o, overview).unwrap().raster.data.to_f64_vec();
        // The level of the output's size is copied, not averaged from full resolution.
        assert_eq!(read(&mut lazy, &retyped, OverviewSelection::Auto), read(&mut lazy, &native, OverviewSelection::Auto));
        assert_ne!(read(&mut lazy, &retyped, OverviewSelection::Auto), read(&mut lazy, &retyped, OverviewSelection::None));
    }

    /// GDAL 3.12.1 reference values preserve source-type conversion before scaling/retyping.
    #[test]
    fn convolution_retyping_uses_the_configured_source_precision() {
        let reference: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/data/translate_convolution_source_precision.json")).unwrap();
        for case in reference["cases"].as_array().unwrap() {
            let bits = case["bits"].as_u64().unwrap() as u16;
            let maximum = ((1u16 << bits) - 1) as u8;
            let config = RasterConfig { cols: 8, rows: 4, bands: 1, data_type: DataType::U8, ..Default::default() };
            let values = [0, 0, 0, maximum, maximum, 0, 0, 0].repeat(4);
            let mut source = RasterDataset::new(Raster::from_data_native(config, RasterData::U8(values)).unwrap(), false);
            source.set_sample_bits(bits);
            let kernel = match case["kernel"].as_str().unwrap() {
                "cubic" => Resampling::Cubic,
                "cubicspline" => Resampling::CubicSpline,
                "lanczos" => Resampling::Lanczos,
                _ => unreachable!(),
            };
            let row: Vec<f64> = case["row"].as_array().unwrap().iter().map(|value| value.as_f64().unwrap()).collect();
            for scale in [None, Some(Scale { src: Some((0.0, 15.0)), dst: Some((0.0, 30.0)) })] {
                let options = TranslateOptions {
                    out_size: Some((Size::Pixels(32), Size::Pixels(4))),
                    output_type: Some(DataType::F32),
                    resampling: Some(kernel),
                    scale,
                    ..Default::default()
                };
                let legacy = crate::config::with_options(&[("TERRIO_GDAL_COMPAT", "3.12")], || translate(&source, &options).unwrap());
                let factor = if options.scale.is_some() { 2.0 } else { 1.0 };
                let expected: Vec<f64> = row.iter().map(|value| value * factor).collect::<Vec<_>>().repeat(4);
                assert_eq!(legacy.raster.data.to_f64_vec(), expected, "{bits} {kernel:?} scale={factor}");
                let modern = crate::config::with_options(&[("TERRIO_GDAL_COMPAT", "3.13")], || translate(&source, &options).unwrap());
                assert!(modern.raster.data.to_f64_vec().iter().any(|value| value.fract() != 0.0), "{bits} {kernel:?} scale={factor}");
            }
        }
    }

    /// GDAL 3.13.3 clamps unscaled unsigned CUBIC reads of a MEM band carrying NBITS.
    #[test]
    fn packed_cubic_translation_keeps_the_unsigned_sample_domain() {
        let config = RasterConfig { cols: 8, rows: 4, bands: 1, data_type: DataType::U8, ..Default::default() };
        let values = [0, 0, 0, 15, 15, 0, 0, 0].repeat(4);
        let mut source = RasterDataset::new(Raster::from_data_native(config, RasterData::U8(values)).unwrap(), false);
        source.metadata_domains = vec![(Some(0), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "4".into())])];
        let copied = translate(&source, &Default::default()).unwrap();
        assert_eq!(copied.metadata_domains, source.metadata_domains);
        let options = TranslateOptions {
            out_size: Some((Size::Pixels(32), Size::Pixels(4))),
            resampling: Some(Resampling::Cubic),
            ..Default::default()
        };
        let translated = translate(&source, &options).unwrap();
        assert!(translated.raster.data.to_f64_vec().iter().all(|&value| value <= 15.0));
        assert_eq!(translated.metadata_domains, source.metadata_domains);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resampled.tif");
        crate::write_raster_dataset(&translated, path.to_str().unwrap(), &Default::default()).unwrap();
        let restored = crate::open_raster(path.to_str().unwrap()).unwrap();
        assert_eq!(restored.raster.data.to_f64_vec(), translated.raster.data.to_f64_vec());
        let input = directory.path().join("source.tif");
        crate::write_raster_dataset(&source, input.to_str().unwrap(), &Default::default()).unwrap();
        let mut lazy = LazyRaster::open(input.to_str().unwrap()).unwrap();
        let lazy = translate_lazy(&mut lazy, &options, OverviewSelection::None).unwrap();
        assert_eq!(lazy.raster.data.to_f64_vec(), translated.raster.data.to_f64_vec());
        source.has_nodata = true;
        source.raster.nodata = 255.0;
        source.raster.data = RasterData::U8(vec![255; 32]);
        let invalid = translate(&source, &options).unwrap();
        assert!(invalid.raster.data.to_f64_vec().iter().all(|&value| value == 255.0));
    }

    /// GDAL 3.13.3 RasterIO clamps packed-source CUBIC values before TIFF encoding.
    #[test]
    fn lazy_packed_cubic_reads_keep_the_domain_across_output_strips() {
        let config = RasterConfig { cols: 8, rows: 4, bands: 1, data_type: DataType::U8, ..Default::default() };
        let mut values = vec![0u8; 32];
        values[16..].copy_from_slice(&[0, 0, 0, 15, 15, 0, 0, 0].repeat(2));
        let source = RasterDataset::new(Raster::from_data_native(config, RasterData::U8(values)).unwrap(), false);
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("packed.tif");
        let output = directory.path().join("resampled.tif");
        crate::write_raster_dataset(
            &source,
            input.to_str().unwrap(),
            &crate::RasterWriteOptions { creation_options: vec![("NBITS".into(), "4".into())], ..Default::default() },
        )
        .unwrap();
        let mut reader = LazyRaster::open(input.to_str().unwrap()).unwrap();
        let options = TranslateOptions {
            out_size: Some((Size::Pixels(32), Size::Pixels(4))),
            resampling: Some(Resampling::Cubic),
            ..Default::default()
        };
        let expected = translate_lazy(&mut reader, &options, OverviewSelection::Auto).unwrap();
        let values = expected.raster.data.to_f64_vec();
        let eager = translate(&crate::open_raster(input.to_str().unwrap()).unwrap(), &options).unwrap();
        assert_eq!(eager.raster.data.to_f64_vec(), values);
        assert!(values.iter().all(|&value| value <= 15.0));
        assert!(values.contains(&15.0));
        write_lazy(&mut reader, &options, OverviewSelection::Auto, output.to_str().unwrap(), &Default::default(), Some(1)).unwrap();
        let mut result = LazyRaster::open(output.to_str().unwrap()).unwrap();
        assert_eq!(result.sample_bits(), Some(4));
        assert_eq!(result.read().unwrap().raster.data.to_f64_vec(), values);
    }

    fn ds(cols: usize, rows: usize) -> RasterDataset {
        let cfg = RasterConfig {
            cols,
            rows,
            bands: 2,
            x_min: 100.0,
            y_min: 200.0 - rows as f64 * 10.0,
            cell_size: 10.0,
            cell_size_y: Some(10.0),
            nodata: -1.0,
            data_type: DataType::F32,
            crs: crate::raster::CrsInfo::from_epsg(32610),
            metadata: vec![],
        };
        let n = cols * rows;
        let data = (0..2 * n).map(|i| (i % n) as f64 + (i / n) as f64 * 1000.0).collect();
        RasterDataset::new(Raster::from_data(cfg, data).unwrap(), false)
    }

    /// A window translated from the part of the raster [`window_part`] gives (a rectangle holding
    /// the pixels at their place in the raster) is the window translated from the whole raster:
    /// for every method a lazy translation reads with, windows past each edge and corner,
    /// fractional ones, with nodata pixels, downsampled and upsampled.
    #[test]
    fn windows_translated_from_their_part_are_those_translated_from_the_whole() {
        let mut whole = ds(90, 70);
        if let RasterData::F32(v) = &mut whole.raster.data {
            for (i, x) in v.iter_mut().enumerate() {
                *x = if i % 13 == 0 || (i % 90 < 20 && (i / 90) % 70 < 9) { -1.0 } else { ((i * 7919) % 1000) as f32 / 3.0 };
            }
        }
        let windows = [
            (-15.0, 10.0, 40.0, 30.0),
            (5.0, -12.5, 30.0, 40.0),
            (70.25, 20.0, 40.0, 30.0),
            (30.0, 55.0, 30.0, 33.3),
            (-7.3, -4.9, 50.0, 40.0),
            (80.0, 60.4, 30.0, 25.0),
            (-3.0, -3.0, 96.0, 76.0),
        ];
        let methods = [
            Resampling::Nearest,
            Resampling::Bilinear,
            Resampling::Cubic,
            Resampling::CubicSpline,
            Resampling::Lanczos,
            Resampling::Average,
            Resampling::Rms,
            Resampling::Mode,
        ];
        let sizes = [None, Some((7, 5)), Some((13, 31)), Some((120, 90))];
        let mut parts = 0;
        let mut cases = Vec::new();
        for win in windows {
            for resampling in methods {
                cases.extend(sizes.map(|size| (win, resampling, size)));
            }
        }
        for (win, resampling, size) in cases {
            let o = TranslateOptions {
                src_win: Some(win),
                resampling: Some(resampling),
                out_size: size.map(|(w, h)| (Size::Pixels(w), Size::Pixels(h))),
                ..Default::default()
            };
            let case = format!("{win:?} {resampling:?} {size:?}");
            let expected = translate(&whole, &o).unwrap();
            let g = geometry(&whole, &o).unwrap();
            let (s, d) = g.rects.unwrap();
            let Some(w) = window_part(s, d, (90, 70), g.size) else { continue };
            parts += 1;
            let mut part = whole.clone();
            part.raster.data = crate::cog::cut(&whole.raster, w, &[1, 2]);
            (part.raster.cols, part.raster.rows) = (w.width, w.height);
            let placement = Placement { whole: &whole, col0: w.x, row0: w.y };
            let out = translate_pixels(&part, &o, None, OverviewSelection::Auto, Some(placement)).unwrap();
            assert_eq!(out.geo_transform(), expected.geo_transform(), "{case}");
            assert_eq!(out.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{case}");
        }
        // Every window but the one past every edge reads a part.
        assert_eq!(parts, (windows.len() - 1) * methods.len() * sizes.len());
    }

    /// A window past the edge of a level read alone with `-tr` (which maps the window at the
    /// resolution) is the one translated from the level read whole: the part read reaches as far
    /// as the kernels the translation itself maps, not the destination `-tr` sets.
    #[test]
    fn level_windows_past_the_edge_at_a_resolution_are_those_of_the_whole_level() {
        use crate::ops::overview::{OverviewOptions, add_overviews};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.tif");
        let path = path.to_str().unwrap();
        crate::write_raster_dataset(&ds(256, 200), path, &crate::RasterWriteOptions { tile_size: Some(32), ..Default::default() }).unwrap();
        add_overviews(path, &OverviewOptions { levels: vec![2], ..Default::default() }).unwrap();
        let mut src = crate::open_raster_lazy(path).unwrap();
        let header = src.header();
        let (lw, lh) = src.overviews()[0];
        let level = src.read_window(crate::Window::full(lw, lh), &crate::WindowOptions { bands: Vec::new(), overview: Some(0) }).unwrap();
        let windows =
            [(-160.0, 0.0, 320.0, 80.0), (0.0, -120.0, 160.0, 240.0), (200.0, 150.0, 160.0, 160.0), (-37.5, -12.25, 120.0, 100.0)];
        let methods = [
            Resampling::Bilinear,
            Resampling::Cubic,
            Resampling::CubicSpline,
            Resampling::Lanczos,
            Resampling::Average,
            Resampling::Rms,
            Resampling::Mode,
        ];
        for (window, method, tr) in
            windows.iter().flat_map(|&w| methods.iter().flat_map(move |&m| [40.0, 80.0, 160.0, 13.7].map(|tr| (w, m, tr))))
        {
            let case = format!("{window:?} {method:?} {tr}");
            let o = TranslateOptions { src_win: Some(window), resolution: Some((tr, tr)), resampling: Some(method), ..Default::default() };
            // The level's options as `plan_lazy` sets them: the window scaled to the level, the
            // output size the full resolution's at `-tr`.
            let (x, y, xs, ys) = window;
            let level_options = TranslateOptions {
                src_win: Some((x / 2.0, y / 2.0, xs / 2.0, ys / 2.0)),
                out_size: Some(geometry(&header, &o).unwrap().size).map(|(w, h)| (Size::Pixels(w), Size::Pixels(h))),
                ..o.clone()
            };
            let expected = translate_owned(level.clone(), &level_options).unwrap();
            let out = translate_lazy(&mut src, &o, OverviewSelection::Level(0)).unwrap();
            assert_eq!(out.geo_transform(), expected.geo_transform(), "{case}");
            assert_eq!(out.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{case}");
        }
    }

    /// A window of a level translated alone, past its edge or inside it, keeps the source's GCPs
    /// on the level's grid, as the level read whole does.
    #[test]
    fn level_windows_keep_the_gcps() {
        use crate::ops::overview::{OverviewOptions, add_overviews};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcps.tif");
        let path = path.to_str().unwrap();
        let mut source = ds(256, 200);
        source.gcps = [(0.5, 0.5, 100.0, 200.0), (255.5, 0.5, 2650.0, 210.0), (0.5, 199.5, 90.0, -1800.0), (255.5, 199.5, 2640.0, -1790.0)]
            .iter()
            .enumerate()
            .map(|(k, &(pixel, line, x, y))| crate::Gcp { id: k.to_string(), pixel, line, x, y, ..Default::default() })
            .collect();
        crate::write_raster_dataset(&source, path, &crate::RasterWriteOptions { tile_size: Some(32), ..Default::default() }).unwrap();
        add_overviews(path, &OverviewOptions { levels: vec![2], ..Default::default() }).unwrap();
        let mut src = crate::open_raster_lazy(path).unwrap();
        assert_eq!(src.header().gcps.len(), 4);
        let (lw, lh) = src.overviews()[0];
        let level = src.read_window(crate::Window::full(lw, lh), &crate::WindowOptions { bands: Vec::new(), overview: Some(0) }).unwrap();
        for (window, method) in [(-16.0, 20.0, 64.0, 40.0), (200.0, 150.0, 120.0, 90.0), (40.0, 30.0, 128.0, 100.0)]
            .into_iter()
            .flat_map(|w| [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic].map(|m| (w, m)))
        {
            let case = format!("{window:?} {method:?}");
            let o = TranslateOptions { src_win: Some(window), resampling: Some(method), ..Default::default() };
            let (x, y, xs, ys) = window;
            let level_size = |n: f64| Size::Pixels(((n / 2.0 - 0.001).ceil() as usize).max(1));
            let level_options = TranslateOptions {
                src_win: Some((x / 2.0, y / 2.0, xs / 2.0, ys / 2.0)),
                out_size: Some((level_size(xs), level_size(ys))),
                ..o.clone()
            };
            let expected = translate_owned(level.clone(), &level_options).unwrap();
            let out = translate_lazy(&mut src, &o, OverviewSelection::Level(0)).unwrap();
            assert_eq!(out.gcps.len(), 4, "{case}");
            assert_eq!(out.gcps, expected.gcps, "{case}");
            assert_eq!(out.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{case}");
        }
    }

    /// A window past the edges of a PNG, a JPEG, a GeoPackage or a Zarr group that lists its arrays
    /// (a multiscales store, read by window though written whole) translated from the part of it
    /// the window covers is the one translated from the source read whole.
    #[test]
    fn windows_past_the_edge_of_other_sources_are_those_of_the_whole_read() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (200, 150);
        let config = RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, ..Default::default() };
        let values = (0..cols * rows).map(|i| ((i % cols) * 3 + (i / cols) * 5 + (i % 7) * 11) as u8).collect();
        let mut source = RasterDataset::new(Raster::from_data_native(config, RasterData::U8(values)).unwrap(), false);
        source.set_geo_transform([500000.0, 10.0, 0.0, 5000000.0, 0.0, -10.0]);
        source.raster.crs = crate::raster::CrsInfo::from_epsg(32632);
        let zarr = [("FORMAT", "ZARR_V3"), ("GEOREFERENCING_CONVENTION", "SPATIAL_PROJ"), ("OVERVIEW_LEVELS", "2")];
        let files: [(&str, &[(&str, &str)]); 4] = [("a.png", &[]), ("a.jpg", &[]), ("a.gpkg", &[]), ("a.zarr", &zarr)];
        let windows = [(-30.0, -20.0, 100.0, 80.0), (150.0, 100.0, 90.0, 90.0), (-12.5, 40.25, 260.0, 60.0)];
        let methods = [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average];
        for (name, co) in files {
            let path = dir.path().join(name);
            let path = path.to_str().unwrap();
            let creation_options = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            crate::write_raster_dataset(&source, path, &crate::RasterWriteOptions { creation_options, ..Default::default() }).unwrap();
            let mut src = crate::open_raster_lazy(path).unwrap();
            // The Zarr store opens as its group, which lists its arrays and so is written whole.
            assert_eq!(src.reads_by_window(), !name.ends_with(".zarr"), "{name}");
            let read = src.read().unwrap();
            for (window, method, selection) in windows
                .iter()
                .flat_map(|&w| methods.iter().flat_map(move |&m| [OverviewSelection::Auto, OverviewSelection::None].map(|s| (w, m, s))))
            {
                let case = format!("{name} {window:?} {method:?} {selection:?}");
                let o = TranslateOptions {
                    src_win: Some(window),
                    out_size: Some((Size::Pixels(41), Size::Pixels(33))),
                    resampling: Some(method),
                    ..Default::default()
                };
                let expected = translate(&read, &o).unwrap();
                let out = translate_lazy(&mut src, &o, selection).unwrap();
                assert_eq!(out.geo_transform(), expected.geo_transform(), "{case}");
                assert_eq!(out.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{case}");
            }
        }
    }

    /// A window past the edges of a mosaic VRT (two GeoTIFF sources placed apart and overlapping,
    /// one copied and one shrunk by nearest neighbour, with gaps of nodata) translated from the
    /// part of it the window covers is the one translated from the VRT read whole.
    #[test]
    fn windows_past_the_edge_of_a_mosaic_vrt_are_those_of_the_whole_read() {
        let dir = tempfile::tempdir().unwrap();
        for (name, (cols, rows), k) in [("a.tif", (120, 100), 3), ("b.tif", (100, 80), 7)] {
            let config = RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, ..Default::default() };
            let values = (0..cols * rows).map(|i| (((i % cols) * k + (i / cols) * 5) % 4000 + 1) as u16).collect();
            let mut tile = RasterDataset::new(Raster::from_data_native(config, RasterData::U16(values)).unwrap(), false);
            tile.set_geo_transform([0.0, 1.0, 0.0, 0.0, 0.0, -1.0]);
            let options = crate::RasterWriteOptions { tile_size: Some(16), ..Default::default() };
            crate::write_raster_dataset(&tile, dir.path().join(name).to_str().unwrap(), &options).unwrap();
        }
        let source = |file: &str, src: (usize, usize, usize, usize), dst: (usize, usize, usize, usize)| {
            format!(
                r#"<SimpleSource><SourceFilename relativeToVRT="1">{file}</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff="{}" yOff="{}" xSize="{}" ySize="{}"/><DstRect xOff="{}" yOff="{}" xSize="{}" ySize="{}"/></SimpleSource>"#,
                src.0, src.1, src.2, src.3, dst.0, dst.1, dst.2, dst.3
            )
        };
        let sources = [
            source("a.tif", (0, 0, 120, 100), (0, 0, 120, 100)),
            source("b.tif", (0, 0, 100, 80), (100, 60, 100, 80)),
            source("b.tif", (0, 0, 100, 80), (10, 140, 50, 40)),
        ]
        .concat();
        let vrt = dir.path().join("mosaic.vrt");
        std::fs::write(
            &vrt,
            format!(
                r#"<VRTDataset rasterXSize="200" rasterYSize="180">
  <GeoTransform>1000, 10, 0, 2000, 0, -10</GeoTransform>
  <VRTRasterBand dataType="UInt16" band="1"><NoDataValue>0</NoDataValue>{sources}</VRTRasterBand>
</VRTDataset>"#
            ),
        )
        .unwrap();
        let mut src = crate::open_raster_lazy(vrt.to_str().unwrap()).unwrap();
        assert!(src.reads_by_window());
        let read = src.read().unwrap();
        let windows = [(-30.0, -20.0, 100.0, 80.0), (150.0, 120.0, 90.0, 90.0), (-12.5, 40.25, 260.0, 60.0), (90.0, -7.0, 40.0, 200.0)];
        let methods = [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Lanczos, Resampling::Average];
        let sizes = [None, Some((Size::Pixels(23), Size::Pixels(17)))];
        let mut cases = Vec::new();
        for window in windows {
            for method in methods {
                for size in sizes {
                    cases.extend([OverviewSelection::Auto, OverviewSelection::None].map(|s| (window, method, size, s)));
                }
            }
        }
        for (window, method, size, selection) in cases {
            let case = format!("{window:?} {method:?} {size:?} {selection:?}");
            let o = TranslateOptions { src_win: Some(window), out_size: size, resampling: Some(method), ..Default::default() };
            let expected = translate(&read, &o).unwrap();
            let out = translate_lazy(&mut src, &o, selection).unwrap();
            assert_eq!(out.geo_transform(), expected.geo_transform(), "{case}");
            assert_eq!(out.band_nodata, expected.band_nodata, "{case}");
            assert_eq!(out.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{case}");
        }
    }

    /// A part that does not hold every pixel its window reads is refused, not read past.
    #[test]
    fn a_part_short_of_its_window_is_refused() {
        let whole = ds(90, 70);
        let o = TranslateOptions {
            src_win: Some((-10.0, -5.0, 40.0, 30.0)),
            out_size: Some((Size::Pixels(13), Size::Pixels(9))),
            resampling: Some(Resampling::Lanczos),
            ..Default::default()
        };
        let (s, d) = geometry(&whole, &o).unwrap().rects.unwrap();
        let w = window_part(s, d, (90, 70), (13, 9)).unwrap();
        for short in [crate::Window::new(w.x, w.y, w.width - 1, w.height), crate::Window::new(w.x, w.y, w.width, w.height - 1)] {
            let mut part = whole.clone();
            part.raster.data = crate::cog::cut(&whole.raster, short, &[1, 2]);
            (part.raster.cols, part.raster.rows) = (short.width, short.height);
            let placement = Placement { whole: &whole, col0: short.x, row0: short.y };
            let error = translate_pixels(&part, &o, None, OverviewSelection::Auto, Some(placement)).unwrap_err().to_string();
            assert!(error.contains("does not hold"), "{error}");
        }
    }

    /// A downsampling ratio too large to count in pixels (a destination window of almost no
    /// pixels) gives a margin of the whole axis rather than overflowing: the window is read whole,
    /// or whole along that axis alone.
    #[test]
    fn a_huge_downsampling_ratio_does_not_overflow_the_margin() {
        assert_eq!(window_part([0.0, 0.0, 10.0, 10.0], [0.0, 0.0, 1e-300, 1e-300], (100, 100), (1, 1)), None);
        assert_eq!(
            window_part([50.0, 50.0, 10.0, 10.0], [0.0, 0.0, 1e-300, 1.0], (100, 100), (1, 1)),
            Some(crate::Window::new(0, 17, 100, 76))
        );
    }

    /// A window past the edges translated from the part of a file it covers keeps the profile the
    /// file read whole gives it: color table, band nodata, description, scale, offset, unit and
    /// items, NBITS and the VRT's metadata domains, for a palette GeoTIFF and a VRT of it.
    #[test]
    fn windows_past_the_edge_keep_the_profile_of_the_whole_read() {
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("palette.tif");
        let (cols, rows) = (64, 48);
        let config = RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, nodata: 7.0, ..Default::default() };
        let values = (0..cols * rows).map(|i| ((i % cols + i / cols) % 16) as u8).collect();
        let mut source = RasterDataset::new(Raster::from_data_native(config, RasterData::U8(values)).unwrap(), true);
        source.set_geo_transform([100.0, 10.0, 0.0, 200.0, 0.0, -10.0]);
        source.color_table = (0..16u8).map(|i| [i * 16, 255 - i * 16, i, 255]).collect();
        source.band_metadata = vec![crate::BandMetadata {
            description: Some("classes".into()),
            scale: Some(2.0),
            offset: Some(1.0),
            unit: Some("m".into()),
            color_interp: Some("Palette".into()),
            items: vec![("KEY".into(), "value".into())],
            ..Default::default()
        }];
        source.metadata_domains = vec![(Some(0), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "4".into())])];
        source.raster.metadata = vec![("SITE".into(), "north".into())];
        let options = crate::RasterWriteOptions { tile_size: Some(16), ..Default::default() };
        crate::write_raster_dataset(&source, tif.to_str().unwrap(), &options).unwrap();
        let entries: String = (0..16u8).map(|i| format!(r#"<Entry c1="{}" c2="{}" c3="{i}" c4="255"/>"#, i * 16, 255 - i * 16)).collect();
        let vrt = dir.path().join("palette.vrt");
        std::fs::write(
            &vrt,
            format!(
                r#"<VRTDataset rasterXSize="{cols}" rasterYSize="{rows}">
  <GeoTransform>100, 10, 0, 200, 0, -10</GeoTransform>
  <Metadata><MDI key="SITE">north</MDI></Metadata>
  <Metadata domain="CUSTOM"><MDI key="A">1</MDI></Metadata>
  <VRTRasterBand dataType="Byte" band="1">
    <Description>classes</Description>
    <NoDataValue>7</NoDataValue>
    <ColorInterp>Palette</ColorInterp>
    <ColorTable>{entries}</ColorTable>
    <Metadata><MDI key="KEY">value</MDI></Metadata>
    <Metadata domain="IMAGE_STRUCTURE"><MDI key="NBITS">4</MDI></Metadata>
    <SimpleSource><SourceFilename relativeToVRT="1">palette.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource>
  </VRTRasterBand>
</VRTDataset>"#
            ),
        )
        .unwrap();
        let windows = [(-8.0, -4.0, 30.0, 20.0), (40.0, 30.0, 40.0, 30.0), (-2.5, 10.25, 20.0, 50.0)];
        let sizes = [None, Some((Size::Pixels(9), Size::Pixels(7)))];
        for path in [&tif, &vrt] {
            let mut src = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            assert_eq!(src.header().color_table.len(), 16, "{path:?}");
            // The whole read, with the dataset items a read does not carry (as `plan_lazy` takes
            // them from the header).
            let mut read = src.read().unwrap();
            read.raster.metadata = src.header().raster.metadata.clone();
            assert_eq!(read.raster.metadata, [("SITE".to_string(), "north".to_string())], "{path:?}");
            let cases = windows.iter().flat_map(|&w| sizes.iter().map(move |&size| (w, size)));
            for ((window, size), selection) in cases.flat_map(|c| [(c, OverviewSelection::Auto), (c, OverviewSelection::None)]) {
                let case = format!("{path:?} {window:?} {size:?} {selection:?}");
                let o = TranslateOptions { src_win: Some(window), out_size: size, ..Default::default() };
                let expected = translate(&read, &o).unwrap();
                let out = translate_lazy(&mut src, &o, selection).unwrap();
                assert_eq!(out.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{case}");
                assert_eq!(out.geo_transform(), expected.geo_transform(), "{case}");
                assert_eq!(out.color_table, expected.color_table, "{case}");
                assert_eq!(out.color_table.len(), 16, "{case}");
                assert_eq!(out.band_metadata, expected.band_metadata, "{case}");
                assert_eq!(out.band_nodata, expected.band_nodata, "{case}");
                assert_eq!(out.metadata_domains, expected.metadata_domains, "{case}");
                assert_eq!(out.raster.metadata, expected.raster.metadata, "{case}");
                assert_eq!(out.gcps, expected.gcps, "{case}");
                assert_eq!(out.raster.crs, expected.raster.crs, "{case}");
            }
        }
    }

    #[test]
    fn whole_read_refusal_redacts_the_input_and_cause() {
        let name = "https://user:secret@example.com/image.tif?token=private";
        let cause = Error::Unsupported(format!(
            "https://public.example/a redirected to https://other:hidden@private.example/b; cannot read {name}"
        ));
        let error = super::require_whole_read(OverviewSelection::Level(0), name, Some(&cause)).unwrap_err().to_string();
        assert!(error.contains("overview needs a raster read by window"), "{error}");
        assert!(error.contains("example.com/image.tif"), "{error}");
        for credential in ["user", "secret", "token=private", "other:hidden", "hidden@"] {
            assert!(!error.contains(credential), "{error}");
        }
    }

    #[test]
    fn input_policy_keeps_terminal_errors() {
        for error in [
            Error::InvalidArgument("invalid option".into()),
            Error::Http("request refused".into()),
            Error::Io(std::io::Error::other(Error::Http("directory request refused".into()))),
            Error::ResourceLimit("memory budget".into()),
            Error::DecodedLimitExceeded { resource: "TIFF tag", limit: 1 },
            Error::Io(std::io::Error::from(std::io::ErrorKind::OutOfMemory)),
            Error::Io(std::io::Error::from(std::io::ErrorKind::NotFound)),
        ] {
            assert!(terminal_open_error(&error, "missing.tif"));
        }
        assert!(!terminal_open_error(&Error::Unsupported("codec".into()), "input.tif"));
        let not_found = || Error::Io(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(terminal_open_error(&not_found(), r"C:\data\missing.tif"));
        assert!(terminal_open_error(&not_found(), "C:/data/missing.tif"));
        assert!(terminal_open_error(&not_found(), "C:missing.tif"));
        assert!(terminal_open_error(&not_found(), r"\\?\C:\data\missing.tif"));
        assert!(!terminal_open_error(&not_found(), "gdal:missing.tif"));
        assert!(!terminal_open_error(&not_found(), "/vsimem/example.grb"));
        assert!(!terminal_open_error(&not_found(), "/vsis3/bucket:key.tif"));
        assert!(!terminal_open_error(&not_found(), "s3://bucket/missing.tif"));
        let missing = tempfile::tempdir().unwrap().path().join("missing.tif");
        let result = translate_path(missing.to_str().unwrap(), &TranslateOptions::default(), OverviewSelection::Level(0));
        assert!(matches!(result, Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound));
    }

    #[cfg(windows)]
    #[test]
    fn input_policy_keeps_missing_windows_paths_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let verbatim = dir.path().canonicalize().unwrap().join("missing.tif");
        let verbatim = verbatim.to_str().unwrap();
        let plain = verbatim.strip_prefix(r"\\?\").unwrap();
        let drive_relative = format!("{}{}", &plain[..2], &plain[3..]);
        for path in [plain, &plain.replace('\\', "/"), &drive_relative, verbatim] {
            let result = translate_path(path, &TranslateOptions::default(), OverviewSelection::Level(0));
            assert!(matches!(result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound), "{path}");
        }
    }

    #[test]
    fn missing_local_input_reads_does_not_exist() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.tif");
        let Err(error) = translate_path(missing.to_str().unwrap(), &TranslateOptions::default(), OverviewSelection::Auto) else {
            panic!("a missing input translated");
        };
        assert!(matches!(&error, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound), "{error}");
        assert!(error.to_string().ends_with("does not exist"), "{error}");
    }

    #[test]
    fn input_policy_refuses_levels_before_whole_reads() {
        let broken = [b"II*\0".as_slice(), &[255; 60]].concat();
        for overview in [OverviewSelection::Level(0), OverviewSelection::AutoOffset(1)] {
            let result = translate_bytes(broken.clone(), "broken.tif", &TranslateOptions::default(), overview);
            assert!(matches!(result, Err(Error::Unsupported(message)) if message.contains("is read whole (")));
            let result = translate_path("gdal:does-not-exist.tif", &TranslateOptions::default(), overview);
            assert!(matches!(result, Err(Error::Unsupported(message)) if message.contains("is read whole")));
        }
        let result = translate_bytes(broken, "broken.tif", &TranslateOptions::default(), OverviewSelection::Auto);
        assert!(result.is_err());
        assert!(!matches!(result, Err(Error::Unsupported(message)) if message.contains("is read whole")));
    }

    #[test]
    fn input_policy_preserves_lazy_path_byte_and_streamed_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.tif");
        let output = dir.path().join("output.tif");
        let mut source = ds(37, 29);
        source.has_nodata = true;
        if let RasterData::F32(values) = &mut source.raster.data {
            values[37 * 29 + 3 * 37 + 4] = -1.0;
        }
        crate::write_raster_dataset(&source, input.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
        let options = TranslateOptions { src_win: Some((3.0, 2.0, 11.0, 9.0)), bands: vec![2], ..Default::default() };
        let expected = translate(&source, &options).unwrap();
        assert!(matches!(open_path(input.to_str().unwrap(), OverviewSelection::Auto), Ok(OpenedRaster::Lazy(_))));
        let bytes = std::fs::read(&input).unwrap();
        assert!(matches!(open_bytes(bytes.clone(), "input.tif", OverviewSelection::Auto), Ok(OpenedRaster::Lazy(_))));
        let from_path = translate_path(input.to_str().unwrap(), &options, OverviewSelection::Auto).unwrap();
        let from_bytes = translate_bytes(bytes, "input.tif", &options, OverviewSelection::Auto).unwrap();
        translate_path_to_file(input.to_str().unwrap(), &options, OverviewSelection::Auto, output.to_str().unwrap(), &Default::default())
            .unwrap();
        for actual in [from_path, from_bytes, crate::open_raster(output.to_str().unwrap()).unwrap()] {
            assert_eq!((actual.raster.cols, actual.raster.rows, actual.raster.bands), (11, 9, 1));
            assert_eq!(actual.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
            assert_eq!(actual.geo_transform(), expected.geo_transform());
            assert_eq!(actual.crs().epsg, expected.crs().epsg);
            assert_eq!(actual.raster.data_type, expected.raster.data_type);
            assert_eq!(actual.nodata(), expected.nodata());
        }
    }

    #[cfg(feature = "netcdf-hdf5")]
    #[test]
    fn input_policy_keeps_resource_refusals_before_overview_fallback() {
        if crate::usable_memory().is_some_and(|bytes| bytes >= 8 * (1u64 << 40)) {
            eprintln!("skipping resource-refusal read: the known memory limit permits the 8 TiB fixture");
            return; // This host permits the fixture's declared allocation.
        }
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/hdf5_fill_only.h5");
        let options = TranslateOptions::default();
        let overview = OverviewSelection::Level(0);
        let path_result = translate_path(path, &options, overview);
        assert!(matches!(path_result, Err(error) if error.is_resource_refusal()));
        let byte_result = translate_bytes(std::fs::read(path).unwrap(), "input.h5", &options, overview);
        assert!(matches!(byte_result, Err(error) if error.is_resource_refusal()));
    }

    /// GDAL 3.13.3 keeps a window's full-resolution size for AUTO-n without -outsize/-tr.
    #[test]
    fn automatic_overview_offsets_keep_the_window_size() {
        use crate::ops::overview::{OverviewOptions, add_overviews};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.tif");
        let path = path.to_str().unwrap();
        crate::write_raster_dataset(&ds(64, 48), path, &Default::default()).unwrap();
        add_overviews(path, &OverviewOptions { levels: vec![2, 4, 8], ..Default::default() }).unwrap();
        let mut src = crate::open_raster_lazy(path).unwrap();
        let options = TranslateOptions { src_win: Some((4.0, 2.0, 20.0, 12.0)), ..Default::default() };
        for offset in [0, 1, 2, 8] {
            let out = translate_lazy(&mut src, &options, OverviewSelection::AutoOffset(offset)).unwrap();
            assert_eq!((out.raster.cols, out.raster.rows), (20, 12), "AUTO-{offset}");
            assert_eq!(out.geo_transform(), [140.0, 10.0, 0.0, 180.0, 0.0, -10.0]);
        }
        let auto = translate_lazy(&mut src, &options, OverviewSelection::Auto).unwrap();
        let zero = translate_lazy(&mut src, &options, OverviewSelection::AutoOffset(0)).unwrap();
        assert_eq!(auto.raster.data.to_f64_vec(), zero.raster.data.to_f64_vec());
        let explicit = translate_lazy(&mut src, &options, OverviewSelection::Level(0)).unwrap();
        assert_eq!((explicit.raster.cols, explicit.raster.rows), (10, 6));
        assert_eq!(explicit.geo_transform(), [140.0, 20.0, 0.0, 180.0, 0.0, -20.0]);
    }

    /// A COG translated to another size copies the virtual overviews of GDAL's VRT (GDAL 3.13.3,
    /// `VRTDataset::BuildVirtualOverviews`): the source's overviews scaled by the output's size,
    /// without those no smaller than the output, each read as the output is, at its size. A
    /// source without such overviews, or `OVERVIEWS=IGNORE_EXISTING`, gets halved, floored ones.
    #[test]
    fn resized_cog_copies_the_virtual_overviews_of_the_source() {
        use crate::formats::RasterDriver;
        use crate::ops::overview::{OverviewOptions, add_overviews};
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let source = at("source.tif");
        crate::write_raster_dataset(&ds(2048, 1024), &source, &Default::default()).unwrap();
        add_overviews(&source, &OverviewOptions { levels: vec![2, 4, 8], ..Default::default() }).unwrap();
        let write_with = |name: &str, size: (usize, usize), creation_options: Vec<(String, String)>| {
            let out = at(name);
            let options = TranslateOptions { out_size: Some((Size::Pixels(size.0), Size::Pixels(size.1))), ..Default::default() };
            let write = crate::RasterWriteOptions { driver: Some(RasterDriver::Cog), creation_options, ..Default::default() };
            translate_path_to_file(&source, &options, OverviewSelection::Auto, &out, &write).unwrap();
            crate::open_raster_lazy(&out).unwrap()
        };
        let write = |name: &str, size: (usize, usize), mode: &str| write_with(name, size, vec![("OVERVIEWS".into(), mode.into())]);
        // GDAL 3.13.3: 1500x750 copies 750x375 and 375x188, where it computes 750x375, 375x187.
        let mut cog = write("a.tif", (1500, 750), "AUTO");
        assert_eq!(cog.overviews(), [(750, 375), (375, 188)]);
        let level = cog.read_window(crate::Window::full(750, 375), &crate::WindowOptions { bands: Vec::new(), overview: Some(0) }).unwrap();
        let expected = translate_path(
            &source,
            &TranslateOptions { out_size: Some((Size::Pixels(750), Size::Pixels(375))), ..Default::default() },
            OverviewSelection::Auto,
        )
        .unwrap();
        assert_eq!(level.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
        // Half the size: the first overview is no smaller than the output; GDAL gives 256x128 only.
        assert_eq!(write("b.tif", (1024, 512), "AUTO").overviews(), [(256, 128)]);
        assert_eq!(write("c.tif", (1024, 512), "FORCE_USE_EXISTING").overviews(), [(256, 128)]);
        assert_eq!(write("d.tif", (1500, 750), "IGNORE_EXISTING").overviews(), [(750, 375), (375, 187)]);
        // A size within a pixel of a source overview's snaps to it (GDAL: 1024x512, 512x256, 256x128), and
        // its window then ends at the source's edge.
        assert_eq!(write("snap.tif", (2045, 1021), "AUTO").overviews(), [(1024, 512), (512, 256), (256, 128)]);
        // The list ends at the first level with a side under 128 pixels, whichever side (GDAL 3.13.3: a
        // 4096x300 source with levels 2048x150 and 1024x75, resized to 4000x280, copies 2000x140 only).
        let wide = at("wide.tif");
        crate::write_raster_dataset(&ds(4096, 300), &wide, &Default::default()).unwrap();
        add_overviews(&wide, &OverviewOptions { levels: vec![2, 4], ..Default::default() }).unwrap();
        let out = at("wide_out.tif");
        let options = TranslateOptions { out_size: Some((Size::Pixels(4000), Size::Pixels(280))), ..Default::default() };
        let cog = crate::RasterWriteOptions { driver: Some(RasterDriver::Cog), ..Default::default() };
        translate_path_to_file(&wide, &options, OverviewSelection::Auto, &out, &cog).unwrap();
        assert_eq!(crate::open_raster_lazy(&out).unwrap().overviews(), [(2000, 140)]);
        // `OVERVIEW_COUNT` caps virtual levels (GDAL 3.13.3: none for 0, one for 1); `OVERVIEW_RESAMPLING`
        // is ignored for them, `AREA_MATCHED` included, in the whole and the streamed write.
        let write_co =
            |name: &str, size: (usize, usize), assign_nodata: Option<Option<f64>>, co: &[(&str, &str)], rows_per_strip: Option<usize>| {
                let out = at(name);
                let options =
                    TranslateOptions { out_size: Some((Size::Pixels(size.0), Size::Pixels(size.1))), assign_nodata, ..Default::default() };
                let write = crate::RasterWriteOptions {
                    driver: Some(RasterDriver::Cog),
                    creation_options: co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                    ..Default::default()
                };
                let mut src = crate::open_raster_lazy(&source).unwrap();
                write_lazy(&mut src, &options, OverviewSelection::Auto, &out, &write, rows_per_strip).unwrap();
                crate::open_raster_lazy(&out).unwrap()
            };
        assert_eq!(write_co("count0.tif", (1500, 750), None, &[("OVERVIEW_COUNT", "0")], None).overviews(), []);
        assert_eq!(write_co("count1.tif", (1500, 750), None, &[("OVERVIEW_COUNT", "1")], None).overviews(), [(750, 375)]);
        assert_eq!(
            write_co("area.tif", (1500, 750), Some(Some(-9999.0)), &[("OVERVIEW_RESAMPLING", "AREA_MATCHED")], Some(256)).overviews(),
            [(750, 375), (375, 188)]
        );
        let streamed_avg = write_co("avg_streamed.tif", (1500, 750), None, &[("OVERVIEW_RESAMPLING", "AVERAGE")], Some(256));
        assert_eq!(streamed_avg.overviews(), [(750, 375), (375, 188)]);
        assert_eq!(std::fs::read(at("a.tif")).unwrap(), std::fs::read(at("avg_streamed.tif")).unwrap());
    }

    /// The virtual overview of a fractional window that ends a fraction of a level pixel past the
    /// source's edge reads whole and in strips of any height (the overrun of a strip is rounded).
    #[test]
    fn a_virtual_overview_window_past_the_edge_reads_in_strips_of_any_height() {
        use crate::formats::RasterDriver;
        use crate::ops::overview::{OverviewOptions, add_overviews};
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let source = at("source.tif");
        crate::write_raster_dataset(&ds(768, 4872), &source, &Default::default()).unwrap();
        add_overviews(&source, &OverviewOptions { levels: vec![2, 3, 4, 8], ..Default::default() }).unwrap();
        let options = TranslateOptions {
            src_win: Some((0.0, 2.5, 768.0, 4869.5)),
            out_size: Some((Size::Pixels(768), Size::Pixels(4869))),
            ..Default::default()
        };
        let write = crate::RasterWriteOptions { driver: Some(RasterDriver::Cog), ..Default::default() };
        let mut failures = Vec::new();
        for rows in [43, 78, 85, 99, 120, 383, 500, 1000, 1700] {
            let mut src = crate::open_raster_lazy(&source).unwrap();
            if let Err(error) = write_lazy(&mut src, &options, OverviewSelection::Auto, &at("o.tif"), &write, Some(rows)) {
                failures.push((rows, error.to_string()));
            }
        }
        assert!(failures.is_empty(), "{failures:?}");
    }

    /// The files of a directory and those below it, by path, with their bytes.
    fn store_files(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    todo.push(p);
                } else {
                    out.insert(p.strip_prefix(dir).unwrap().to_string_lossy().into_owned(), std::fs::read(&p).unwrap());
                }
            }
        }
        out
    }

    /// A Zarr store written from a raster read by window, a strip of rows at a time, with its
    /// overviews computed from the levels written, is the store written from the raster read
    /// whole, file for file: for both Zarr versions, every georeferencing convention, compressed
    /// or not, of one band and of two, with nodata and without, and overviews by nearest
    /// neighbour, average and cubic convolution. The chunks of the nodata corner are not written.
    #[test]
    #[cfg(feature = "zarr")]
    fn zarr_stores_written_by_strips_are_the_stores_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        // Two Float32 bands with nodata, their top left 40 by 30 corner nodata; one UInt16 band without nodata.
        let mut two = RasterDataset::new(ds(70, 53).raster, true);
        if let RasterData::F32(v) = &mut two.raster.data {
            for b in 0..2 {
                for y in 0..30 {
                    v[b * 70 * 53 + y * 70..][..40].fill(-1.0);
                }
            }
        }
        let mut one = ds(70, 53);
        one.raster.bands = 1;
        one.raster.data = RasterData::U16((0..70 * 53).map(|i| (i * 37 % 1000) as u16).collect());
        one.raster.data_type = DataType::U16;
        let (two_tif, one_tif) = (at("two.tif"), at("one.tif"));
        crate::write_raster_dataset(&two, &two_tif, &crate::RasterWriteOptions::default()).unwrap();
        crate::write_raster_dataset(&one, &one_tif, &crate::RasterWriteOptions::default()).unwrap();
        let cases = [
            (&two_tif, "ZARR_V2", "GDAL", "ZSTD", "2,4", "NEAREST", "1,16,16"),
            (&two_tif, "ZARR_V3", "SPATIAL_PROJ", "BLOSC", "2,4", "AVERAGE", "2,16,16"),
            (&two_tif, "ZARR_V3", "CF", "NONE", "3", "CUBIC", "1,16,32"),
            (&one_tif, "ZARR_V3", "GDAL", "GZIP", "2,4,8", "AVERAGE", "16,16"),
            (&one_tif, "ZARR_V2", "SPATIAL_PROJ", "NONE", "NONE", "NEAREST", "16,16"),
        ];
        for (k, (input, format, convention, compress, levels, resampling, block)) in cases.into_iter().enumerate() {
            let co = |key: &str, value: &str| (key.to_string(), value.to_string());
            let options = crate::RasterWriteOptions {
                driver: Some(crate::formats::RasterDriver::Zarr),
                creation_options: vec![
                    co("FORMAT", format),
                    co("GEOREFERENCING_CONVENTION", convention),
                    co("COMPRESS", compress),
                    co("OVERVIEW_LEVELS", levels),
                    co("OVERVIEW_RESAMPLING", resampling),
                    co("BLOCKSIZE", block),
                ],
                ..Default::default()
            };
            // Stores of the same name, whose array is named after them.
            std::fs::create_dir_all(at(&format!("whole{k}"))).unwrap();
            std::fs::create_dir_all(at(&format!("strips{k}"))).unwrap();
            let (whole, strips) = (at(&format!("whole{k}/s.zarr")), at(&format!("strips{k}/s.zarr")));
            let o = TranslateOptions::default();
            let mut src = crate::open_raster_lazy(input).unwrap();
            let Planned::Read(read) = plan_lazy(&mut src, &o, OverviewSelection::Auto, MaskPlan::Refuse).unwrap() else {
                panic!("case {k}: a GeoTIFF is read by window")
            };
            assert!(read.by_strips, "case {k}");
            crate::write_raster_dataset(&read.rows(&mut src, 0, 53).unwrap(), &whole, &options).unwrap();
            write_lazy(&mut src, &o, OverviewSelection::Auto, &strips, &options, Some(16)).unwrap();
            let (whole_files, strip_files) = (store_files(std::path::Path::new(&whole)), store_files(std::path::Path::new(&strips)));
            assert_eq!(whole_files.keys().collect::<Vec<_>>(), strip_files.keys().collect::<Vec<_>>(), "case {k}: the files");
            for (name, bytes) in &whole_files {
                assert!(strip_files[name] == *bytes, "case {k}: {name} differs");
            }
            // The corner's chunks hold only the fill value: not written.
            if *input == two_tif {
                let first = if format == "ZARR_V2" { "s/0.0.0" } else { "s/c/0/0/0" };
                assert!(!whole_files.contains_key(first), "case {k}: {first} is written");
            }
            // The store reads back as the source.
            let back = crate::open_raster(&strips).unwrap();
            let source = crate::open_raster(input).unwrap();
            assert_eq!(back.raster.data.to_f64_vec(), source.raster.data.to_f64_vec(), "case {k}");
        }
    }

    /// A raster read by window and written as a Zarr store ([`LazyRaster::write`], as `terrio
    /// convert` writes it) is written a strip of rows at a time, overviews included, to the store
    /// its whole read writes, file for file: a GeoTIFF of two bands with nodata, a CRS and a
    /// metadata item, and one of a band without nodata.
    #[test]
    #[cfg(feature = "zarr")]
    fn rasters_read_by_window_write_the_zarr_store_their_whole_read_writes() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let mut two = RasterDataset::new(ds(70, 53).raster, true);
        two.raster.crs = crate::raster::CrsInfo::from_epsg(32631);
        two.raster.metadata = vec![("SENSOR".into(), "test".into())];
        let mut one = ds(70, 53);
        one.raster.bands = 1;
        one.raster.data = RasterData::U16((0..70 * 53).map(|i| (i * 37 % 1000) as u16).collect());
        one.raster.data_type = DataType::U16;
        let (two_tif, one_tif) = (at("two.tif"), at("one.tif"));
        crate::write_raster_dataset(&two, &two_tif, &crate::RasterWriteOptions::default()).unwrap();
        crate::write_raster_dataset(&one, &one_tif, &crate::RasterWriteOptions::default()).unwrap();
        for (k, (input, format, levels, resampling, block)) in [
            (&two_tif, "ZARR_V3", "2,4", "AVERAGE", "1,16,16"),
            (&one_tif, "ZARR_V2", "2", "NEAREST", "16,16"),
            (&one_tif, "ZARR_V3", "NONE", "NEAREST", "16,16"),
        ]
        .into_iter()
        .enumerate()
        {
            let co = |key: &str, value: &str| (key.to_string(), value.to_string());
            let options = crate::RasterWriteOptions {
                creation_options: vec![
                    co("FORMAT", format),
                    co("GEOREFERENCING_CONVENTION", "SPATIAL_PROJ"),
                    co("OVERVIEW_LEVELS", levels),
                    co("OVERVIEW_RESAMPLING", resampling),
                    co("BLOCKSIZE", block),
                ],
                ..Default::default()
            };
            std::fs::create_dir_all(at(&format!("whole{k}"))).unwrap();
            std::fs::create_dir_all(at(&format!("lazy{k}"))).unwrap();
            let (whole, lazy) = (at(&format!("whole{k}/s.zarr")), at(&format!("lazy{k}/s.zarr")));
            crate::write_raster_dataset(&crate::open_raster(input).unwrap(), &whole, &options).unwrap();
            let mut src = crate::open_raster_by_window(input).unwrap();
            assert!(src.reads_by_window(), "case {k}");
            src.write(&lazy, &options).unwrap();
            let (whole_files, lazy_files) = (store_files(std::path::Path::new(&whole)), store_files(std::path::Path::new(&lazy)));
            assert_eq!(whole_files.keys().collect::<Vec<_>>(), lazy_files.keys().collect::<Vec<_>>(), "case {k}: the files");
            for (name, bytes) in &whole_files {
                assert!(lazy_files[name] == *bytes, "case {k}: {name} differs");
            }
        }
    }

    /// A tiled GeoTIFF whose blocks are taller than the strips is copied to a Zarr store by whole
    /// blocks, and a window of it that starts on a block, or within one (by strips), gives the same
    /// pixels, georeferencing and files as the window written whole.
    #[test]
    #[cfg(feature = "zarr")]
    fn blocks_taller_than_the_strips_write_the_zarr_store_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let (w, h) = (8192, 4096);
        let mut one = ds(w, h);
        one.raster.bands = 1;
        one.raster.data = RasterData::U8((0..w * h).map(|i| (i / w * 7 + i % w * 3) as u8).collect());
        one.raster.data_type = DataType::U8;
        let co = |key: &str, value: &str| (key.to_string(), value.to_string());
        let tiled = crate::RasterWriteOptions {
            creation_options: vec![co("TILED", "YES"), co("BLOCKXSIZE", "2048"), co("BLOCKYSIZE", "2048")],
            ..Default::default()
        };
        let tif = at("tiled.tif");
        crate::write_raster_dataset(&one, &tif, &tiled).unwrap();
        assert_eq!(crate::open_raster_lazy(&tif).unwrap().block_size(), Some((2048, 2048)));
        let options = crate::RasterWriteOptions {
            driver: Some(crate::formats::RasterDriver::Zarr),
            creation_options: vec![co("BLOCKSIZE", "512,512")],
            ..Default::default()
        };
        for (k, window) in [None, Some((2048.0, 0.0, 6000.0, 4000.0)), Some((100.0, 30.0, 8000.0, 4000.0))].into_iter().enumerate() {
            let o = TranslateOptions { src_win: window, ..Default::default() };
            std::fs::create_dir_all(at(&format!("whole{k}"))).unwrap();
            std::fs::create_dir_all(at(&format!("blocks{k}"))).unwrap();
            let (whole, blocks) = (at(&format!("whole{k}/s.zarr")), at(&format!("blocks{k}/s.zarr")));
            crate::write_raster_dataset(&translate(&crate::open_raster(&tif).unwrap(), &o).unwrap(), &whole, &options).unwrap();
            translate_path_to_file(&tif, &o, OverviewSelection::Auto, &blocks, &options).unwrap();
            let (whole, blocks) = (store_files(std::path::Path::new(&whole)), store_files(std::path::Path::new(&blocks)));
            assert_eq!(whole.keys().collect::<Vec<_>>(), blocks.keys().collect::<Vec<_>>(), "case {k}: the files");
            for (name, bytes) in &whole {
                assert!(blocks[name] == *bytes, "case {k}: {name} differs");
            }
        }
    }

    /// A mask given to a Zarr write read by strips is refused, as the whole write refuses it: a
    /// Zarr store holds no mask.
    #[test]
    #[cfg(feature = "zarr")]
    fn a_mask_given_to_a_zarr_write_by_strips_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let tif = at("one.tif");
        crate::write_raster_dataset(&ds(20, 10), &tif, &crate::RasterWriteOptions::default()).unwrap();
        let options = crate::RasterWriteOptions { mask: Some(vec![255; 20 * 10]), ..Default::default() };
        let mut src = crate::open_raster_by_window(&tif).unwrap();
        let out = at("s.zarr");
        let copy = TranslateOptions::default();
        assert!(translate_lazy_to_file(&mut src, &copy, OverviewSelection::None, &out, &options).is_err());
        assert!(!std::path::Path::new(&out).exists());
    }

    /// A sharded Zarr store (with overviews) of a raster read by window, by `translate` or by
    /// [`LazyRaster::write`], written a strip of shard rows at a time, is the store written from the
    /// whole raster, byte for byte.
    #[test]
    #[cfg(feature = "zarr")]
    fn sharded_zarr_stores_of_rasters_read_by_window_are_the_stores_written_whole() {
        fn tree(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
            fn walk(dir: &std::path::Path, prefix: &str, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
                for e in std::fs::read_dir(dir).unwrap() {
                    let e = e.unwrap();
                    let name = format!("{prefix}{}", e.file_name().to_string_lossy());
                    if e.path().is_dir() {
                        walk(&e.path(), &format!("{name}/"), out);
                    } else {
                        out.insert(name, std::fs::read(e.path()).unwrap());
                    }
                }
            }
            let mut out = Default::default();
            walk(dir, "", &mut out);
            out
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let tif = at("one.tif");
        crate::write_raster_dataset(&ds(300, 200), &tif, &crate::RasterWriteOptions::default()).unwrap();
        let mut options = crate::RasterWriteOptions::default();
        for (k, v) in [("FORMAT", "ZARR_V3"), ("BLOCKSIZE", "1,64,64"), ("SHARD_SIZE", "128"), ("OVERVIEW_LEVELS", "2,4")] {
            options.creation_options.push((k.into(), v.into()));
        }
        std::fs::create_dir(at("whole")).unwrap();
        let whole = at("whole/s.zarr");
        crate::write_raster_dataset(&crate::open_raster(&tif).unwrap(), &whole, &options).unwrap();
        let expected = tree(std::path::Path::new(&whole));
        assert!(expected.keys().any(|k| k.ends_with("c/0/0/0")), "{:?}", expected.keys());
        let differ = |a: &std::collections::BTreeMap<String, Vec<u8>>| {
            let mut names: Vec<String> = a.keys().chain(expected.keys()).filter(|k| a.get(*k) != expected.get(*k)).cloned().collect();
            names.dedup();
            names
        };
        std::fs::create_dir(at("translated")).unwrap();
        let translated = at("translated/s.zarr");
        let mut src = crate::open_raster_by_window(&tif).unwrap();
        translate_lazy_to_file(&mut src, &TranslateOptions::default(), OverviewSelection::None, &translated, &options).unwrap();
        assert_eq!(differ(&tree(std::path::Path::new(&translated))), Vec::<String>::new());
        std::fs::create_dir(at("written")).unwrap();
        let written = at("written/s.zarr");
        let mut src = crate::open_raster_by_window(&tif).unwrap();
        src.write(&written, &options).unwrap();
        assert_eq!(differ(&tree(std::path::Path::new(&written))), Vec::<String>::new());
        // A strip of one row is rounded up to a row of shards: two strips, a shard row each.
        std::fs::create_dir(at("strips")).unwrap();
        let strips = at("strips/s.zarr");
        let mut src = crate::open_raster_by_window(&tif).unwrap();
        write_lazy(&mut src, &TranslateOptions::default(), OverviewSelection::None, &strips, &options, Some(1)).unwrap();
        assert_eq!(differ(&tree(std::path::Path::new(&strips))), Vec::<String>::new());
    }

    /// A 64-bit integer raster read by window and written as a Zarr store keeps samples above 2^53
    /// as they are, which `translate` would round through f64.
    #[test]
    #[cfg(feature = "zarr")]
    fn rasters_of_64_bit_integers_write_their_samples_to_a_zarr_store_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let big = (1u64 << 53) + 1;
        for (k, data) in [
            RasterData::U64((0..20 * 10).map(|i| big + i as u64 * 2).collect()),
            RasterData::I64((0..20 * 10).map(|i| -(big as i64) - i * 2).collect()),
        ]
        .into_iter()
        .enumerate()
        {
            let mut one = ds(20, 10);
            one.raster.bands = 1;
            one.raster.data_type = data.data_type();
            one.raster.data = data.clone();
            let tif = at(&format!("{k}.tif"));
            crate::write_raster_dataset(&one, &tif, &crate::RasterWriteOptions::default()).unwrap();
            std::fs::create_dir_all(at(&format!("lazy{k}"))).unwrap();
            let lazy = at(&format!("lazy{k}/s.zarr"));
            let mut src = crate::open_raster_by_window(&tif).unwrap();
            assert!(src.reads_by_window(), "case {k}");
            src.write(&lazy, &crate::RasterWriteOptions::default()).unwrap();
            let back = crate::open_raster(&lazy).unwrap().raster.data;
            assert_eq!((back.as_u64_slice(), back.as_i64_slice()), (data.as_u64_slice(), data.as_i64_slice()), "case {k}");
        }
    }

    /// A north-up grid of 30 m pixels turned: south-up, mirrored, both, and rotated.
    const TURNED: [[f64; 6]; 4] = [
        [500000.0, 30.0, 0.0, 4000000.0, 0.0, 30.0],
        [500000.0, -30.0, 0.0, 4000000.0, 0.0, -30.0],
        [500000.0, -30.0, 0.0, 4000000.0, 0.0, 30.0],
        [500000.0, 26.0, 15.0, 4000000.0, 15.0, -26.0],
    ];

    /// The pixels of a raster that is not north-up are translated as a north-up one's, and the
    /// output is placed as `gdal_translate` (3.13.3) places it: read whole, by window, by strips and
    /// through a VRT.
    #[test]
    fn turned_rasters_are_translated_as_north_up_ones() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: String| dir.path().join(name).to_str().unwrap().to_string();
        let options = [
            TranslateOptions::default(),
            TranslateOptions { src_win: Some((3.0, 2.0, 8.0, 6.0)), ..Default::default() },
            TranslateOptions {
                src_win: Some((2.5, 1.25, 8.5, 6.5)),
                out_size: Some((Size::Pixels(9), Size::Pixels(7))),
                resampling: Some(Resampling::Bilinear),
                ..Default::default()
            },
            TranslateOptions { src_win: Some((-2.0, -3.0, 10.0, 9.0)), ..Default::default() },
            TranslateOptions { scale: Some(Scale::default()), output_type: Some(DataType::U8), ..Default::default() },
        ];
        let upright = ds(20, 15);
        for (k, gt) in TURNED.into_iter().enumerate() {
            let mut source = upright.clone();
            source.set_geo_transform(gt);
            let tif = at(format!("{k}.tif"));
            crate::write_raster_dataset(&source, &tif, &Default::default()).unwrap();
            let vrt = at(format!("{k}.vrt"));
            let rect = "xOff=\"0\" yOff=\"0\" xSize=\"20\" ySize=\"15\"";
            let bands: String = (1..=source.raster.bands)
                .map(|b| {
                    format!(
                        "<VRTRasterBand dataType=\"{}\" band=\"{b}\"><SimpleSource><SourceFilename relativeToVRT=\"0\">{tif}\
                         </SourceFilename><SourceBand>{b}</SourceBand><SrcRect {rect}/><DstRect {rect}/></SimpleSource></VRTRasterBand>",
                        source.data_type_name()
                    )
                })
                .collect();
            let terms = gt.map(|v| v.to_string()).join(", ");
            std::fs::write(
                &vrt,
                format!("<VRTDataset rasterXSize=\"20\" rasterYSize=\"15\"><GeoTransform>{terms}</GeoTransform>{bands}</VRTDataset>"),
            )
            .unwrap();
            for (i, o) in options.iter().enumerate() {
                let expected = translate(&upright, o).unwrap();
                let (cols, rows) = (expected.raster.cols as f64, expected.raster.rows as f64);
                let (x, y, w, h) = o.src_win.unwrap_or((0.0, 0.0, 20.0, 15.0));
                let placed = [
                    gt[0] + x * gt[1] + y * gt[2],
                    gt[1] * w / cols,
                    gt[2] * h / rows,
                    gt[3] + x * gt[4] + y * gt[5],
                    gt[4] * w / cols,
                    gt[5] * h / rows,
                ];
                let check = |out: &RasterDataset, how: &str| {
                    assert_eq!(out.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{how}, grid {k}, options {i}");
                    let near = out.geo_transform().iter().zip(placed).all(|(a, b)| (a - b).abs() < 1e-8);
                    assert!(near, "{how}, grid {k}, options {i}: {:?} is not {placed:?}", out.geo_transform());
                };
                check(&translate(&source, o).unwrap(), "in memory");
                for path in [&tif, &vrt] {
                    let mut src = LazyRaster::open(path).unwrap();
                    check(&translate_lazy(&mut src, o, OverviewSelection::Auto).unwrap(), path);
                    let out = at(format!("out-{k}-{i}.tif"));
                    write_lazy(&mut src, o, OverviewSelection::Auto, &out, &Default::default(), Some(2)).unwrap();
                    check(&crate::open_raster(&out).unwrap(), "by strips");
                }
            }
        }
    }

    /// As `gdal_translate` (3.13.3): a mirrored raster takes a negative horizontal resolution and a
    /// window from its own top left corner; a rotated one takes neither.
    #[test]
    fn windows_and_resolutions_follow_the_axes_of_turned_rasters() {
        let turned = |gt| {
            let mut source = ds(20, 15);
            source.set_geo_transform(gt);
            source
        };
        let [south_up, mirrored, _, rotated] = TURNED.map(turned);
        let tr = |x| TranslateOptions { resolution: Some((x, 60.0)), ..Default::default() };
        let half = translate(&mirrored, &tr(-60.0)).unwrap();
        assert_eq!((half.raster.cols, half.raster.rows), (10, 8));
        assert_eq!(half.geo_transform(), [500000.0, -60.0, 0.0, 4000000.0, 0.0, -60.0]);
        let error = translate(&mirrored, &tr(60.0)).unwrap_err().to_string();
        assert!(error.contains("sign"), "{error}");
        let window = |ulx, uly, lrx, lry| TranslateOptions { proj_win: Some((ulx, uly, lrx, lry)), ..Default::default() };
        let part = translate(&south_up, &window(500060.0, 4000090.0, 500300.0, 4000270.0)).unwrap();
        assert_eq!((part.raster.cols, part.raster.rows), (8, 6));
        assert_eq!(part.geo_transform(), [500060.0, 30.0, 0.0, 4000090.0, 0.0, 30.0]);
        let whole = translate(&ds(20, 15), &TranslateOptions { src_win: Some((2.0, 3.0, 8.0, 6.0)), ..Default::default() }).unwrap();
        assert_eq!(part.raster.data.to_f64_vec(), whole.raster.data.to_f64_vec());
        assert!(translate(&south_up, &window(500060.0, 4000270.0, 500300.0, 4000090.0)).is_err());
        // From east to west on a mirrored raster; in the other order GDAL's window has a negative width.
        let part = translate(&mirrored, &window(499940.0, 3999910.0, 499700.0, 3999730.0)).unwrap();
        assert_eq!(part.geo_transform(), [499940.0, -30.0, 0.0, 3999910.0, 0.0, -30.0]);
        assert_eq!(part.raster.data.to_f64_vec(), whole.raster.data.to_f64_vec());
        assert!(translate(&mirrored, &window(499700.0, 3999910.0, 499940.0, 3999730.0)).is_err());
        for o in [tr(60.0), window(500060.0, 4000090.0, 500300.0, 4000000.0)] {
            let error = translate(&rotated, &o).unwrap_err().to_string();
            assert!(error.contains("rotated"), "{error}");
        }
    }

    /// A window in another CRS is a box on the ground: the same pixels are read whichever way the
    /// raster's axes run. GDAL 3.13.3 refuses them all but the north-up raster's.
    #[test]
    fn windows_in_another_crs_follow_the_axes_of_turned_rasters() {
        let (x, y, side) = (500000.0, 4000000.0, 1000.0);
        let (utm, geographic) = (SpatialRef::from_epsg(32610).unwrap(), SpatialRef::from_epsg(4326).unwrap());
        let ground = (x + 4300.0, y + 3300.0, x + 9700.0, y + 8700.0);
        let (west, south, east, north) = crate::ops::transform_bounds(&Transformer::new(&utm, &geographic).unwrap(), ground, 21).unwrap();
        let (cols, rows) = (20.0, 15.0);
        for resampling in [Resampling::Nearest, Resampling::Bilinear] {
            let o = TranslateOptions {
                proj_win: Some((west, north, east, south)),
                proj_win_srs: Some(geographic.clone()),
                resampling: Some(resampling),
                ..Default::default()
            };
            for gt in [
                [x, side, 0.0, y + rows * side, 0.0, -side],
                [x, side, 0.0, y, 0.0, side],
                [x + cols * side, -side, 0.0, y + rows * side, 0.0, -side],
                [x + cols * side, -side, 0.0, y, 0.0, side],
            ] {
                let mut source = ds(20, 15);
                source.raster.crs = crate::raster::CrsInfo::from_epsg(32610);
                source.set_geo_transform(gt);
                let out = translate(&source, &o).unwrap();
                let e = crate::raster::Extent::from_geo_transform(&out.geo_transform(), out.raster.cols, out.raster.rows);
                let covers = e.x_min <= ground.0 && e.y_min <= ground.1 && e.x_max >= ground.2 && e.y_max >= ground.3;
                let close =
                    e.x_min > ground.0 - side && e.y_min > ground.1 - side && e.x_max < ground.2 + side && e.y_max < ground.3 + side;
                assert!(covers && close, "{resampling:?} {gt:?}: {:?}", (e.x_min, e.y_min, e.x_max, e.y_max));
            }
        }
    }

    /// A translate written a few rows at a time writes the file the whole translate writes:
    /// strips resampled from a window, of a level, retyped, with new nodata or bounds, of some
    /// bands, from a GeoTIFF (with overviews and a mask, or with band statistics) and a VRT.
    #[test]
    fn translate_written_by_strips_is_the_whole_translate() {
        use crate::formats::RasterDriver;
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let rgb = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/resampled_reads/rgb_mask.tif").to_string();
        let mut stats = ds(37, 29);
        for band in &mut stats.band_metadata {
            band.items = vec![("STATISTICS_MAXIMUM".into(), "1072".into()), ("STATISTICS_MINIMUM".into(), "0".into())];
        }
        let stats_tif = at("stats.tif");
        crate::write_raster_dataset(&stats, &stats_tif, &crate::RasterWriteOptions::default()).unwrap();
        let vrt = at("rgb.vrt");
        let band = |b: usize| {
            format!(
                "<VRTRasterBand dataType=\"Byte\" band=\"{b}\"><SimpleSource><SourceFilename relativeToVRT=\"0\">{rgb}</SourceFilename>\
                 <SourceBand>{b}</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/></SimpleSource></VRTRasterBand>"
            )
        };
        std::fs::write(
            &vrt,
            format!(
                "<VRTDataset rasterXSize=\"64\" rasterYSize=\"48\"><GeoTransform>500000, 30, 0, 4100000, 0, -30</GeoTransform>{}</VRTDataset>",
                (1..=3).map(band).collect::<String>()
            ),
        )
        .unwrap();
        // A VRT downsampling its source by Lanczos: its windows are not its whole read's.
        let lanczos = at("lanczos.vrt");
        std::fs::write(
            &lanczos,
            format!(
                "<VRTDataset rasterXSize=\"20\" rasterYSize=\"15\"><VRTRasterBand dataType=\"Byte\" band=\"1\">\
                 <ComplexSource resampling=\"lanczos\"><SourceFilename relativeToVRT=\"0\">{rgb}</SourceFilename>\
                 <SourceBand>1</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"20\" ySize=\"15\"/></ComplexSource></VRTRasterBand></VRTDataset>"
            ),
        )
        .unwrap();
        let resized =
            |w, h, m| TranslateOptions { out_size: Some((Size::Pixels(w), Size::Pixels(h))), resampling: Some(m), ..Default::default() };
        let cases: Vec<(&str, TranslateOptions, OverviewSelection)> = vec![
            (&rgb, TranslateOptions::default(), OverviewSelection::Auto),
            (&vrt, TranslateOptions::default(), OverviewSelection::Auto),
            (&stats_tif, TranslateOptions::default(), OverviewSelection::Auto),
            (&stats_tif, TranslateOptions { output_type: Some(DataType::I16), ..Default::default() }, OverviewSelection::Auto),
            (
                &stats_tif,
                TranslateOptions { assign_nodata: Some(Some(5.0)), bands: vec![2], ..Default::default() },
                OverviewSelection::Auto,
            ),
            (
                &rgb,
                TranslateOptions { src_win: Some((3.0, 5.0, 54.0, 38.0)), ..resized(13, 9, Resampling::Bilinear) },
                OverviewSelection::Auto,
            ),
            (
                &vrt,
                TranslateOptions { src_win: Some((3.0, 5.0, 54.0, 38.0)), ..resized(25, 17, Resampling::Cubic) },
                OverviewSelection::Auto,
            ),
            // Read whole: an average of strips starting within source rows is not the whole's.
            (&rgb, resized(41, 31, Resampling::Average), OverviewSelection::None),
            (&rgb, resized(13, 9, Resampling::Lanczos), OverviewSelection::Auto),
            (&rgb, resized(13, 9, Resampling::Bilinear), OverviewSelection::Auto),
            (&rgb, resized(20, 15, Resampling::CubicSpline), OverviewSelection::Auto),
            (&rgb, resized(41, 31, Resampling::Nearest), OverviewSelection::None),
            (&rgb, TranslateOptions { src_win: Some((8.0, 4.0, 40.0, 32.0)), ..Default::default() }, OverviewSelection::Level(1)),
            (
                &vrt,
                TranslateOptions { bands: vec![3, 1], assign_ullr: Some((0.0, 48.0, 64.0, 0.0)), ..Default::default() },
                OverviewSelection::Auto,
            ),
            (
                &stats_tif,
                TranslateOptions { resolution: Some((7.0, 7.0)), resampling: Some(Resampling::Bilinear), ..Default::default() },
                OverviewSelection::Auto,
            ),
            (&vrt, TranslateOptions { src_win: Some((3.0, 5.0, 54.0, 38.0)), ..Default::default() }, OverviewSelection::Auto),
            // Read whole: the VRT's windows are not its whole read's.
            (&lanczos, TranslateOptions::default(), OverviewSelection::Auto),
        ];
        // Every case is written by strips but the average and the Lanczos resampling, the levels
        // read alone (`NONE` or a level) that are not copies, and the Lanczos VRT.
        for (k, (input, o, overview)) in cases.iter().enumerate() {
            let mut src = crate::open_raster_lazy(input).unwrap();
            let by_strips = matches!(plan_lazy(&mut src, o, *overview, MaskPlan::Skip).unwrap(), Planned::Read(r) if r.by_strips);
            let resampling = o.resampling.unwrap_or_default();
            let expected = !matches!(resampling, Resampling::Average | Resampling::Lanczos)
                && *overview == OverviewSelection::Auto
                && *input != lanczos.as_str();
            assert_eq!(by_strips, expected, "case {k}: {o:?}");
        }
        for (k, (input, o, overview)) in cases.iter().enumerate() {
            // A COG's overviews are the virtual ones, where the source has overviews, whichever overview
            // resampling is asked for (GDAL ignores it for them).
            let variants = [
                (RasterDriver::Cog, "cog.tif", Vec::new()),
                (RasterDriver::Cog, "cog_average.tif", vec![("OVERVIEW_RESAMPLING".to_string(), "AVERAGE".to_string())]),
                (RasterDriver::GTiff, "tif", Vec::new()),
            ];
            for (driver, ext, creation_options) in variants {
                let options = crate::RasterWriteOptions {
                    driver: Some(driver),
                    compression: Some("DEFLATE".into()),
                    creation_options,
                    ..Default::default()
                };
                let (whole, strips) = (at(&format!("{k}_whole.{ext}")), at(&format!("{k}_strips.{ext}")));
                let mut src = crate::open_raster_lazy(input).unwrap();
                let mut whole_options = options.clone();
                let whole_ds = match plan_lazy(&mut src, o, *overview, MaskPlan::Keep).unwrap() {
                    Planned::Translated(ds, mask) => {
                        whole_options.mask = mask;
                        ds
                    }
                    Planned::Read(r) => {
                        let ds = r.rows(&mut src, 0, r.read.size.1).unwrap();
                        if r.has_mask {
                            whole_options.mask = Some(r.mask_rows(&mut src, 0, r.read.size.1).unwrap());
                        }
                        let levels = virtual_levels(&src, &r, o, *overview, Some(driver), &options, r.has_mask).unwrap();
                        if !levels.is_empty() {
                            whole_options = options_with_virtual_levels(&mut src, &r, &levels, &whole_options).unwrap();
                        }
                        ds
                    }
                };
                crate::write_raster_dataset(&whole_ds, &whole, &whole_options).unwrap();
                write_lazy(&mut src, o, *overview, &strips, &options, Some(3)).unwrap();
                let case = format!("case {k} ({driver:?}): {o:?}");
                if driver == RasterDriver::Cog {
                    // The same file, byte for byte.
                    assert!(std::fs::read(&whole).unwrap() == std::fs::read(&strips).unwrap(), "{case}");
                    continue;
                }
                // A GeoTIFF written by strips has its directory at its end: the same raster.
                let (a, b) = (crate::open_raster(&whole).unwrap(), crate::open_raster(&strips).unwrap());
                assert_eq!(a.raster.data.data_type(), b.raster.data.data_type(), "{case}");
                assert_eq!(a.raster.data.to_f64_vec(), b.raster.data.to_f64_vec(), "{case}");
                assert_eq!((a.raster.cols, a.raster.rows, a.raster.bands), (b.raster.cols, b.raster.rows, b.raster.bands), "{case}");
                assert_eq!(a.geo_transform(), b.geo_transform(), "{case}");
                assert_eq!(a.band_nodata, b.band_nodata, "{case}");
                assert_eq!(a.band_metadata, b.band_metadata, "{case}");
                assert_eq!(a.raster.metadata, b.raster.metadata, "{case}");
                assert_eq!(a.crs().to_wkt(), b.crs().to_wkt(), "{case}");
            }
        }
    }

    #[test]
    fn copies_read_their_bands_together_as_band_by_band() {
        // A copy reads all its bands at once (a Zarr chunk holding many bands is then fetched
        // once), where gdal_translate's VRT reads bands that are not the first ones one by one:
        // the same values, nodata and masks, with a per-dataset mask, per-band nodata and alpha.
        let dir = tempfile::tempdir().unwrap();
        let rgb = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/resampled_reads/rgb_mask.tif").to_string();
        let vrt = dir.path().join("nodata_alpha.vrt").to_str().unwrap().to_string();
        let band = |b: usize, source: usize, extra: &str| {
            format!(
                "<VRTRasterBand dataType=\"Byte\" band=\"{b}\">{extra}<SimpleSource><SourceFilename relativeToVRT=\"0\">{rgb}</SourceFilename>\
                 <SourceBand>{source}</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/></SimpleSource></VRTRasterBand>"
            )
        };
        let bands_xml: String =
            [0, 7, 9].iter().enumerate().map(|(i, nd)| band(i + 1, i + 1, &format!("<NoDataValue>{nd}</NoDataValue>"))).collect();
        std::fs::write(
            &vrt,
            format!(
                "<VRTDataset rasterXSize=\"64\" rasterYSize=\"48\"><GeoTransform>500000, 30, 0, 4100000, 0, -30</GeoTransform>{bands_xml}{}</VRTDataset>",
                band(4, 1, "<ColorInterp>Alpha</ColorInterp>")
            ),
        )
        .unwrap();
        for (path, bands) in [
            (&rgb, vec![2, 3]),
            (&rgb, vec![2, 2]),
            (&rgb, vec![3, 2, 3]),
            (&vrt, vec![2, 3, 4]),
            (&vrt, vec![4, 2]),
            (&vrt, vec![2, 2]),
            (&vrt, vec![4, 2, 4]),
        ] {
            let mut src = crate::open_raster_lazy(path).unwrap();
            let read = ResampledReadOptions {
                bands: bands.clone(),
                window: Some((3.0, 5.0, 20.0, 10.0)),
                size: (20, 10),
                resampling: Resampling::Nearest,
                overview: OverviewSelection::Auto,
            };
            let together = src.read_resampled(&read).unwrap();
            let by_band = src.read_resampled_by_band(&read).unwrap();
            assert_eq!(together.raster.data.to_f64_vec(), by_band.raster.data.to_f64_vec(), "{path} {bands:?}");
            assert_eq!(together.band_nodata, by_band.band_nodata, "{path} {bands:?}");
            let (_, masks) = src.read_resampled_with_masks(&read).unwrap();
            let each: Vec<u8> = bands
                .iter()
                .flat_map(|&b| src.read_resampled_with_masks(&ResampledReadOptions { bands: vec![b], ..read.clone() }).unwrap().1)
                .collect();
            assert_eq!(masks, each, "{path} {bands:?}");
            assert!(masks.contains(&0) && masks.contains(&255), "{path} {bands:?}: masked and valid pixels");
            // translate takes that read, and gives what translating the whole source gives.
            let o = TranslateOptions { src_win: Some((3.0, 5.0, 20.0, 10.0)), bands: bands.clone(), ..Default::default() };
            assert!(
                matches!(plan_lazy(&mut src, &o, OverviewSelection::Auto, MaskPlan::Skip).unwrap(), Planned::Read(r) if r.together && r.copy)
            );
            let lazy = translate_lazy(&mut src, &o, OverviewSelection::Auto).unwrap();
            let eager = translate(&src.read().unwrap(), &o).unwrap();
            assert_eq!(lazy.raster.data.to_f64_vec(), eager.raster.data.to_f64_vec(), "{path} {bands:?}");
            assert_eq!(lazy.band_nodata, eager.band_nodata, "{path} {bands:?}");
        }
        // A VRT read whole (of resampled sources) reads bands that are not its first ones one by
        // one, as it holds the bands of a read as 8-byte values at once.
        let whole = dir.path().join("lanczos.vrt").to_str().unwrap().to_string();
        let lanczos = |b: usize| {
            format!(
                "<VRTRasterBand dataType=\"Byte\" band=\"{b}\"><ComplexSource resampling=\"lanczos\"><SourceFilename relativeToVRT=\"0\">{rgb}</SourceFilename>\
                 <SourceBand>{b}</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"64\" ySize=\"48\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"20\" ySize=\"15\"/></ComplexSource></VRTRasterBand>"
            )
        };
        std::fs::write(&whole, format!("<VRTDataset rasterXSize=\"20\" rasterYSize=\"15\">{}{}</VRTDataset>", lanczos(1), lanczos(2)))
            .unwrap();
        let mut src = crate::open_raster_lazy(&whole).unwrap();
        assert!(!src.reads_by_window());
        let o = TranslateOptions { src_win: Some((2.0, 3.0, 10.0, 8.0)), bands: vec![2], ..Default::default() };
        assert!(
            matches!(plan_lazy(&mut src, &o, OverviewSelection::Auto, MaskPlan::Skip).unwrap(), Planned::Read(r) if r.copy && !r.together)
        );
    }

    /// Dataset items exercising each of `gdal_translate`'s rules, and a dataset-level statistic,
    /// which it copies whatever the options (unlike a band's).
    const ITEMS: [(&str, &str); 8] = [
        ("STATISTICS_MINIMUM", "1"),
        ("DS_KEY", "ds_value"),
        ("TIFFTAG_MINSAMPLEVALUE", "1"),
        ("TIFFTAG_MAXSAMPLEVALUE", "2"),
        ("NITF_BLOCKA_X", "b"),
        ("CACHE_PATH", "/c"),
        ("NODATA_VALUES", "0 0"),
        ("AREA_OR_POINT", "Point"),
    ];

    /// Each case's options and the items `gdal_translate` leaves out of its output.
    fn item_cases() -> Vec<(&'static str, TranslateOptions, Vec<&'static str>)> {
        let values = vec!["TIFFTAG_MINSAMPLEVALUE", "TIFFTAG_MAXSAMPLEVALUE", "CACHE_PATH"];
        vec![
            ("copy", TranslateOptions::default(), vec![]),
            ("-ot Float64", TranslateOptions { output_type: Some(DataType::F64), ..Default::default() }, values.clone()),
            ("-ot Float32 (the source's)", TranslateOptions { output_type: Some(DataType::F32), ..Default::default() }, values.clone()),
            ("-scale", TranslateOptions { scale: Some(Scale::default()), ..Default::default() }, values.clone()),
            ("-scale -exponent 2", TranslateOptions { scale: Some(Scale::default()), exponent: Some(2.0), ..Default::default() }, values),
            ("-a_nodata", TranslateOptions { assign_nodata: Some(Some(5.0)), ..Default::default() }, vec!["CACHE_PATH"]),
            (
                "-srcwin",
                TranslateOptions { src_win: Some((1.0, 1.0, 10.0, 10.0)), ..Default::default() },
                vec!["NITF_BLOCKA_X", "CACHE_PATH"],
            ),
            (
                "-projwin",
                TranslateOptions { proj_win: Some((110.0, 190.0, 210.0, 90.0)), ..Default::default() },
                vec!["NITF_BLOCKA_X", "CACHE_PATH"],
            ),
            // A window covering the whole raster is the whole raster: GDAL compares the window.
            ("-srcwin (whole)", TranslateOptions { src_win: Some((0.0, 0.0, 32.0, 32.0)), ..Default::default() }, vec![]),
            ("-projwin (whole)", TranslateOptions { proj_win: Some((100.0, 200.0, 420.0, -120.0)), ..Default::default() }, vec![]),
            (
                "-outsize",
                TranslateOptions { out_size: Some((Size::Pixels(16), Size::Pixels(16))), ..Default::default() },
                vec!["CACHE_PATH"],
            ),
            ("-tr", TranslateOptions { resolution: Some((20.0, 20.0)), ..Default::default() }, vec!["CACHE_PATH"]),
            (
                "-a_ullr",
                TranslateOptions { assign_ullr: Some((0.0, 10.0, 10.0, 0.0)), ..Default::default() },
                vec!["NITF_BLOCKA_X", "CACHE_PATH"],
            ),
            (
                "-a_srs",
                TranslateOptions { assign_srs: Some(SpatialRef::from_epsg(4326).unwrap()), ..Default::default() },
                vec!["CACHE_PATH"],
            ),
            ("-b 1", TranslateOptions { bands: vec![1], ..Default::default() }, vec!["NODATA_VALUES", "CACHE_PATH"]),
            ("-b 2 -b 1", TranslateOptions { bands: vec![2, 1], ..Default::default() }, vec!["NODATA_VALUES", "CACHE_PATH"]),
        ]
    }

    /// The source's dataset items are copied as `gdal_translate` of GDAL 3.13.3 copies them
    /// (measured on VRT, ERDAS Imagine and JPEG 2000 sources, copied to GeoTIFF, ENVI and
    /// ERMapper), but for terrio's own items and the subdatasets.
    #[test]
    fn dataset_items_are_copied_as_gdal_translate_copies_them() {
        let mut d = ds(32, 32);
        d.raster.metadata = ITEMS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        d.raster.metadata.push(("TERRIO#BAND_1_SCALE".into(), "2".into()));
        d.raster.metadata.push(("SUBDATASET_1_NAME".into(), "x".into()));
        d.raster.metadata.push(("SUBDATASET_1_DESC".into(), "y".into()));
        for (case, o, dropped) in item_cases() {
            let expected: Vec<(String, String)> =
                ITEMS.iter().filter(|(k, _)| !dropped.contains(k)).map(|(k, v)| (k.to_string(), v.to_string())).collect();
            assert_eq!(translate(&d, &o).unwrap().raster.metadata, expected, "{case}");
        }
        // A raster read whole for `-ovr NONE` is not copied as it is: CACHE_PATH is dropped.
        let none = translate_with_overview(&d, &TranslateOptions::default(), OverviewSelection::None).unwrap().raster.metadata;
        let expected: Vec<(String, String)> =
            ITEMS.iter().filter(|(k, _)| *k != "CACHE_PATH").map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(none, expected);
    }

    /// Reference: `gdal_translate` 3.13.3, which copies each selected band's own items.
    #[test]
    fn numbered_band_items_follow_the_selected_bands() {
        let own = |items: &[(&str, &str)]| items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        let mut d = ds(4, 4);
        d.raster.metadata = own(&[("DS_KEY", "x"), ("BAND_1#time", "10"), ("BAND_2#time", "20")]);
        for (bands, expected) in [
            (vec![2], own(&[("DS_KEY", "x"), ("BAND_1#time", "20")])),
            (vec![2, 1], own(&[("DS_KEY", "x"), ("BAND_2#time", "10"), ("BAND_1#time", "20")])),
            (vec![2, 2], own(&[("DS_KEY", "x"), ("BAND_1#time", "20"), ("BAND_2#time", "20")])),
            (vec![], d.raster.metadata.clone()),
        ] {
            let o = TranslateOptions { bands: bands.clone(), ..Default::default() };
            assert_eq!(translate(&d, &o).unwrap().raster.metadata, expected, "{bands:?}");
            let mut lazy = crate::LazyRaster::from(d.clone());
            assert_eq!(translate_lazy(&mut lazy, &o, OverviewSelection::Auto).unwrap().raster.metadata, expected, "{bands:?}");
        }
    }

    /// Two complex bands, each read as a real and an imaginary one.
    #[test]
    fn numbered_items_of_complex_bands_follow_their_components() {
        let own = |items: &[(&str, &str)]| items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        let cfg = crate::RasterConfig { cols: 1, rows: 1, bands: 4, data_type: DataType::F32, ..Default::default() };
        let mut d = RasterDataset::new(crate::Raster::from_data(cfg, vec![1.0, 2.0, 3.0, 4.0]).unwrap(), false);
        d.complex = true;
        d.raster.metadata = own(&[("BAND_1#time", "10"), ("BAND_2#time", "20")]);
        for (bands, output_type, expected) in [
            (vec![], None, own(&[("BAND_1#time", "10"), ("BAND_2#time", "20")])),
            (vec![3, 4], None, own(&[("BAND_1#time", "20")])),
            (vec![2], None, own(&[("BAND_1#time", "10")])),
            (vec![1, 3], None, own(&[("BAND_1#time", "10"), ("BAND_2#time", "20")])),
            (vec![1, 2], Some(DataType::U8), own(&[("BAND_1#time", "10"), ("BAND_2#time", "10")])),
        ] {
            let o = TranslateOptions { bands: bands.clone(), output_type, ..Default::default() };
            assert_eq!(translate(&d, &o).unwrap().raster.metadata, expected, "{bands:?}");
            let mut lazy = crate::LazyRaster::from(d.clone());
            assert_eq!(translate_lazy(&mut lazy, &o, OverviewSelection::Auto).unwrap().raster.metadata, expected, "{bands:?}");
        }
    }

    /// A translate read by window, whole or written by strips, copies the items the translate of
    /// the raster in memory copies.
    #[test]
    fn dataset_items_agree_read_whole_by_window_and_by_strips() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let mut d = ds(32, 32);
        d.raster.metadata = ITEMS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let source = at("items.tif");
        crate::write_raster_dataset(&d, &source, &Default::default()).unwrap();
        let whole = crate::open_raster(&source).unwrap();
        assert!(whole.raster.metadata.iter().any(|(k, _)| k == "DS_KEY"), "{:?}", whole.raster.metadata);
        for (case, o, dropped) in item_cases() {
            let expected = translate(&whole, &o).unwrap().raster.metadata;
            assert!(expected.iter().any(|(k, _)| k == "DS_KEY") && !expected.iter().any(|(k, _)| dropped.contains(&k.as_str())), "{case}");
            let mut src = crate::open_raster_lazy(&source).unwrap();
            assert_eq!(translate_lazy(&mut src, &o, OverviewSelection::Auto).unwrap().raster.metadata, expected, "{case}");
            let strips = at("strips.tif");
            write_lazy(&mut src, &o, OverviewSelection::Auto, &strips, &Default::default(), Some(3)).unwrap();
            let written = crate::open_raster(&strips).unwrap().raster.metadata;
            let written_whole = at("whole.tif");
            crate::write_raster_dataset(&translate(&whole, &o).unwrap(), &written_whole, &Default::default()).unwrap();
            assert_eq!(written, crate::open_raster(&written_whole).unwrap().raster.metadata, "{case}");
        }
        // A copy read at full resolution without overviews (`-ovr NONE`) is not copied as
        // it is: CACHE_PATH alone is dropped (GDAL 3.13.3).
        let mut src = crate::open_raster_lazy(&source).unwrap();
        let none = translate_lazy(&mut src, &TranslateOptions::default(), OverviewSelection::None).unwrap().raster.metadata;
        let auto = translate_lazy(&mut src, &TranslateOptions::default(), OverviewSelection::Auto).unwrap().raster.metadata;
        assert_eq!(none, auto.iter().filter(|(k, _)| k != "CACHE_PATH").cloned().collect::<Vec<_>>());
        assert!(none.iter().any(|(k, _)| k == "NITF_BLOCKA_X"));
        // GDAL parses `AUTO-0` as `AUTO`: the copy keeps CACHE_PATH.
        let zero = translate_lazy(&mut src, &TranslateOptions::default(), OverviewSelection::AutoOffset(0)).unwrap().raster.metadata;
        assert_eq!(zero, auto);
    }

    /// With an explicit level (`-ovr 0`), the whole level copies the source's items but
    /// CACHE_PATH, and a window of it drops NITF_BLOCKA_* too. GDAL 3.13.3 takes them from the
    /// overview's own dataset where the format has one: a documented difference.
    #[test]
    fn explicit_levels_copy_the_source_items() {
        use crate::ops::overview::{OverviewOptions, add_overviews};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.tif");
        let path = path.to_str().unwrap();
        let mut d = ds(64, 48);
        d.raster.metadata = ITEMS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        crate::write_raster_dataset(&d, path, &Default::default()).unwrap();
        add_overviews(path, &OverviewOptions { levels: vec![2], ..Default::default() }).unwrap();
        let mut src = crate::open_raster_lazy(path).unwrap();
        let items = src.header().raster.metadata.clone();
        assert!(items.iter().any(|(k, _)| k == "DS_KEY"), "{items:?}");
        let without = |dropped: &[&str]| items.iter().filter(|(k, _)| !dropped.contains(&k.as_str())).cloned().collect::<Vec<_>>();
        let level = OverviewSelection::Level(0);
        let whole = translate_lazy(&mut src, &TranslateOptions::default(), level).unwrap();
        assert_eq!((whole.raster.cols, whole.raster.rows), (32, 24));
        assert_eq!(whole.raster.metadata, without(&["CACHE_PATH"]));
        let window = TranslateOptions { src_win: Some((8.0, 8.0, 32.0, 24.0)), ..Default::default() };
        let part = translate_lazy(&mut src, &window, level).unwrap();
        assert_eq!(part.raster.metadata, without(&["CACHE_PATH", "NITF_BLOCKA_X"]));
    }

    #[test]
    fn srcwin_and_band() {
        let d = ds(10, 8);
        let o = TranslateOptions { src_win: Some((2.0, 3.0, 4.0, 2.0)), bands: vec![2], ..Default::default() };
        let out = translate(&d, &o).unwrap();
        assert_eq!((out.raster.cols, out.raster.rows, out.raster.bands), (4, 2, 1));
        assert_eq!(out.geo_transform(), [120.0, 10.0, 0.0, 170.0, 0.0, -10.0]);
        assert_eq!(out.raster.data.to_f64_vec(), vec![1032.0, 1033.0, 1034.0, 1035.0, 1042.0, 1043.0, 1044.0, 1045.0]);
    }

    #[test]
    fn projwin_partially_outside() {
        let d = ds(10, 8);
        let o = TranslateOptions { proj_win: Some((80.0, 200.0, 120.0, 180.0)), bands: vec![1], ..Default::default() };
        let out = translate(&d, &o).unwrap();
        assert_eq!((out.raster.cols, out.raster.rows), (4, 2));
        // Two columns left of the raster are filled with 0 (no nodata).
        assert_eq!(out.raster.data.to_f64_vec(), vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 10.0, 11.0]);
    }

    #[test]
    fn scale_and_type() {
        let d = ds(10, 8);
        let o = TranslateOptions {
            bands: vec![1],
            output_type: Some(DataType::U8),
            scale: Some(Scale { src: Some((0.0, 79.0)), dst: Some((0.0, 255.0)) }),
            ..Default::default()
        };
        let out = translate(&d, &o).unwrap();
        let v = out.raster.data.to_f64_vec();
        assert_eq!(v[0], 0.0);
        assert_eq!(v[79], 255.0);
        assert_eq!(v[1], (255.0f64 / 79.0).round());
    }

    #[test]
    fn outsize_percent() {
        let d = ds(10, 8);
        let o = TranslateOptions { out_size: Some((Size::Percent(50.0), Size::Percent(50.0))), bands: vec![1], ..Default::default() };
        let out = translate(&d, &o).unwrap();
        assert_eq!((out.raster.cols, out.raster.rows), (5, 4));
        assert_eq!(out.geo_transform()[1], 20.0);
        // Nearest: output pixel (0, 0) reads source (1, 1).
        assert_eq!(out.raster.data.to_f64_vec()[0], 11.0);
    }

    /// A dataset translated where its pixels are holds what a copy of them holds: a float32
    /// signaling NaN quieted and UInt64 values past `f64`'s whole numbers rounded alike, with new
    /// nodata, bands or bounds; other windows, types and band orders are copied.
    #[test]
    fn translate_in_place_converts_as_a_copy() {
        let mut f32s = ds(3, 2);
        let RasterData::F32(v) = &mut f32s.raster.data else { panic!("not float32") };
        (v[1], v[2], v[3]) = (f32::from_bits(0x7f80_0001), f32::from_bits(0xffc0_1234), -1.0);
        let mut u64s = ds(3, 2);
        u64s.raster.data_type = DataType::U64;
        u64s.raster.data = RasterData::U64((1..12).map(|i| (1u64 << 53) + i).chain([u64::MAX]).collect());
        let bits = |d: &RasterData| match d {
            RasterData::F32(v) => v.iter().map(|x| u64::from(x.to_bits())).collect::<Vec<_>>(),
            RasterData::F64(v) => v.iter().map(|x| x.to_bits()).collect(),
            RasterData::U64(v) => v.clone(),
            _ => unreachable!(),
        };
        let base = TranslateOptions::default();
        let options = [
            base.clone(),
            TranslateOptions { assign_nodata: Some(Some(5.0)), assign_ullr: Some((0.0, 20.0, 30.0, 0.0)), ..base.clone() },
            TranslateOptions { bands: vec![1, 2], output_type: Some(DataType::F32), ..base.clone() },
            TranslateOptions { bands: vec![2, 1], ..base.clone() },
            TranslateOptions { bands: vec![2], ..base.clone() },
            TranslateOptions { output_type: Some(DataType::F64), ..base.clone() },
            TranslateOptions { src_win: Some((1.0, 0.0, 2.0, 2.0)), ..base.clone() },
        ];
        let at = |d: &RasterData| crate::pixel::with_data!(d, v => v.as_ptr() as usize);
        for d in [f32s, u64s] {
            for (i, o) in options.iter().enumerate() {
                let owned = d.clone();
                let pixels = at(&owned.raster.data);
                let (copy, in_place) = (translate(&d, o).unwrap(), translate_owned(owned, o).unwrap());
                // The options copying every band in the source's type keep the pixels' buffer.
                let kept = i < 2 || (i == 2 && d.raster.data_type == DataType::F32);
                assert_eq!(at(&in_place.raster.data) == pixels, kept, "{o:?}");
                assert_eq!(bits(&in_place.raster.data), bits(&copy.raster.data), "{:?} {o:?}", d.raster.data_type);
                assert_eq!(in_place.band_nodata, copy.band_nodata);
                assert_eq!(in_place.geo_transform(), copy.geo_transform());
            }
        }
    }

    /// A copy of a local file takes strips of half the bytes; one of a remote file does not, which would ask for
    /// its blocks in more requests, nor does an output that is resampled.
    #[cfg(remote)]
    #[test]
    fn copies_of_local_files_take_smaller_strips() {
        let _http = crate::http::cache_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tif");
        let path = path.to_str().unwrap();
        crate::write_raster_dataset(&ds(16, 16), path, &crate::RasterWriteOptions::default()).unwrap();
        let (url, _) = crate::http::tests::serve(std::fs::read(path).unwrap(), crate::http::tests::Mode::Ranges);
        let whole = crate::ops::strips::strip_rows(1024, 1, 8, Some(16));
        let half = crate::ops::strips::strip_rows_of_blocks(1024, 1, 8, Some(16), None);
        let rows = |path: &str, copy: bool| rows_of_strips(&LazyRaster::open(path).unwrap(), copy, 1024, 1, Some(16));
        assert_eq!((rows(path, true), rows(path, false)), (half, whole));
        assert_eq!(rows(&url, true), whole);
    }

    /// The pixels of the integer types that are left as they are, not converted, are those of a copy.
    #[test]
    fn translate_in_place_keeps_small_integers_as_a_copy() {
        let samples = [
            (DataType::U8, RasterData::U8((0..=u8::MAX).collect())),
            (DataType::I8, RasterData::I8((i8::MIN..=i8::MAX).collect())),
            (DataType::U16, RasterData::U16((0..=u16::MAX).collect())),
            (DataType::I16, RasterData::I16((i16::MIN..=i16::MAX).collect())),
            (DataType::U32, RasterData::U32((0..256).map(|i| u32::MAX / 255 * i).collect())),
            (DataType::I32, RasterData::I32((0..256).map(|i| i32::MIN.wrapping_add_unsigned(u32::MAX / 255 * i)).collect())),
        ];
        for (data_type, data) in samples {
            let mut d = ds(1, 1);
            d.raster.bands = 1;
            d.raster.cols = 256;
            d.raster.rows = data.len() / 256;
            d.raster.data_type = data_type;
            d.raster.data = data;
            let o = TranslateOptions::default();
            let (copy, in_place) = (translate(&d, &o).unwrap(), translate_owned(d.clone(), &o).unwrap());
            // Exact: these types' values are all whole numbers of `f64`.
            let values = in_place.raster.data.to_f64_vec();
            assert!(values == copy.raster.data.to_f64_vec() && values == d.raster.data.to_f64_vec(), "{data_type:?}");
        }
    }

    /// A float32 raster of uneven values, with -inf nodata pixels at the left corners if `nodata`.
    fn uneven(cols: usize, rows: usize, nodata: bool) -> RasterDataset {
        let cfg = RasterConfig {
            cols,
            rows,
            bands: 1,
            x_min: 100.0,
            y_min: 200.0 - rows as f64 * 10.0,
            cell_size: 10.0,
            cell_size_y: Some(10.0),
            nodata: f64::NEG_INFINITY,
            data_type: DataType::F32,
            crs: crate::raster::CrsInfo::default(),
            metadata: vec![],
        };
        let mut data: Vec<f64> = (0..cols * rows).map(|i| (((i * 7919) % 1000) as f64 / 7.3) as f32 as f64).collect();
        if nodata {
            data[0] = f64::NEG_INFINITY;
            data[(rows - 1) * cols] = f64::NEG_INFINITY;
        }
        RasterDataset::new(Raster::from_data(cfg, data).unwrap(), nodata)
    }

    fn bits(d: &RasterDataset, o: &TranslateOptions) -> Vec<u32> {
        translate(d, o).unwrap().raster.data.to_f64_vec().iter().map(|v| (*v as f32).to_bits()).collect()
    }

    /// A Float64 raster of values beyond Float32's range and infinities, to Float32: GDAL 3.13.3's
    /// `gdal_translate -ot Float32` stores the largest Float32 value (of the value's sign) for each,
    /// infinities included, for a copy and by nearest neighbour, bilinear or average resampling
    /// (cubic next to NaN and infinite values still differs), and keeps NaN; GDAL 3.12.2 stores
    /// infinities.
    /// A rescaled output (`-scale`) keeps them infinite, a Float32 source keeps its infinities, and
    /// the nodata value and the fill of a window beyond the raster are not saturated.
    #[test]
    fn float64_values_beyond_float32_saturate_to_its_largest_from_gdal_3_13() {
        let values = [1e39, -1e39, 1e300, -1e300, 3.402_823_6e38, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 0.5, f64::from(f32::MAX)];
        let raster = |data_type, data: &[f64], rows: usize, nodata: f64| {
            let cfg = RasterConfig {
                cols: data.len() / rows,
                rows,
                bands: 1,
                x_min: 0.0,
                y_min: 0.0,
                cell_size: 1.0,
                cell_size_y: Some(1.0),
                nodata,
                data_type,
                crs: crate::raster::CrsInfo::default(),
                metadata: vec![],
            };
            RasterDataset::new(Raster::from_data(cfg, data.to_vec()).unwrap(), true)
        };
        let to_f32 = TranslateOptions { output_type: Some(DataType::F32), ..Default::default() };
        let max = f64::from(f32::MAX);
        let nan = f64::NAN;
        let same = |actual: Vec<f64>, expected: &[f64]| {
            assert!(actual.iter().zip(expected).all(|(a, e)| a == e || (a.is_nan() && e.is_nan())), "{actual:?} against {expected:?}");
            assert_eq!(actual.len(), expected.len());
        };
        let modern = |f: &dyn Fn() -> Vec<f64>| crate::config::with_options(&[("TERRIO_GDAL_COMPAT", "3.13")], f);
        let source = raster(DataType::F64, &values, 1, -9999.0);
        same(
            modern(&|| translate(&source, &to_f32).unwrap().raster.data.to_f64_vec()),
            &[max, -max, max, -max, max, max, -max, nan, 0.5, max],
        );
        // The 3.12 profile stores infinities.
        let inf = f64::INFINITY;
        same(
            crate::config::with_options(&[("TERRIO_GDAL_COMPAT", "3.12")], || {
                translate(&source, &to_f32).unwrap().raster.data.to_f64_vec()
            }),
            &[inf, -inf, inf, -inf, inf, inf, -inf, nan, 0.5, max],
        );
        // Two rows of cells holding only overflow, resampled to twice the columns and to one row
        // (GDAL 3.13.3's values), and with infinities by nearest neighbour.
        let overflow = [1e39, 1e39, -1e300, -1e300, 1e39, 1e39, -1e300, -1e300];
        let grid = raster(DataType::F64, &overflow, 2, -9999.0);
        let size = |w, h| Some((Size::Pixels(w), Size::Pixels(h)));
        let row = [max, max, max, max, -max, -max, -max, -max];
        let wide = |resampling, grid: &RasterDataset| {
            let o = TranslateOptions { out_size: size(8, 2), resampling: Some(resampling), ..to_f32.clone() };
            modern(&|| translate(grid, &o).unwrap().raster.data.to_f64_vec())
        };
        same(wide(Resampling::Nearest, &grid), &[row, row].concat());
        let blended = [max, max, max, -max, -max, -max, -max, -max];
        same(wide(Resampling::Bilinear, &grid), &[blended, blended].concat());
        let o = TranslateOptions { out_size: size(2, 1), resampling: Some(Resampling::Average), ..to_f32.clone() };
        same(modern(&|| translate(&grid, &o).unwrap().raster.data.to_f64_vec()), &[max, -max]);
        let infinite = raster(DataType::F64, &[1e39, 1e39, -1e300, f64::INFINITY, 1e39, 1e39, -1e300, f64::NEG_INFINITY], 2, -9999.0);
        same(
            wide(Resampling::Nearest, &infinite),
            &[[max, max, max, max, -max, -max, max, max], [max, max, max, max, -max, -max, -max, -max]].concat(),
        );
        // Rescaled values are not saturated.
        let scaled = TranslateOptions { scale: Some(Scale { src: Some((0.0, 1.0)), dst: Some((0.0, 1.0)) }), ..to_f32.clone() };
        let rescaled = raster(DataType::F64, &[1e39, f64::INFINITY], 1, -9999.0);
        let out = modern(&|| translate(&rescaled, &scaled).unwrap().raster.data.to_f64_vec());
        assert!(out.iter().all(|v| v.is_infinite()), "{out:?}");
        // A Float32 source keeps its infinities.
        let infinities = [f64::INFINITY, f64::NEG_INFINITY, 1.5];
        let f32_source = raster(DataType::F32, &infinities, 1, -9999.0);
        same(modern(&|| translate(&f32_source, &to_f32).unwrap().raster.data.to_f64_vec()), &infinities);
        // A nodata value beyond Float32's range is kept as declared, its pixels saturate, and the
        // fill of a window past the raster is its cast, as GDAL 3.13.3 writes them.
        let sentinel = [f64::MIN, 1.0, 2.0, f64::MIN];
        let with_nodata = raster(DataType::F64, &sentinel, 1, f64::MIN);
        let window = TranslateOptions { src_win: Some((-1.0, 0.0, 6.0, 1.0)), ..to_f32.clone() };
        let out = modern(&|| {
            let out = translate(&with_nodata, &window).unwrap();
            assert_eq!(out.band_nodata(1), Some(f64::MIN));
            out.raster.data.to_f64_vec()
        });
        same(out, &[-f64::INFINITY, -max, 1.0, 2.0, -max, -f64::INFINITY]);
    }

    #[test]
    fn resamples_with_gdal_arithmetic() {
        // gdal_translate 3.12's outputs (float32 bits) for the same rasters.
        let size = |w, h| Some((Size::Pixels(w), Size::Pixels(h)));
        let average = |w, h| TranslateOptions { out_size: size(w, h), resampling: Some(Resampling::Average), ..Default::default() };
        // -outsize 4 3 -r average, with nodata: the sums over valid pixels.
        let expected = [
            0x427fa334, 0x42d30c40, 0x429a1539, 0x423b1ea6, 0x420ad453, 0x424acdc4, 0x42d01be0, 0x42a1d174, 0x428202b3, 0x421a4cc9,
            0x424c0abf, 0x42c60dc1,
        ];
        assert_eq!(bits(&uneven(11, 7, true), &average(4, 3)), expected);
        // Without nodata: weighted sums scaled by the pixel count.
        let expected = [
            0x4257cc43, 0x42d30c40, 0x429a1539, 0x423b1ea6, 0x420ad453, 0x424acdc4, 0x42d01be0, 0x42a1d174, 0x4289ac4b, 0x421a4cc9,
            0x424c0abf, 0x42c60dc1,
        ];
        assert_eq!(bits(&uneven(11, 7, false), &average(4, 3)), expected);
        // A factor of two: float32 sums of quarters, four pixels at a time, then one by one.
        let expected = [
            0x4281b9dd, 0x42de542a, 0x42b1f1f9, 0x42858fc8, 0x42325b2e, 0x41b32d96, 0x42192694, 0x42edabd6, 0x42c149a5, 0x4294e774,
            0x42510a86, 0x41f08c46, 0x413b65b2, 0x42fd0382, 0x42d0a150, 0x42a43f20, 0x426fb9dc, 0x4216f57b, 0x419b1189, 0x42835eaf,
            0x42dff8fc, 0x42b396cc, 0x4287349b, 0x4235a4d2,
        ];
        assert_eq!(bits(&uneven(12, 8, false), &average(6, 4)), expected);
        // -outsize 5 3 -r bilinear: an infinite nodata pixel in a kernel makes GDAL's result NaN.
        let o = TranslateOptions { out_size: size(5, 3), resampling: Some(Resampling::Bilinear), ..Default::default() };
        let out = translate(&uneven(11, 7, true), &o).unwrap().raster.data.to_f64_vec();
        let expected = [
            0xffc00000u32,
            0x42cebddf,
            0x42bc9c4e,
            0x428aadd7,
            0x423f3b9e,
            0x42156352,
            0x42273fe1,
            0x429f2136,
            0x42c75050,
            0x429f9bce,
            0xffc00000,
            0x42391b8e,
            0x41ff0784,
            0x42988216,
            0x42ccf694,
        ];
        for (v, e) in out.iter().zip(expected) {
            let e = f32::from_bits(e);
            assert!(if e.is_nan() { v.is_nan() } else { *v as f32 == e }, "{v} vs {e}");
        }
    }

    /// A raster of 12 x 8 float64 pixels of 1 m from (0, 8), in EPSG:32610, holding
    /// `value(column, row)`.
    fn grid(value: impl Fn(usize, usize) -> f64) -> RasterDataset {
        typed_grid(DataType::F64, value)
    }

    /// [`grid`], of `data_type` pixels.
    fn typed_grid(data_type: DataType, value: impl Fn(usize, usize) -> f64) -> RasterDataset {
        let cfg = RasterConfig {
            cols: 12,
            rows: 8,
            bands: 1,
            x_min: 0.0,
            y_min: 0.0,
            cell_size: 1.0,
            cell_size_y: Some(1.0),
            nodata: -9999.0,
            data_type,
            crs: crate::raster::CrsInfo::from_epsg(32610),
            metadata: vec![],
        };
        let data = (0..96).map(|i| value(i % 12, i / 12)).collect();
        RasterDataset::new(Raster::from_data(cfg, data).unwrap(), false)
    }

    /// Whole values from 0 to 999 in no order, a different one in each pixel.
    fn uneven_values(c: usize, r: usize) -> f64 {
        ((c + 12 * r) * 7919 % 1000) as f64
    }

    /// Windows of 6 x 4 pixels from a fractional offset in x, in y and in both, each as a
    /// `srcwin` and as the `projwin` of the same bounds, with their offset in pixels.
    fn fractional_windows() -> Vec<(TranslateOptions, (f64, f64))> {
        let mut windows = Vec::new();
        for (x, y) in [(2.25, 1.0), (2.0, 1.25), (2.25, 1.75)] {
            windows.push((TranslateOptions { src_win: Some((x, y, 6.0, 4.0)), ..Default::default() }, (x, y)));
            windows.push((TranslateOptions { proj_win: Some((x, 8.0 - y, x + 6.0, 4.0 - y)), ..Default::default() }, (x, y)));
        }
        windows
    }

    /// A window at a fractional offset, read at its own size, is resampled at that offset, from
    /// a `srcwin` or a `projwin`, in x, in y and in both. On a ramp of ten per column and a
    /// hundred per row, a bilinear, cubic or cubic spline kernel, an average and a sum give each
    /// output pixel the ramp's value at its centre. On uneven values, each area statistic is that
    /// of the source pixels the output pixel overlaps; on 2 x 2 blocks of equal values, so is
    /// their most frequent value, which is not always the first pixel's. Nearest neighbour takes
    /// the pixel holding each output pixel's centre (a `projwin` read by it starts on a whole
    /// pixel).
    #[test]
    fn fractional_windows_read_at_their_size_are_resampled_at_their_offset() {
        let ramp = grid(|c, r| 10.0 * c as f64 + 100.0 * r as f64);
        let uneven = grid(uneven_values);
        for (window, (x, y)) in fractional_windows() {
            let by = |m: Resampling| TranslateOptions { resampling: Some(m), ..window.clone() };
            for m in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Average, Resampling::Sum] {
                let out = translate(&ramp, &by(m)).unwrap();
                assert_eq!(out.geo_transform(), [x, 1.0, 0.0, 8.0 - y, 0.0, -1.0], "{m:?} {window:?}");
                let v = out.raster.data.to_f64_vec();
                for (k, value) in v.iter().enumerate() {
                    let (i, j) = ((k % 6) as f64, (k / 6) as f64);
                    let centre = 10.0 * (x + i) + 100.0 * (y + j);
                    assert!((value - centre).abs() < 1e-9, "{m:?} {window:?}: pixel ({i}, {j}) is {value}, not {centre}");
                }
            }
            for m in [
                Resampling::Average,
                Resampling::Rms,
                Resampling::Mode,
                Resampling::Min,
                Resampling::Max,
                Resampling::Med,
                Resampling::Q1,
                Resampling::Q3,
                Resampling::Sum,
            ] {
                let v = translate(&uneven, &by(m)).unwrap().raster.data.to_f64_vec();
                for (k, value) in v.iter().enumerate() {
                    // The source pixels output pixel (i, j) overlaps, by row, each weighted by its
                    // area inside the output pixel for an average, RMS or sum, else by 1.
                    let (x0, y0) = (x + (k % 6) as f64, y + (k / 6) as f64);
                    let mut overlapped = Vec::new();
                    for r in y0.floor() as usize..(y0 + 1.0).ceil() as usize {
                        for c in x0.floor() as usize..(x0 + 1.0).ceil() as usize {
                            let area =
                                ((x0 + 1.0).min(c as f64 + 1.0) - x0.max(c as f64)) * ((y0 + 1.0).min(r as f64 + 1.0) - y0.max(r as f64));
                            let weighted = matches!(m, Resampling::Average | Resampling::Rms | Resampling::Sum);
                            overlapped.push((uneven_values(c, r), if weighted { area } else { 1.0 }));
                        }
                    }
                    let expected = crate::ops::warp::area_value(m, &mut overlapped, true).unwrap();
                    assert!((value - expected).abs() < 1e-9, "{m:?} {window:?}: pixel {k} is {value}, not {expected}");
                }
            }
        }
        // Each output pixel of a window fractional in x and y overlaps 2 x 2 source pixels, which
        // the blocks give a most frequent value other than the first pixel's in places.
        let block = |c: usize, r: usize| (c / 2 + r / 2) as f64;
        let blocks = grid(block);
        for (window, (x, y)) in fractional_windows().into_iter().filter(|(_, (x, y))| x.fract() != 0.0 && y.fract() != 0.0) {
            let v = translate(&blocks, &TranslateOptions { resampling: Some(Resampling::Mode), ..window.clone() })
                .unwrap()
                .raster
                .data
                .to_f64_vec();
            let (mut expected, mut first) = (Vec::new(), Vec::new());
            for k in 0..24 {
                let (c, r) = ((x + (k % 6) as f64) as usize, (y + (k / 6) as f64) as usize);
                let mut overlapped = [(c, r), (c + 1, r), (c, r + 1), (c + 1, r + 1)].map(|(c, r)| (block(c, r), 1.0));
                expected.push(crate::ops::warp::area_value(Resampling::Mode, &mut overlapped, true).unwrap());
                first.push(block(c, r));
            }
            assert_ne!(expected, first, "{window:?}: a most frequent value other than the first pixel's");
            assert_eq!(v, expected, "Mode {window:?}");
        }
        for (x, y) in [(2.25, 1.0), (2.75, 1.0), (2.0, 1.25), (2.0, 1.75), (2.25, 1.75)] {
            let o = TranslateOptions { src_win: Some((x, y, 6.0, 4.0)), resampling: Some(Resampling::Nearest), ..Default::default() };
            let v = translate(&uneven, &o).unwrap().raster.data.to_f64_vec();
            let holding = |k: usize| uneven_values((x + (k % 6) as f64 + 0.5) as usize, (y + (k / 6) as f64 + 0.5) as usize);
            assert_eq!(v, (0..24).map(holding).collect::<Vec<_>>(), "nearest from ({x}, {y})");
        }
    }

    /// A window at a fractional offset translates to the values the raster in memory gives from
    /// a GeoTIFF read by window, and from a file of a format read whole (an Esri ASCII grid,
    /// whose values are float32), by each method a GeoTIFF's window is resampled by, from a
    /// `srcwin` and a `projwin`, in x, in y and in both, and at a fractional size. A read whole
    /// gives them exactly; a read by window to within 1e-14 of each value, as it sums a kernel's
    /// or an area's terms in another order.
    #[test]
    fn fractional_windows_translate_alike_from_memory_from_a_whole_read_and_by_window() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, memory_f32) = (grid(uneven_values), typed_grid(DataType::F32, uneven_values));
        let (tif, asc) = (dir.path().join("uneven.tif"), dir.path().join("uneven.asc"));
        let (tif, asc) = (tif.to_str().unwrap(), asc.to_str().unwrap());
        crate::write_raster_dataset(&memory, tif, &crate::RasterWriteOptions::default()).unwrap();
        crate::write_raster_dataset(&memory_f32, asc, &crate::RasterWriteOptions::default()).unwrap();
        let mut windows: Vec<TranslateOptions> = fractional_windows().into_iter().map(|(w, _)| w).collect();
        // 6.5 x 4 pixels into 7 x 4, 6.5 x 3.5 pixels from a fractional offset into 7 x 4, and
        // 7.4 x 3.4 into 8 x 4.
        windows.push(TranslateOptions { src_win: Some((2.0, 1.0, 6.5, 4.0)), ..Default::default() });
        windows.push(TranslateOptions { src_win: Some((2.6, 1.6, 6.5, 3.5)), ..Default::default() });
        windows.push(TranslateOptions { src_win: Some((2.0, 1.25, 7.4, 3.4)), ..Default::default() });
        for window in &windows {
            for m in [
                Resampling::Nearest,
                Resampling::Bilinear,
                Resampling::Cubic,
                Resampling::CubicSpline,
                Resampling::Lanczos,
                Resampling::Average,
                Resampling::Rms,
                Resampling::Mode,
            ] {
                let o = TranslateOptions { resampling: Some(m), ..window.clone() };
                let mut lazy = crate::open_raster_lazy(tif).unwrap();
                assert!(
                    matches!(plan_lazy(&mut lazy, &o, OverviewSelection::Auto, MaskPlan::Skip).unwrap(), Planned::Read(_)),
                    "{m:?} {window:?}"
                );
                let read_whole = match open_path(asc, OverviewSelection::Auto).unwrap() {
                    OpenedRaster::Whole(_) => true,
                    OpenedRaster::Lazy(mut s) => {
                        matches!(plan_lazy(&mut s, &o, OverviewSelection::Auto, MaskPlan::Skip).unwrap(), Planned::Translated(..))
                    }
                };
                assert!(read_whole, "{m:?} {window:?}");
                let (expected, by_window) = (translate(&memory, &o).unwrap(), translate_path(tif, &o, OverviewSelection::Auto).unwrap());
                assert_eq!(by_window.geo_transform(), expected.geo_transform(), "{m:?} {window:?}");
                for (k, (a, b)) in by_window.raster.data.to_f64_vec().iter().zip(expected.raster.data.to_f64_vec()).enumerate() {
                    assert!((a - b).abs() <= 1e-14 * b.abs().max(1.0), "{m:?} {window:?}: pixel {k} is {a} by window, {b} in memory");
                }
                let (expected, whole) = (translate(&memory_f32, &o).unwrap(), translate_path(asc, &o, OverviewSelection::Auto).unwrap());
                assert_eq!(whole.geo_transform(), expected.geo_transform(), "{m:?} {window:?}");
                assert_eq!(whole.raster.data_type, DataType::F32, "{m:?} {window:?}");
                assert_eq!(whole.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{m:?} {window:?}");
            }
        }
    }

    /// A window at whole offsets, read at its own size, is the source's pixels copied, by every
    /// method, from a `srcwin` and from a `projwin`.
    #[test]
    fn whole_windows_read_at_their_size_are_copied_by_every_method() {
        let src = grid(uneven_values);
        let windows = [
            TranslateOptions { src_win: Some((2.0, 1.0, 6.0, 4.0)), ..Default::default() },
            TranslateOptions { proj_win: Some((2.0, 7.0, 8.0, 3.0)), ..Default::default() },
        ];
        let copied: Vec<f64> = (0..24).map(|k| uneven_values(2 + k % 6, 1 + k / 6)).collect();
        for window in &windows {
            for m in [
                Resampling::Nearest,
                Resampling::Bilinear,
                Resampling::Cubic,
                Resampling::CubicSpline,
                Resampling::Lanczos,
                Resampling::Average,
                Resampling::Rms,
                Resampling::Mode,
                Resampling::Min,
                Resampling::Max,
                Resampling::Med,
                Resampling::Q1,
                Resampling::Q3,
                Resampling::Sum,
            ] {
                let out = translate(&src, &TranslateOptions { resampling: Some(m), ..window.clone() }).unwrap();
                assert_eq!(out.geo_transform(), [2.0, 1.0, 0.0, 7.0, 0.0, -1.0], "{m:?} {window:?}");
                assert_eq!(out.raster.data.to_f64_vec(), copied, "{m:?} {window:?}");
            }
        }
    }

    /// A COG translated under a memory limit, its strips read in turn with fewer threads, is the
    /// file translated without the limit: its pixels and the overviews computed for it.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn a_cog_translated_under_a_memory_limit_is_the_file_translated_without() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (4096usize, 2048usize);
        let values: Vec<u16> = (0..cols * rows).map(|i| ((i * 31 + i / cols * 7) % 4099) as u16).collect();
        let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, ..Default::default() };
        let ds = RasterDataset::new(Raster::from_data_native(cfg, RasterData::U16(values)).unwrap(), false);
        let src = dir.path().join("src.tif").to_str().unwrap().to_string();
        let options = crate::RasterWriteOptions {
            driver: Some(crate::formats::RasterDriver::Cog),
            compression: Some("DEFLATE".into()),
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, &src, &options).unwrap();
        let (free, capped) = (dir.path().join("free.tif"), dir.path().join("capped.tif"));
        let (free_path, capped_path) = (free.to_str().unwrap().to_string(), capped.to_str().unwrap().to_string());
        crate::par::alone_on(4, 120, move || {
            let write = |out: &str| {
                let mut lazy = crate::open_raster_lazy(&src).unwrap();
                translate_lazy_to_file(&mut lazy, &TranslateOptions::default(), OverviewSelection::Auto, out, &options)
            };
            write(&free_path).unwrap();
            let written = {
                let _limit = crate::vsi::tests::RssLimit::set(64 << 20);
                assert!(super::super::strips::strips_in_turn(crate::usable_memory()));
                // The thread cap applies too, where the pool is larger than the cap.
                let pool = crate::par::pool_threads();
                assert!(pool <= 2 || super::super::strips::memory_threads(crate::usable_memory(), pool).is_some());
                write(&capped_path)
            };
            written.unwrap();
            assert_eq!(std::fs::read(&free_path).unwrap(), std::fs::read(&capped_path).unwrap());
            assert!(crate::open_raster_lazy(&capped_path).unwrap().overviews().len() >= 2, "the overviews are copied");
            true
        });
    }

    /// GDAL 3.12+ `gdal_translate` preserves a source's `GMF_PER_DATASET` mask across plain
    /// copies, windows, resizing (always nearest-neighbour on the mask band), scaling, retyping
    /// and partially out-of-bounds windows (filling outside pixels with 0), and matches across
    /// multi-strip streaming and whole-image fallbacks.
    #[test]
    fn translate_lazy_to_file_streams_masks_across_strips_windows_and_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("masked.tif");
        let (cols, rows) = (32, 24);
        let pixels: Vec<u8> = (0..cols * rows).map(|i| (i % 200) as u8).collect();
        let mask: Vec<u8> = (0..cols * rows).map(|i| if i % cols < 15 && i / cols < 11 { 0 } else { 255 }).collect();
        let raster = Raster::from_data_native(
            RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, ..Default::default() },
            RasterData::U8(pixels),
        )
        .unwrap();
        let mut ds = RasterDataset::new(raster, false);
        ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);
        crate::write_raster_dataset(
            &ds,
            src_path.to_str().unwrap(),
            &crate::RasterWriteOptions { mask: Some(mask.clone()), tile_size: Some(16), ..Default::default() },
        )
        .unwrap();

        let cases: [(&str, TranslateOptions, usize, usize); 6] = [
            ("plain", TranslateOptions::default(), cols, rows),
            ("srcwin", TranslateOptions { src_win: Some((4.0, 3.0, 20.0, 16.0)), ..Default::default() }, 20, 16),
            ("outsize_nearest", TranslateOptions { out_size: Some((Size::Pixels(16), Size::Pixels(12))), ..Default::default() }, 16, 12),
            (
                "outsize_bilinear",
                TranslateOptions {
                    out_size: Some((Size::Pixels(17), Size::Pixels(13))),
                    resampling: Some(Resampling::Bilinear),
                    ..Default::default()
                },
                17,
                13,
            ),
            (
                "outsize_average",
                TranslateOptions {
                    out_size: Some((Size::Pixels(17), Size::Pixels(13))),
                    resampling: Some(Resampling::Average),
                    ..Default::default()
                },
                17,
                13,
            ),
            (
                "scaled_and_retyped",
                TranslateOptions {
                    scale: Some(Scale { src: Some((0.0, 200.0)), dst: Some((0.0, 100.0)) }),
                    output_type: Some(DataType::F32),
                    ..Default::default()
                },
                cols,
                rows,
            ),
        ];

        for (label, opts, ow, oh) in &cases {
            for (driver, ext) in [(crate::formats::RasterDriver::GTiff, "tif"), (crate::formats::RasterDriver::Cog, "cog.tif")] {
                let write_opts = crate::RasterWriteOptions { driver: Some(driver), tile_size: Some(16), ..Default::default() };
                let out_single = dir.path().join(format!("{label}_single.{ext}"));
                let out_multi = dir.path().join(format!("{label}_multi.{ext}"));
                let mut src = crate::open_raster_lazy(src_path.to_str().unwrap()).unwrap();
                write_lazy(&mut src, opts, OverviewSelection::Auto, out_single.to_str().unwrap(), &write_opts, None).unwrap();
                write_lazy(&mut src, opts, OverviewSelection::Auto, out_multi.to_str().unwrap(), &write_opts, Some(5)).unwrap();
                let mut a = crate::open_raster_lazy(out_single.to_str().unwrap()).unwrap();
                let mut b = crate::open_raster_lazy(out_multi.to_str().unwrap()).unwrap();
                assert!(a.has_mask(), "{label} {driver:?}: single missing mask");
                assert!(b.has_mask(), "{label} {driver:?}: multi missing mask");
                let ma = a.read_mask(crate::Window::full(*ow, *oh), None).unwrap().unwrap();
                let mb = b.read_mask(crate::Window::full(*ow, *oh), None).unwrap().unwrap();
                assert_eq!(ma, mb, "{label} {driver:?}: multi-strip mask mismatch");
                assert!(ma.contains(&0) && ma.contains(&255), "{label} {driver:?}: mask lost valid/invalid split");
                if *label == "plain" || *label == "scaled_and_retyped" {
                    assert_eq!(ma, mask, "{label} {driver:?}: exact mask");
                }
            }
        }

        // A partially out-of-bounds window is translated from the part of the raster it covers and marks pixels
        // outside the source extent invalid (0), matching GDAL `gdal_translate`.
        let oob_out = dir.path().join("oob.tif");
        let oob = TranslateOptions { src_win: Some((-4.0, -4.0, 16.0, 16.0)), ..Default::default() };
        let mut src = crate::open_raster_lazy(src_path.to_str().unwrap()).unwrap();
        translate_lazy_to_file(&mut src, &oob, OverviewSelection::Auto, oob_out.to_str().unwrap(), &Default::default()).unwrap();
        let mut out = crate::open_raster_lazy(oob_out.to_str().unwrap()).unwrap();
        assert!(out.has_mask());
        let oob_mask = out.read_mask(crate::Window::full(16, 16), None).unwrap().unwrap();
        for y in 0..16 {
            for x in 0..16 {
                let expected = if x < 4 || y < 4 { 0 } else { mask[(y - 4) * cols + (x - 4)] };
                assert_eq!(oob_mask[y * 16 + x], expected, "oob pixel ({x}, {y})");
            }
        }
        // Past the bottom-right corner, the mask is read from a part starting inside the raster
        // (at column 14 and row 8), not at its origin.
        let corner_out = dir.path().join("corner.tif");
        let corner = TranslateOptions { src_win: Some((20.0, 14.0, 16.0, 16.0)), ..Default::default() };
        translate_lazy_to_file(&mut src, &corner, OverviewSelection::Auto, corner_out.to_str().unwrap(), &Default::default()).unwrap();
        let mut out = crate::open_raster_lazy(corner_out.to_str().unwrap()).unwrap();
        let corner_mask = out.read_mask(crate::Window::full(16, 16), None).unwrap().unwrap();
        for y in 0..16 {
            for x in 0..16 {
                let expected = if x >= 12 || y >= 10 { 0 } else { mask[(y + 14) * cols + x + 20] };
                assert_eq!(corner_mask[y * 16 + x], expected, "corner pixel ({x}, {y})");
            }
        }

        // Translating a masked source to a format that cannot preserve dataset masks fails cleanly.
        let png_out = dir.path().join("refused.png");
        let err = translate_lazy_to_file(
            &mut src,
            &TranslateOptions::default(),
            OverviewSelection::Auto,
            png_out.to_str().unwrap(),
            &Default::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not preserve dataset masks"), "{err}");
        assert!(!png_out.exists());
    }

    /// A 4096 x 2048 Float64 GeoTIFF of `tile`-pixel tiles, `+infinity` before column `boundary`
    /// and `-1` after, and the options of a Cubic COG of 256-pixel tiles.
    fn infinity_source(dir: &std::path::Path, name: &str, boundary: usize, tile: u32) -> (String, crate::RasterWriteOptions) {
        let (cols, rows) = (4096, 2048);
        let values: Vec<f64> = (0..cols * rows).map(|i| if i % cols < boundary { f64::INFINITY } else { -1.0 }).collect();
        let raster = Raster::from_data_native(
            RasterConfig { cols, rows, bands: 1, data_type: DataType::F64, ..Default::default() },
            RasterData::F64(values),
        )
        .unwrap();
        let mut ds = RasterDataset::new(raster, false);
        ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);
        let src = dir.join(name).to_string_lossy().into_owned();
        let tiled = crate::RasterWriteOptions {
            compression: Some("DEFLATE".into()),
            tile_size: Some(tile),
            creation_options: vec![("TILED".into(), "YES".into())],
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, &src, &tiled).unwrap();
        let cog = crate::RasterWriteOptions {
            driver: Some(crate::formats::RasterDriver::Cog),
            compression: Some("DEFLATE".into()),
            creation_options: vec![("BLOCKSIZE".into(), "256".into()), ("RESAMPLING".into(), "CUBIC".into())],
            ..Default::default()
        };
        (src, cog)
    }

    /// The bytes of `src` translated to a COG with `options`.
    fn translated_cog(src: &str, options: &TranslateOptions, cog: &crate::RasterWriteOptions, out: &std::path::Path) -> Vec<u8> {
        let mut lazy = crate::open_raster_lazy(src).unwrap();
        let path = out.to_string_lossy().into_owned();
        translate_lazy_to_file(&mut lazy, options, OverviewSelection::Auto, &path, cog).unwrap();
        std::fs::read(path).unwrap()
    }

    /// A Float64 cubic COG overview across `+infinity` is computed in the source's 512-pixel
    /// blocks, as `terrio convert` and `gdal_translate -of COG` of GDAL 3.13.3 compute it (the
    /// NaN fallback reads neighbours along the block row): translate writes the file convert
    /// writes (the source `inf_f64.tif`: 4096 x 2048, `+inf` before column 1034 and `-1` after).
    #[test]
    fn a_translated_cubic_cog_overview_is_computed_in_the_source_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let (src, cog) = infinity_source(dir.path(), "inf_f64.tif", 1034, 512);
        let converted = dir.path().join("convert.tif").to_string_lossy().into_owned();
        crate::open_raster_lazy(&src).unwrap().write(&converted, &cog).unwrap();
        let translated = translated_cog(&src, &TranslateOptions::default(), &cog, &dir.path().join("translate.tif"));
        let level = |path: &str| {
            let mut r = crate::open_raster_lazy(path).unwrap();
            let (w, h) = r.overviews()[0];
            let window = crate::WindowOptions { bands: vec![], overview: Some(0) };
            r.read_window(crate::Window::full(w, h), &window)
                .unwrap()
                .raster
                .data
                .to_f64_vec()
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>()
        };
        std::fs::write(dir.path().join("translate.tif"), &translated).unwrap();
        let overview = level(dir.path().join("translate.tif").to_str().unwrap());
        assert!(overview == level(&converted), "the translated overview differs from the converted one");
        // GDAL 3.13.3's overview has 6144 NaN pixels, where 128-pixel chunks give 10232.
        assert_eq!(overview.iter().filter(|b| f64::from_bits(**b).is_nan()).count(), 6144);
        assert!(translated == std::fs::read(&converted).unwrap(), "the files differ");
    }

    /// `gdal_translate`'s virtual dataset has 128-pixel blocks, and GDAL's COG driver computes the
    /// overviews in them, when the output is resized or its window does not start on a block of the
    /// source (GDAL 3.13.3, `gdalinfo` of `-of VRT`): translate computes them in 128-pixel chunks
    /// too, as of a source of 128-pixel tiles. The boundaries are where 512-pixel chunks differ
    /// from GDAL's overviews (750 and 512 pixels of the first overview).
    #[test]
    fn a_translated_cog_with_a_resized_or_unaligned_output_keeps_128_pixel_overview_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (2140, TranslateOptions { src_win: Some((100.0, 100.0, 3000.0, 1500.0)), ..Default::default() }),
            (2043, TranslateOptions { out_size: Some((Size::Pixels(2048), Size::Pixels(1024))), ..Default::default() }),
        ];
        for (i, (boundary, options)) in cases.iter().enumerate() {
            let (big, cog) = infinity_source(dir.path(), "tiles512.tif", *boundary, 512);
            let (small, _) = infinity_source(dir.path(), "tiles128.tif", *boundary, 128);
            let out = dir.path().join(format!("out{i}.tif"));
            assert!(
                translated_cog(&big, options, &cog, &out) == translated_cog(&small, options, &cog, &out),
                "case {i}: overviews of a source of 512-pixel tiles are not computed in 128-pixel chunks"
            );
        }
    }

    /// The source block a translation keeps: the source's, for a window starting on a block and an
    /// output of the source's size.
    #[test]
    fn a_translation_keeps_the_source_block_for_aligned_windows_without_resizing() {
        let dir = tempfile::tempdir().unwrap();
        let (src, _) = infinity_source(dir.path(), "tiles512.tif", 1034, 512);
        let lazy = crate::open_raster_lazy(&src).unwrap();
        let block = |o: &TranslateOptions| vrt_source_block(&lazy, o, OverviewSelection::Auto);
        assert_eq!(block(&TranslateOptions::default()), Some((512, 512)));
        assert_eq!(block(&TranslateOptions { src_win: Some((512.0, 1024.0, 3000.0, 1000.0)), ..Default::default() }), Some((512, 512)));
        assert_eq!(block(&TranslateOptions { src_win: Some((100.0, 0.0, 3000.0, 2048.0)), ..Default::default() }), None);
        assert_eq!(block(&TranslateOptions { src_win: Some((0.0, 256.0, 4096.0, 1792.0)), ..Default::default() }), None);
        assert_eq!(block(&TranslateOptions { resolution: Some((20.0, 20.0)), ..Default::default() }), None);
        let same_size = TranslateOptions { out_size: Some((Size::Pixels(4096), Size::Pixels(2048))), ..Default::default() };
        assert_eq!(block(&same_size), None);

        // A source whose base blocks are 512 and whose overviews' are 256 (GDAL's `GDAL_TIFF_OVR_BLOCKSIZE`).
        // `gdal_translate -of VRT` of GDAL 3.13.3 gives a block of 512 for `AUTO`, `AUTO-1`, `AUTO-2` and
        // `NONE` of the whole raster (they select no overview), 256 for `-ovr 0`/`1`, and for `AUTO-1` of a
        // window as narrow as the first overview (it selects that overview: 256 on a block of it, 128 off
        // one), 128 with `-outsize`.
        struct LevelBlocks;
        impl crate::cog::WindowSource for LevelBlocks {
            fn overviews(&self) -> Vec<(usize, usize)> {
                vec![(2048, 1024), (1024, 512), (512, 256)]
            }
            fn block_size(&self) -> Option<(usize, usize)> {
                Some((512, 512))
            }
            fn level_block_size(&self, overview: Option<usize>) -> Option<(usize, usize)> {
                Some(if overview.is_some() { (256, 256) } else { (512, 512) })
            }
            fn read(&mut self, _: usize, _: crate::Window, _: &[usize]) -> Result<RasterData> {
                unreachable!("only the block sizes are read")
            }
        }
        let levels = crate::LazyRaster::from_source(lazy.header(), Box::new(LevelBlocks));
        let with = |o: &TranslateOptions, overview| vrt_source_block(&levels, o, overview);
        let plain = TranslateOptions::default();
        assert_eq!(levels.block_size(), Some((512, 512)));
        for overview in
            [OverviewSelection::Auto, OverviewSelection::AutoOffset(1), OverviewSelection::AutoOffset(2), OverviewSelection::None]
        {
            assert_eq!(with(&plain, overview), Some((512, 512)), "{overview:?}");
        }
        assert_eq!(with(&plain, OverviewSelection::Level(0)), Some((256, 256)));
        assert_eq!(with(&plain, OverviewSelection::Level(1)), Some((256, 256)));
        // A window of the first overview's width selects it for `AUTO-1`; its offsets are those of the level.
        let window = |x, y| TranslateOptions { src_win: Some((x, y, 1024.0, 512.0)), ..Default::default() };
        assert_eq!(with(&window(0.0, 0.0), OverviewSelection::AutoOffset(1)), Some((256, 256)));
        assert_eq!(with(&window(512.0, 512.0), OverviewSelection::AutoOffset(1)), Some((256, 256)));
        assert_eq!(with(&window(256.0, 256.0), OverviewSelection::AutoOffset(1)), None);
        assert_eq!(with(&window(256.0, 256.0), OverviewSelection::Level(0)), None);
        assert_eq!(with(&window(256.0, 256.0), OverviewSelection::Auto), None);
        let wide = TranslateOptions { src_win: Some((0.0, 0.0, 3000.0, 1500.0)), ..Default::default() };
        assert_eq!(with(&wide, OverviewSelection::AutoOffset(1)), Some((512, 512)));
        let resized = TranslateOptions { out_size: Some((Size::Pixels(2048), Size::Pixels(1024))), ..Default::default() };
        assert_eq!(with(&resized, OverviewSelection::AutoOffset(1)), None);

        // Division order matches `plan_lazy` (`x / (w / lw)`): for 4099 -> 2050 and
        // `x = 3071.2507317073173`, `x * 2050.0 / 4099.0 == 1536.0` whereas
        // `x / (4099.0 / 2050.0) == 1536.0000000000002` (not aligned to 512).
        let (w, lw, x) = (4099.0f64, 2050.0f64, 3071.2507317073173f64);
        assert_eq!((x * lw / w) % 512.0, 0.0);
        assert_ne!((x / (w / lw)) % 512.0, 0.0);
    }

    #[test]
    fn translate_keeps_mask_sidecar_when_it_is_a_source_directly_or_via_vrt() {
        use crate::formats::RasterDriver;
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, val: u8| -> String {
            let path = dir.path().join(name).to_str().unwrap().to_string();
            let cfg = crate::raster::RasterConfig { cols: 8, rows: 8, bands: 1, data_type: DataType::U8, ..Default::default() };
            let r = crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![val; 64])).unwrap();
            let opts = crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() };
            crate::write_raster_dataset(&RasterDataset::with_driver(r, RasterDriver::GTiff, false), &path, &opts).unwrap();
            path
        };
        let o = make("o.tif", 3);
        let msk = make("o.tif.msk", 0);
        let vrt_of_msk = dir.path().join("from_msk.vrt");
        std::fs::write(
            &vrt_of_msk,
            "<VRTDataset rasterXSize=\"8\" rasterYSize=\"8\">\
             <VRTRasterBand dataType=\"Byte\" band=\"1\">\
             <SimpleSource><SourceFilename relativeToVRT=\"1\">o.tif.msk</SourceFilename><SourceBand>1</SourceBand></SimpleSource>\
             </VRTRasterBand></VRTDataset>",
        )
        .unwrap();
        let vrt_of_o = dir.path().join("from_o.vrt");
        std::fs::write(
            &vrt_of_o,
            "<VRTDataset rasterXSize=\"8\" rasterYSize=\"8\">\
             <VRTRasterBand dataType=\"Byte\" band=\"1\">\
             <SimpleSource><SourceFilename relativeToVRT=\"1\">o.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource>\
             </VRTRasterBand></VRTDataset>",
        )
        .unwrap();
        for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
            let opts = crate::RasterWriteOptions { driver: Some(driver), ..Default::default() };
            // Direct source o.tif.msk -> o.tif must keep o.tif.msk.
            translate_path_to_file(&msk, &TranslateOptions::default(), OverviewSelection::Auto, &o, &opts).unwrap();
            assert!(std::path::Path::new(&msk).exists(), "{driver:?}: direct source .msk must stay");
            // VRT referencing o.tif.msk -> o.tif must keep o.tif.msk.
            translate_path_to_file(vrt_of_msk.to_str().unwrap(), &TranslateOptions::default(), OverviewSelection::Auto, &o, &opts).unwrap();
            assert!(std::path::Path::new(&msk).exists(), "{driver:?}: VRT source .msk must stay");
        }
        // VRT referencing o.tif (whose implicit sidecar is o.tif.msk) -> o.tif removes the stale .msk.
        translate_path_to_file(
            vrt_of_o.to_str().unwrap(),
            &TranslateOptions::default(),
            OverviewSelection::Auto,
            &o,
            &crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() },
        )
        .unwrap();
        assert!(!std::path::Path::new(&msk).exists(), "stale sidecar of o.tif replaced via VRT is removed");
    }
}
