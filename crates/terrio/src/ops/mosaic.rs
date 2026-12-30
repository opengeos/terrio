// SPDX-FileCopyrightText: Copyright (c) 2007-2016, Even Rouault <even dot rouault at spatialys dot com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     apps/gdalbuildvrt_lib.cpp

//! Mosaics: an equivalent of `gdalbuildvrt` (a [`VrtDataset`] over many rasters) and of
//! `gdal_merge.py` (the same, read into one raster). Sources in different CRSs are reprojected
//! with [`warp`].

use super::vrt::{VrtBand, VrtDataset, VrtSource};
use super::warp::{Nodata, WarpOptions, warp};
use super::{Grid, Resampling};
use crate::crs::SpatialRef;
use crate::raster::RasterData;
use crate::{Error, RasterDataset, Result};
use std::path::Path;

/// How the mosaic's resolution is chosen from the sources' (`gdalbuildvrt -resolution`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ResolutionStrategy {
    /// The average of the sources' resolutions.
    #[default]
    Average,
    /// The finest resolution.
    Highest,
    /// The coarsest resolution.
    Lowest,
    /// A given resolution `(x, y)`, both positive.
    User(f64, f64),
}

impl ResolutionStrategy {
    /// Parses `highest`, `lowest` or `average`.
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "average" => Ok(Self::Average),
            "highest" => Ok(Self::Highest),
            "lowest" => Ok(Self::Lowest),
            other => Err(Error::InvalidArgument(format!("unknown resolution strategy '{other}' (highest, lowest, average)"))),
        }
    }
}

/// Options for [`build_vrt`] and [`mosaic`].
#[derive(Debug, Clone, Default)]
pub struct MosaicOptions {
    /// The output resolution.
    pub resolution: ResolutionStrategy,
    /// The output extent `(min_x, min_y, max_x, max_y)`; the union of the sources' by default.
    pub extent: Option<(f64, f64, f64, f64)>,
    /// Align the extent on multiples of the resolution (`-tap`).
    pub target_aligned_pixels: bool,
    /// Put each source in its own band instead of mosaicking them (`-separate`).
    pub separate: bool,
    /// The source bands to use, from 1 (`-b`). All by default (the first with `separate`).
    pub bands: Vec<usize>,
    /// Source nodata: pixels with this value are not drawn (`-srcnodata`).
    pub src_nodata: Nodata,
    /// The output nodata (`-vrtnodata`). By default, the source nodata.
    pub dst_nodata: Nodata,
    /// Resampling, when sources are resampled or reprojected.
    pub resampling: Resampling,
    /// Reproject into this CRS. By default, the first source's; sources in other CRSs are
    /// reprojected into it.
    pub dst_srs: Option<SpatialRef>,
}

/// A source of a mosaic: its path (as it will be written in a VRT) and its contents.
pub struct MosaicSource<'a> {
    /// The path.
    pub path: String,
    /// The raster.
    pub ds: &'a RasterDataset,
}

/// Builds a virtual mosaic of rasters in the same CRS. Paths are written relative to
/// `vrt_dir` when they are inside it. Unlike GDAL 3.13.3 `gdalbuildvrt`, this rejects
/// mismatched band counts without band selection in ordinary mode, and target extents
/// intersecting no source, rather than warning and skipping inputs or writing an empty VRT.
pub fn build_vrt(sources: &[MosaicSource], o: &MosaicOptions, vrt_dir: Option<&Path>) -> Result<VrtDataset> {
    build_vrt_impl(sources, o, vrt_dir, false).map(|(vrt, _)| vrt)
}

fn build_vrt_impl(
    sources: &[MosaicSource],
    o: &MosaicOptions,
    vrt_dir: Option<&Path>,
    allow_empty: bool,
) -> Result<(VrtDataset, Vec<Vec<usize>>)> {
    let first = sources.first().ok_or_else(|| Error::InvalidArgument("no source rasters".into()))?;
    let srs = first.ds.crs();
    for s in sources {
        if !s.ds.crs().is_unknown() && !srs.is_unknown() && !s.ds.crs().same_as(&srs) {
            return Err(Error::InvalidArgument(format!(
                "'{}' is in another CRS ({}, not {}): reproject it, or write a raster instead of a VRT",
                crate::vsi::redact_diagnostic_location(&s.path),
                s.ds.crs(),
                srs
            )));
        }
        let gt = s.ds.geo_transform();
        if gt[2] != 0.0 || gt[4] != 0.0 || gt[5] >= 0.0 {
            return Err(Error::Unsupported(format!("'{}' is not north-up", crate::vsi::redact_diagnostic_location(&s.path))));
        }
    }
    // Resolution and extent.
    let (mut we, mut ns) = (0.0f64, 0.0f64);
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (i, s) in sources.iter().enumerate() {
        let gt = s.ds.geo_transform();
        let (x0, y0, x1, y1) = Grid::of(&s.ds.raster).bounds();
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
        match o.resolution {
            ResolutionStrategy::Average => {
                let n = (i + 1) as f64;
                we += (gt[1] - we) / n;
                ns += (gt[5] - ns) / n;
            }
            ResolutionStrategy::Highest => {
                if i == 0 {
                    (we, ns) = (gt[1], gt[5]);
                } else {
                    we = we.min(gt[1]);
                    ns = ns.max(gt[5]);
                }
            }
            ResolutionStrategy::Lowest => {
                if i == 0 {
                    (we, ns) = (gt[1], gt[5]);
                } else {
                    we = we.max(gt[1]);
                    ns = ns.min(gt[5]);
                }
            }
            ResolutionStrategy::User(x, y) => {
                if !(x > 0.0 && y > 0.0 && x.is_finite() && y.is_finite()) {
                    return Err(Error::InvalidArgument("user resolution must be finite and positive".into()));
                }
                (we, ns) = (x, -y);
            }
        }
    }
    if let Some(e) = o.extent {
        (min_x, min_y, max_x, max_y) = e;
    }
    if o.target_aligned_pixels {
        min_x = (min_x / we).floor() * we;
        max_x = (max_x / we).ceil() * we;
        min_y = (min_y / -ns).floor() * -ns;
        max_y = (max_y / -ns).ceil() * -ns;
    }
    let width = (0.5 + (max_x - min_x) / we) as usize;
    let height = (0.5 + (max_y - min_y) / -ns) as usize;
    if width == 0 || height == 0 {
        return Err(Error::InvalidArgument("the mosaic would be empty".into()));
    }

    let band_list = |ds: &RasterDataset| -> Vec<usize> {
        if !o.bands.is_empty() {
            o.bands.clone()
        } else if o.separate {
            vec![1]
        } else {
            (1..=ds.raster.bands).collect()
        }
    };
    let nbands = band_list(first.ds).len();
    if !o.separate {
        if nbands == 0 {
            return Err(Error::InvalidArgument("a source has no bands".into()));
        }
        // As in GDAL 3.13's `gdalbuildvrt` (`apps/gdalbuildvrt_lib.cpp`), when `-separate` is
        // false and `-b` is not specified, every source must have the same band count as the
        // first source.
        if o.bands.is_empty() && sources.iter().any(|s| s.ds.raster.bands != nbands) {
            return Err(Error::InvalidArgument("sources have different band counts".into()));
        }
    }
    if sources.iter().any(|s| band_list(s.ds).iter().any(|b| *b == 0 || *b > s.ds.raster.bands)) {
        return Err(Error::InvalidArgument("a source lacks one of the requested bands".into()));
    }
    let src_nodata = |s: &MosaicSource, b: usize, band: usize| match &o.src_nodata {
        Nodata::Auto => s.ds.band_nodata(band),
        Nodata::None => None,
        Nodata::Values(v) => v.get(b).or(v.last()).copied(),
        Nodata::PerBand(v) => v.get(b).or(v.last()).copied().flatten(),
    };
    let vrt_nodata = |b: usize, source_nodata: Option<f64>| match &o.dst_nodata {
        Nodata::Auto => source_nodata,
        Nodata::None => None,
        Nodata::Values(v) => v.get(b).or(v.last()).copied(),
        Nodata::PerBand(v) => v.get(b).or(v.last()).copied().flatten(),
    };
    let mut bands: Vec<VrtBand> = Vec::new();
    let mut source_indices: Vec<Vec<usize>> = if o.separate { Vec::new() } else { vec![Vec::new(); nbands] };
    if !o.separate {
        for b in 0..nbands {
            let src_band = band_list(first.ds)[b];
            let nd = src_nodata(first, b, src_band);
            let (scale, offset) = shared_scale(sources, &o.bands, b);
            let description = first
                .ds
                .band_metadata
                .get(src_band - 1)
                .and_then(|m| m.description.as_deref())
                .filter(|d| !d.is_empty())
                .map(str::to_string);
            bands.push(VrtBand {
                data_type: first.ds.raster.data_type,
                nodata: vrt_nodata(b, nd),
                description,
                color_interp: Some(first.ds.band_color_interp(src_band).into()),
                scale,
                offset,
                sources: Vec::new(),
            });
        }
    }
    for (i, s) in sources.iter().enumerate() {
        let Some((src_rect, dst_rect)) = src_dst_window(s.ds, we, ns, (min_x, min_y, max_x, max_y)) else { continue };
        let (path, relative) = source_path(&s.path, vrt_dir);
        for (k, &b) in band_list(s.ds).iter().enumerate() {
            if b == 0 || b > s.ds.raster.bands {
                return Err(Error::InvalidArgument(format!("'{}' has no band {b}", crate::vsi::redact_diagnostic_location(&s.path))));
            }
            let target = if o.separate { bands.len() } else { k };
            let nd = src_nodata(s, target, b);
            let src = VrtSource {
                filename: path.clone(),
                relative_to_vrt: relative,
                band: b,
                src_rect,
                dst_rect,
                complex: nd.is_some(),
                nodata: nd,
                scale: None,
                lut: None,
                resampling: o.resampling,
                properties: Some((s.ds.raster.cols, s.ds.raster.rows, s.ds.raster.data_type)),
            };
            if o.separate {
                let description =
                    s.ds.band_metadata.get(b - 1).and_then(|m| m.description.as_deref()).filter(|d| !d.is_empty()).map(str::to_string);
                bands.push(VrtBand {
                    data_type: s.ds.raster.data_type,
                    nodata: vrt_nodata(target, nd),
                    description,
                    color_interp: Some(s.ds.band_color_interp(b).into()),
                    scale: s.ds.band_metadata.get(b - 1).and_then(|m| m.scale),
                    offset: s.ds.band_metadata.get(b - 1).and_then(|m| m.offset),
                    sources: vec![src],
                });
                source_indices.push(vec![i]);
            } else {
                bands[target].sources.push(src);
                source_indices[target].push(i);
            }
        }
    }
    // Both `separate: true` (no bands pushed) and `separate: false` (pre-allocated bands with
    // no overlapping sources) fail consistently when no source intersects the target extent.
    if !allow_empty && bands.iter().all(|b| b.sources.is_empty()) {
        return Err(Error::InvalidArgument("no source rasters intersect the target extent".into()));
    }
    let srs = (!srs.is_unknown()).then_some(srs).or_else(|| o.dst_srs.clone().filter(|s| !s.is_unknown()));
    Ok((VrtDataset { width, height, geo_transform: Some([min_x, we, 0.0, max_y, 0.0, ns]), srs, bands }, source_indices))
}

/// A band's scale and offset.
type BandScale = (Option<f64>, Option<f64>);

/// The scale and offset of band `b` of a mosaic, when its sources agree on them. When they don't,
/// a warning: the values are copied as they are stored, and mean different things (GDAL 3.13.3's
/// `gdal raster mosaic` refuses those sources, and `gdalbuildvrt` leaves them out).
fn shared_scale(sources: &[MosaicSource], bands: &[usize], b: usize) -> BandScale {
    let of = |s: &MosaicSource| {
        let band = bands.get(b).copied().unwrap_or(b + 1);
        s.ds.band_metadata.get(band.wrapping_sub(1)).map_or((None, None), |m| (m.scale, m.offset))
    };
    let known = |(scale, offset): BandScale| (scale.unwrap_or(1.0), offset.unwrap_or(0.0));
    let Some((first, others)) = sources.split_first() else { return (None, None) };
    let scale = of(first);
    if others.iter().all(|s| known(of(s)) == known(scale)) {
        return scale;
    }
    crate::warnings::warn(format!("the sources have different scales or offsets in band {}: the mosaic keeps none", b + 1));
    (None, None)
}

fn band_scales(vrt: &VrtDataset) -> Vec<BandScale> {
    vrt.bands.iter().map(|b| (b.scale, b.offset)).collect()
}

fn set_scales(ds: &mut RasterDataset, scales: &[BandScale]) {
    if scales.iter().all(|s| *s == (None, None)) {
        return;
    }
    if ds.band_metadata.len() < scales.len() {
        ds.band_metadata.resize_with(scales.len(), Default::default);
    }
    for (m, &(scale, offset)) in ds.band_metadata.iter_mut().zip(scales) {
        (m.scale, m.offset) = (scale, offset);
    }
}

fn set_descriptions(ds: &mut RasterDataset, vrt: &VrtDataset) {
    if vrt.bands.iter().all(|b| b.description.is_none()) {
        return;
    }
    if ds.band_metadata.len() < vrt.bands.len() {
        ds.band_metadata.resize_with(vrt.bands.len(), Default::default);
    }
    for (m, b) in ds.band_metadata.iter_mut().zip(&vrt.bands) {
        m.description.clone_from(&b.description);
    }
}

/// Where a source falls in the mosaic, after `gdalbuildvrt`'s `GetSrcDstWin()` but without its
/// cropping to the extent: its whole window, and the output pixels it covers, which can run past
/// the mosaic's edges (a read clips them). Cropping the window to the extent would leave a
/// resampling kernel at the mosaic's edges without the source's pixels past them.
fn src_dst_window(ds: &RasterDataset, we: f64, ns: f64, ext: (f64, f64, f64, f64)) -> Option<([f64; 4], [f64; 4])> {
    let gt = ds.geo_transform();
    let (w, h) = (ds.raster.cols as f64, ds.raster.rows as f64);
    let (min_x, min_y, max_x, max_y) = ext;
    if gt[0] + w * gt[1] <= min_x || gt[0] >= max_x || gt[3] + h * gt[5] >= max_y || gt[3] <= min_y {
        return None;
    }
    let (rx, ry) = (gt[1] / we, gt[5] / ns);
    let dst_rect = [(gt[0] - min_x) / we, (max_y - gt[3]) / -ns, w * rx, h * ry];
    (dst_rect[2] > 0.0 && dst_rect[3] > 0.0).then_some(([0.0, 0.0, w, h], dst_rect))
}

/// The parts of a source's name. An unquoted Zarr name is the whole store when there is one of that
/// name, as its driver reads it. Only for sources the caller named, never those a document names: it
/// looks at local files.
fn source_parts(path: &str) -> Option<(&str, &str, &str)> {
    if let Some((prefix, rest)) = path.split_at_checked(5)
        && prefix.eq_ignore_ascii_case("ZARR:")
        && matches!(crate::vfs::Location::parse(rest), crate::vfs::Location::Local(p) if crate::vfs::is_existing_zarr_store(&p))
    {
        return Some((prefix, rest, ""));
    }
    super::vrt::subdataset_parts(path).ok().flatten()
}

/// The path to write in a VRT, relative to the VRT's directory when inside it.
pub(crate) fn source_path(path: &str, vrt_dir: Option<&Path>) -> (String, bool) {
    let Some(dir) = vrt_dir else { return (absolute(path), false) };
    if let Some((prefix, file, suffix)) = source_parts(path) {
        let (file, relative) = source_path(file, vrt_dir);
        return (super::vrt::format_subdataset(prefix, &file, suffix), relative);
    }
    let abs = absolute(path);
    let dir_abs = absolute(&dir.to_string_lossy());
    match Path::new(&abs).strip_prefix(&dir_abs) {
        Ok(rel) if !dir_abs.is_empty() => (rel.to_string_lossy().replace('\\', "/"), true),
        _ => (abs, false),
    }
}

fn absolute(path: &str) -> String {
    // The file is what is somewhere, not the name of a subdataset of it.
    if let Some((prefix, file, suffix)) = source_parts(path) {
        return super::vrt::format_subdataset(prefix, &absolute(file), suffix);
    }
    // A URL or a `/vsi` path is no path of the working directory, and would lose a slash of its `//`.
    #[cfg(not(target_family = "wasm"))]
    if !super::vrt::is_non_local_reference(path)
        && let Ok(p) = std::path::absolute(if path.is_empty() { "." } else { path })
    {
        return p.to_string_lossy().into_owned();
    }
    path.to_string()
}

fn select_source_bands(ds: &RasterDataset, bands: &[usize]) -> Result<RasterDataset> {
    if bands.iter().any(|&b| b == 0 || b > ds.raster.bands) {
        return Err(Error::InvalidArgument("a source lacks one of the requested bands".into()));
    }
    let n = ds.raster.cols * ds.raster.rows;
    let data = crate::pixel::map_data!(&ds.raster.data, v => {
        let mut out = Vec::with_capacity(n * bands.len());
        for &b in bands {
            out.extend_from_slice(&v[(b - 1) * n..b * n]);
        }
        out
    });
    let mut selected = ds.clone();
    selected.raster.bands = bands.len();
    selected.raster.data = data;
    let profile = ds.profile().derive_for_band_subset(bands);
    if profile.band_nodata.is_empty() && ds.has_nodata {
        selected.has_nodata = true;
        selected.raster.nodata = ds.raster.nodata;
    } else {
        selected.has_nodata = profile.band_nodata.first().copied().flatten().is_some();
        selected.raster.nodata = profile.band_nodata.first().copied().flatten().unwrap_or(-9999.0);
    }
    profile.apply_to(&mut selected);
    Ok(selected)
}

/// Mosaics rasters into one, as `gdal_merge.py` (or `gdalbuildvrt` followed by
/// `gdal_translate`) does. When a source's CRS differs from the output's, all sources are
/// reprojected with [`warp`] instead. Without an explicit band selection, non-separate inputs
/// must have equal band counts. Unlike GDAL 3.13.3 `gdalbuildvrt`, which warns and skips a
/// mismatched input, this operation returns an error rather than silently omitting a source.
pub fn mosaic(sources: &[MosaicSource], o: &MosaicOptions) -> Result<RasterDataset> {
    let first = sources.first().ok_or_else(|| Error::InvalidArgument("no source rasters".into()))?;
    let dst = o.dst_srs.clone().unwrap_or_else(|| first.ds.crs());
    if reprojected(sources, o) {
        if o.separate {
            return Err(Error::Unsupported("--separate with sources in different CRSs is not supported".into()));
        }
        let wo = WarpOptions {
            dst_srs: Some(dst),
            resolution: match o.resolution {
                ResolutionStrategy::User(x, y) => Some((x, y)),
                _ => None,
            },
            extent: o.extent,
            target_aligned_pixels: o.target_aligned_pixels,
            resampling: o.resampling,
            src_nodata: o.src_nodata.clone(),
            dst_nodata: o.dst_nodata.clone(),
            ..Default::default()
        };
        let selected: Vec<RasterDataset> = if o.bands.is_empty() {
            Vec::new()
        } else {
            sources.iter().map(|s| select_source_bands(s.ds, &o.bands)).collect::<Result<_>>()?
        };
        let refs: Vec<&RasterDataset> =
            if selected.is_empty() { sources.iter().map(|s| s.ds).collect() } else { selected.iter().collect() };
        let mut out = warp(&refs, &wo)?;
        super::warp::drop_items(&mut out);
        let scales: Vec<_> = (0..out.band_count()).map(|b| shared_scale(sources, &o.bands, b)).collect();
        set_scales(&mut out, &scales);
        return Ok(out);
    }
    let (vrt, source_indices) = build_vrt_impl(sources, o, None, false)?;
    // Read from the datasets already in memory rather than reopening the files.
    vrt_from_memory(&vrt, &source_indices, sources)
}

/// Calc aligns every input to its requested window, including inputs wholly outside it.
/// Such inputs must retain the VRT's normal nodata/zero fill instead of failing as an empty mosaic.
pub(super) fn mosaic_allow_empty(sources: &[MosaicSource], o: &MosaicOptions) -> Result<RasterDataset> {
    let (vrt, source_indices) = build_vrt_impl(sources, o, None, true)?;
    vrt_from_memory(&vrt, &source_indices, sources)
}

/// Whether the sources are reprojected: some are in another CRS than the output's.
fn reprojected(sources: &[MosaicSource], o: &MosaicOptions) -> bool {
    let Some(first) = sources.first() else { return false };
    let dst = o.dst_srs.clone().unwrap_or_else(|| first.ds.crs());
    sources.iter().any(|s| {
        let c = s.ds.crs();
        !c.is_unknown() && !dst.is_unknown() && !c.same_as(&dst)
    })
}

/// Whether [`mosaic_to_path`] to `path` leaves a file already there as it was when it fails: the
/// output is new or empty, or is written beside the file and renamed over it. It is not for a file
/// with other hard links, or that the new file could not copy the owner or group of, or in a folder
/// that refuses new files: those are written in place, and a failure empties them.
pub fn output_survives_a_failed_mosaic(path: &str) -> bool {
    crate::drivers::gtiff_update::existing_file_survives_a_failed_write(path)
}

/// Mosaics rasters as [`mosaic`] does and writes the mosaic to `path`. When no source is
/// reprojected, the sources are read by windows and a GeoTIFF output written a strip of rows at a
/// time, neither the sources nor the output held whole: sources copied pixel for pixel (same
/// resolution, whole-pixel offsets) by the rows each strip covers, and resampled ones by the
/// source rows each strip uses, each pixel computed as the whole mosaic computes it. Strips are
/// sized by the output, so a source reduced by a factor `r` is read about `r * r` times as many
/// values per strip as the strip holds. Resampled sources are streamed only when they are all
/// GeoTIFFs or HDF4 datasets, whose windows are slices of the whole read; another source (a VRT that resamples
/// computes each window on its own) makes them all read whole. Otherwise (when `path` is one of the
/// sources, or for a resampled mosaic whose output a failed strip write would empty; see
/// [`output_survives_a_failed_mosaic`]) the sources are read whole.
///
/// ```no_run
/// use terrio::ops::mosaic::{MosaicOptions, mosaic_to_path};
///
/// let tiles = ["n39w105.tif".to_string(), "n39w106.tif".to_string()];
/// mosaic_to_path(&tiles, &MosaicOptions::default(), "mosaic.tif", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn mosaic_to_path(paths: &[String], o: &MosaicOptions, path: &str, options: &crate::RasterWriteOptions) -> Result<()> {
    let mut lazy = paths.iter().map(|p| crate::open_raster_lazy(p)).collect::<Result<Vec<_>>>()?;
    let mut options = options.clone();
    for l in &lazy {
        l.keep_source_mask(&mut options, path);
    }
    let options = &options;
    let headers: Vec<RasterDataset> = lazy.iter().map(|l| l.header()).collect();
    let sources: Vec<MosaicSource> = paths.iter().zip(&headers).map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
    let whole = reprojected(&sources, o) || super::strips::overwrites(path, paths);
    let plan = if whole { None } else { copy_plan(&sources, o)? };
    // A strip reads each resampled source by windows, which must be slices of its whole read. An
    // output a failed strip write would empty (hard-linked, ...) is computed whole first instead.
    if plan.is_none() && !whole && lazy.iter().all(|l| l.windows_are_whole_slices()) && output_survives_a_failed_mosaic(path) {
        // Resampled sources: each strip computed as the whole mosaic computes it.
        let (vrt, source_indices) = build_vrt_impl(&sources, o, None, false)?;
        // Smaller ones, whose memory is used again, where that decodes little twice.
        let strip_rows = if lazy.iter().all(|l| l.keeps_blocks()) { super::strips::small_strip_rows } else { super::strips::strip_rows };
        let rows = strip_rows(vrt.width, vrt.bands.len(), vrt.bands[0].data_type.size_bytes(), None);
        return resampled_in_strips_impl(&vrt, &source_indices, &sources, &mut lazy, path, options, rows);
    }
    let Some((vrt, copies)) = plan else {
        drop(lazy);
        let full = paths.iter().map(|p| crate::open_raster(p)).collect::<Result<Vec<_>>>()?;
        let sources: Vec<MosaicSource> = paths.iter().zip(&full).map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
        return crate::write_raster_dataset(&mosaic(&sources, o)?, path, options);
    };
    let rows = super::strips::strip_rows(vrt.width, vrt.bands.len(), vrt.bands[0].data_type.size_bytes(), None);
    copy_in_strips(&vrt, &copies, &mut lazy, path, options, rows)
}

/// Constructs a [`super::vrt::SourceRead`] for `src` from `ds`, shared by the strip and whole
/// mosaic paths so both compute identical coordinates and resampling parameters.
fn source_read<'a>(
    ds: &RasterDataset,
    src: &VrtSource,
    values: super::BandView<'a>,
    valid: Option<&'a [bool]>,
    row0: usize,
) -> super::vrt::SourceRead<'a> {
    super::vrt::SourceRead {
        values,
        valid,
        width: ds.raster.cols,
        height: ds.raster.rows,
        row0,
        col0: 0,
        stride: ds.raster.cols,
        src_type: ds.raster.data_type,
        src_rect: src.src_rect,
        dst_rect: src.dst_rect,
        resampling: src.resampling,
        working_float: src.complex,
        invalid_value: None,
        within_rects: true,
    }
}

/// [`resampled_in_strips_impl`], of sources that all have different names, found by them.
#[cfg(test)]
fn resampled_in_strips(
    vrt: &VrtDataset,
    sources: &[MosaicSource],
    lazy: &mut [crate::LazyRaster],
    path: &str,
    options: &crate::RasterWriteOptions,
    rows: usize,
) -> Result<()> {
    let index = |src: &VrtSource| sources.iter().position(|s| absolute(&s.path) == src.filename).unwrap_or(usize::MAX);
    let source_indices: Vec<Vec<usize>> = vrt.bands.iter().map(|band| band.sources.iter().map(index).collect()).collect();
    resampled_in_strips_impl(vrt, &source_indices, sources, lazy, path, options, rows)
}

/// Writes a mosaic of resampled sources in strips of `rows` rows, each pixel computed as
/// [`vrt_from_memory`] computes it for the whole mosaic ([`SourceRead::read_rows`]), whatever the
/// strips: each source band is read by the rows a strip needs ([`SourceRead::source_rows`]),
/// not whole. (A VRT read by windows instead computes each window as GDAL does, which can round a
/// fractional source edge onto a different row than the whole read.)
///
/// [`SourceRead::read_rows`]: super::vrt::SourceRead::read_rows
/// [`SourceRead::source_rows`]: super::vrt::SourceRead::source_rows
fn resampled_in_strips_impl(
    vrt: &VrtDataset,
    source_indices: &[Vec<usize>],
    sources: &[MosaicSource],
    lazy: &mut [crate::LazyRaster],
    path: &str,
    options: &crate::RasterWriteOptions,
    rows: usize,
) -> Result<()> {
    let (w, h, nbands) = (vrt.width, vrt.height, vrt.bands.len());
    let data_type = vrt.bands[0].data_type;
    let grid = Grid { width: w, height: h, geo_transform: vrt.geo_transform.unwrap_or([0.0, 1.0, 0.0, 0.0, 0.0, -1.0]) };
    let mut header = super::raster_header(grid, data_type, nbands, vrt.bands[0].nodata, &vrt.srs.clone().unwrap_or_default())?;
    header.band_nodata = vrt.bands.iter().map(|band| band.nodata).collect();
    set_scales(&mut header, &band_scales(vrt));
    set_descriptions(&mut header, vrt);
    // Each band's sources, in drawing order: the band, the source's index and its VRT source.
    let mut draws = Vec::new();
    for (b, band) in vrt.bands.iter().enumerate() {
        for (j, src) in band.sources.iter().enumerate() {
            draws.push((b, source_of(source_indices, sources, b, j)?, src));
        }
    }
    let mut out = super::strips::StripWriter::create(&header, path, options)?;
    let span = |i: usize| (i * rows, ((i + 1) * rows).min(h));
    let write_res = super::strips::pipelined(
        h.div_ceil(rows),
        // The source rows each draw uses for the strip, sharing identical source/band/row-range
        // reads across repeated draws within the strip.
        |i| {
            let (y0, y1) = span(i);
            let mut unique: Vec<RasterDataset> = Vec::new();
            let mut seen: std::collections::HashMap<(usize, usize, usize, usize), usize> = std::collections::HashMap::new();
            let mut strip_draws = Vec::new();
            for (d, (_, k, src)) in draws.iter().enumerate() {
                let Some(needed) = source_read(sources[*k].ds, src, super::BandView::F64(&[]), None, 0).source_rows(w, h, y0..y1) else {
                    continue;
                };
                let key = (*k, src.band, needed.start, needed.len());
                let idx = if let Some(&existing) = seen.get(&key) {
                    existing
                } else {
                    let window = crate::Window::new(0, needed.start, sources[*k].ds.raster.cols, needed.len());
                    let read = crate::WindowOptions { bands: vec![src.band], ..Default::default() };
                    let ds = lazy[*k].read_window(window, &read)?;
                    let idx = unique.len();
                    unique.push(ds);
                    seen.insert(key, idx);
                    idx
                };
                strip_draws.push((d, needed.start, idx));
            }
            Ok((unique, strip_draws))
        },
        |i, (unique, strip_draws)| {
            let (y0, y1) = span(i);
            let n = w * (y1 - y0);
            let mut data = RasterData::new_filled(data_type, n * nbands, 0.0);
            for (b, band) in vrt.bands.iter().enumerate() {
                crate::pixel::with_data!(&mut data, v => {
                    let fill = super::convert_value(band.nodata.unwrap_or(0.0), data_type);
                    v[b * n..(b + 1) * n].iter_mut().for_each(|x| *x = fill as _);
                });
            }
            // In the sources' order: later ones on top.
            for (d, row0, idx) in &strip_draws {
                let (b, k, src) = draws[*d];
                let ds = &unique[*idx];
                let values = super::BandView::of(&ds.raster, 0);
                let valid: Option<Vec<bool>> = src.nodata.map(|nd| values.valid(nd));
                let read = source_read(sources[k].ds, src, values, valid.as_deref(), *row0);
                crate::pixel::with_data!(&mut data, v => {
                    read.read_rows(w, h, y0..y1, &mut v[b * n..(b + 1) * n], |x| super::convert_value(x, data_type) as _)?;
                });
            }
            out.write(data, y1 - y0)
        },
    );
    // On an error `out` is dropped: a staged temporary file is removed and the old file stays; a file written in place is removed.
    write_res?;
    out.finish()
}

/// Writes a mosaic whose sources are all copied pixel for pixel, in strips of `rows` rows.
fn copy_in_strips(
    vrt: &VrtDataset,
    copies: &[Copy],
    lazy: &mut [crate::LazyRaster],
    path: &str,
    options: &crate::RasterWriteOptions,
    rows: usize,
) -> Result<()> {
    let (w, h, nbands) = (vrt.width, vrt.height, vrt.bands.len());
    let data_type = vrt.bands[0].data_type;
    let grid = Grid { width: w, height: h, geo_transform: vrt.geo_transform.unwrap_or([0.0, 1.0, 0.0, 0.0, 0.0, -1.0]) };
    let mut header = super::raster_header(grid, data_type, nbands, vrt.bands[0].nodata, &vrt.srs.clone().unwrap_or_default())?;
    header.band_nodata = vrt.bands.iter().map(|band| band.nodata).collect();
    set_scales(&mut header, &band_scales(vrt));
    set_descriptions(&mut header, vrt);
    let mut out = super::strips::StripWriter::create(&header, path, options)?;
    let span = |i: usize| (i * rows, ((i + 1) * rows).min(h));
    super::strips::pipelined(
        h.div_ceil(rows),
        // Each copy's rows in the strip, read from its source.
        |i| {
            let (y0, y1) = span(i);
            let mut reads = Vec::new();
            for (k, c) in copies.iter().enumerate() {
                let (r0, r1) = (c.copy.dst_rows.start.max(y0), c.copy.dst_rows.end.min(y1));
                if r0 >= r1 {
                    continue;
                }
                let window = crate::Window::new(c.copy.src.0, c.copy.src.1 + r0 - c.copy.dst_rows.start, c.copy.cols, r1 - r0);
                let read = crate::WindowOptions { bands: vec![c.band], ..Default::default() };
                reads.push((k, r0, lazy[c.source].read_window(window, &read)?));
            }
            Ok(reads)
        },
        |i, reads| {
            let (y0, y1) = span(i);
            let n = w * (y1 - y0);
            let mut data = RasterData::new_filled(data_type, n * nbands, 0.0);
            for (b, band) in vrt.bands.iter().enumerate() {
                crate::pixel::with_data!(&mut data, v => {
                    let fill = super::convert_value(band.nodata.unwrap_or(0.0), data_type);
                    v[b * n..(b + 1) * n].iter_mut().for_each(|x| *x = fill as _);
                });
            }
            // In the sources' order: later ones on top.
            for (k, r0, ds) in &reads {
                let c = &copies[*k];
                let values = super::BandView::of(&ds.raster, 0);
                let cols = c.copy.cols;
                crate::pixel::with_data!(&mut data, v => {
                    let band = &mut v[c.out_band * n..(c.out_band + 1) * n];
                    let rows = &mut band[(r0 - y0) * w..(r0 - y0 + ds.raster.rows) * w];
                    crate::par::chunks_mut_coarse(rows, w, |r, line| {
                        for (x, o) in line[c.copy.dst_x..c.copy.dst_x + cols].iter_mut().enumerate() {
                            let value = values.get(r * cols + x);
                            if c.nodata.is_none_or(|nd| !super::is_nodata(value, nd)) {
                                *o = super::convert_value(value, data_type) as _;
                            }
                        }
                    });
                });
            }
            out.write(data, y1 - y0)
        },
    )?;
    out.finish()
}

/// A source band copied into a band of the mosaic.
struct Copy {
    /// The source, by index.
    source: usize,
    /// Its band, from 1.
    band: usize,
    /// The mosaic's band, from 0.
    out_band: usize,
    /// Its pixels with this value are not copied.
    nodata: Option<f64>,
    copy: super::vrt::PlainCopy,
}

/// Which of `sources` the `j`th source of the VRT's band `b` is.
fn source_of(source_indices: &[Vec<usize>], sources: &[MosaicSource], b: usize, j: usize) -> Result<usize> {
    let source = source_indices.get(b).and_then(|band| band.get(j)).copied().filter(|&k| k < sources.len());
    source.ok_or_else(|| Error::InvalidData(format!("unknown source {j} of band {b}")))
}

/// The mosaic's VRT, and the copies that fill it in drawing order; `None` when a source is
/// resampled.
fn copy_plan(sources: &[MosaicSource], o: &MosaicOptions) -> Result<Option<(VrtDataset, Vec<Copy>)>> {
    let (vrt, source_indices) = build_vrt_impl(sources, o, None, false)?;
    let mut copies = Vec::new();
    for (b, band) in vrt.bands.iter().enumerate() {
        for (j, src) in band.sources.iter().enumerate() {
            let source = source_of(&source_indices, sources, b, j)?;
            let ds = sources[source].ds;
            let read = super::vrt::SourceRead {
                values: super::BandView::F64(&[]),
                valid: None,
                width: ds.raster.cols,
                height: ds.raster.rows,
                row0: 0,
                col0: 0,
                stride: ds.raster.cols,
                src_type: ds.raster.data_type,
                src_rect: src.src_rect,
                dst_rect: src.dst_rect,
                resampling: src.resampling,
                working_float: src.complex,
                invalid_value: None,
                within_rects: true,
            };
            match read.plain_copy(vrt.width, vrt.height) {
                Ok(Some(copy)) => copies.push(Copy { source, band: src.band, out_band: b, nodata: src.nodata, copy }),
                Ok(None) => {}
                Err(()) => return Ok(None),
            }
        }
    }
    Ok(Some((vrt, copies)))
}

/// Reads a VRT whose sources are already open.
fn vrt_from_memory(vrt: &VrtDataset, source_indices: &[Vec<usize>], sources: &[MosaicSource]) -> Result<RasterDataset> {
    let n = vrt.width * vrt.height;
    // The output in its type, the values converted as they are stored.
    let data_type = vrt.bands[0].data_type;
    let mut out = RasterData::new_filled(data_type, n * vrt.bands.len(), 0.0);
    for (b, band) in vrt.bands.iter().enumerate() {
        crate::pixel::with_data!(&mut out, v => {
            let fill = super::convert_value(band.nodata.unwrap_or(0.0), data_type);
            v[b * n..(b + 1) * n].iter_mut().for_each(|x| *x = fill as _);
        });
        for (j, src) in band.sources.iter().enumerate() {
            let ds = sources[source_of(source_indices, sources, b, j)?].ds;
            let values = super::BandView::of(&ds.raster, src.band - 1);
            let valid: Option<Vec<bool>> = src.nodata.map(|nd| values.valid(nd));
            let read = source_read(ds, src, values, valid.as_deref(), 0);
            crate::pixel::with_data!(&mut out, v => {
                read.read(vrt.width, vrt.height, &mut v[b * n..(b + 1) * n], |x| super::convert_value(x, data_type) as _)?;
            });
        }
    }
    let grid = Grid { width: vrt.width, height: vrt.height, geo_transform: vrt.geo_transform.unwrap_or([0.0, 1.0, 0.0, 0.0, 0.0, -1.0]) };
    let mut ds = super::build_raster_data(grid, out, vrt.bands.len(), vrt.bands[0].nodata, &vrt.srs.clone().unwrap_or_default())?;
    ds.band_nodata = vrt.bands.iter().map(|band| band.nodata).collect();
    set_scales(&mut ds, &band_scales(vrt));
    set_descriptions(&mut ds, vrt);
    Ok(ds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::{DataType, Raster, RasterConfig};

    fn tile(x0: f64, y1: f64, value: f64) -> RasterDataset {
        let cfg = RasterConfig {
            cols: 4,
            rows: 4,
            bands: 1,
            x_min: x0,
            y_min: y1 - 4.0,
            cell_size: 1.0,
            cell_size_y: Some(1.0),
            nodata: -1.0,
            data_type: DataType::I16,
            crs: crate::raster::CrsInfo::from_epsg(32610),
            metadata: vec![],
        };
        let mut data = vec![value; 16];
        data[0] = -1.0;
        RasterDataset::new(Raster::from_data(cfg, data).unwrap(), true)
    }

    /// The file in the name of a subdataset is what a VRT finds from where it is.
    #[test]
    fn source_paths_of_subdatasets_are_those_of_their_files() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        for (prefix, suffix) in [("NETCDF:", ":v"), ("HDF5:", "://g/v"), ("HDF4_SDS:UNKNOWN:", ":0"), ("ZARR:", ":/v"), ("GPKG:", ":tiles")]
        {
            let named = |file: &str| crate::ops::vrt::format_subdataset(prefix, file, suffix);
            let inside = source_path(&named(&at("a.nc")), Some(dir.path()));
            assert_eq!(inside, (named("a.nc"), true));
            let outside = source_path(&named(&at("a.nc")), Some(&dir.path().join("vrts")));
            assert_eq!(outside, (named(&at("a.nc")), false));
            assert_eq!(source_path(&named("https://example.com/a.nc"), Some(dir.path())), (named("https://example.com/a.nc"), false));
        }
        // Unquoted Zarr names keep their array selector outside the quotes.
        let remote_zarr = "ZARR:https://host/a.zarr:/v";
        let expected_remote = r#"ZARR:"https://host/a.zarr":/v"#.to_string();
        assert_eq!(source_path(remote_zarr, None), (expected_remote.clone(), false));
        assert_eq!(source_path(remote_zarr, Some(dir.path())), (expected_remote, false));
        let local_zarr = format!("ZARR:{}:/v", at("a.zarr"));
        assert_eq!(source_path(&local_zarr, Some(dir.path())), (r#"ZARR:"a.zarr":/v"#.to_string(), true));
        assert_eq!(source_path(&local_zarr, Some(&dir.path().join("vrts"))), (format!(r#"ZARR:"{}":/v"#, at("a.zarr")), false));
        // Unquoted HDF5 dataset names preserve colons inside the dataset path.
        let hdf5_colon = format!("HDF5:{}:/group/ds:1", at("a.h5"));
        assert_eq!(source_path(&hdf5_colon, None), (format!(r#"HDF5:"{}":/group/ds:1"#, at("a.h5")), false));
        assert_eq!(source_path(&hdf5_colon, Some(dir.path())), (r#"HDF5:"a.h5":/group/ds:1"#.to_string(), true));
        for file in ["https://host/a.h5", "/vsicurl/https://host/a.h5"] {
            let named = source_path(&format!("HDF5:{file}://group/ds:1"), None);
            assert_eq!(named, (format!(r#"HDF5:"{file}"://group/ds:1"#), false));
        }
        for (name, parts) in [
            ("HDF5:a.h5://group/ds:1", ("HDF5:", "a.h5", "://group/ds:1")),
            ("HDF5:a.h5://group/ds:/v", ("HDF5:", "a.h5", "://group/ds:/v")),
            // A store in a folder whose name ends with a colon, by its name alone.
            ("ZARR:run:/a.zarr", ("ZARR:", "run:/a.zarr", "")),
            ("ZARR:a.zarr:/v", ("ZARR:", "a.zarr", ":/v")),
        ] {
            assert_eq!(crate::ops::vrt::subdataset_parts(name).unwrap(), Some(parts), "{name}");
            // The HDF5 reader finds the same file and dataset.
            #[cfg(feature = "netcdf-hdf5")]
            if parts.0 == "HDF5:" {
                let read = crate::drivers::hdf5::parse_subdataset(name).unwrap();
                assert_eq!((read.0.as_str(), read.1.as_str()), (parts.1, &parts.2[1..]), "{name}");
            }
        }
        // A store that is there keeps its whole name, whatever it is called.
        #[cfg(all(unix, feature = "zarr"))]
        {
            let store = dir.path().join("run:").join("cube");
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(store.join(".zgroup"), r#"{"zarr_format":2}"#).unwrap();
            let name = format!("ZARR:{}", store.display());
            assert_eq!(source_path(&name, Some(dir.path())), (r#"ZARR:"run:/cube""#.to_string(), true));
            assert_eq!(source_path(&name, None), (format!(r#"ZARR:"{}""#, store.display()), false));
        }
        // A table with a colon keeps its file in quotes.
        let table = r#"GPKG:"/data/a.gpkg":tiles:2026"#;
        assert!(source_path(table, None).0.ends_with(r#"a.gpkg":tiles:2026"#));
        let hdf5_double_slash = format!("HDF5:{}://group/ds:1", at("a.h5"));
        assert_eq!(source_path(&hdf5_double_slash, None), (format!(r#"HDF5:"{}"://group/ds:1"#, at("a.h5")), false));
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn vrt_mosaic_of_gpkg_subdataset_reopens_and_reads_tiles() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RasterConfig {
            cols: 4,
            rows: 4,
            bands: 1,
            x_min: 0.0,
            y_min: 0.0,
            cell_size: 1.0,
            cell_size_y: Some(1.0),
            nodata: 0.0,
            data_type: DataType::U8,
            crs: crate::raster::CrsInfo::from_epsg(32610),
            metadata: vec![],
        };
        let values: Vec<f64> = (1..=16).map(|v| (v * 10) as f64).collect();
        let src_ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), false);
        let gpkg_path = dir.path().join("a.gpkg");
        std::fs::write(&gpkg_path, crate::drivers::gpkg::to_bytes(&src_ds.raster, None, "tiles", None).unwrap()).unwrap();
        let subdataset = format!("GPKG:{}:tiles", gpkg_path.display());
        let expected = crate::open_raster(&subdataset).unwrap();
        // As GDAL, with the path in quotes too.
        let quoted = crate::open_raster(&format!("GPKG:\"{}\":tiles", gpkg_path.display())).unwrap();
        assert_eq!(quoted.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
        let sources = [MosaicSource { path: subdataset, ds: &expected }];
        let sub = dir.path().join("vrts");
        std::fs::create_dir(&sub).unwrap();
        for vrt_path in [dir.path().join("same.vrt"), sub.join("other.vrt")] {
            let vrt = build_vrt(&sources, &MosaicOptions::default(), vrt_path.parent()).unwrap();
            std::fs::write(&vrt_path, vrt.to_xml()).unwrap();
            let reopened = crate::open_raster(vrt_path.to_str().unwrap()).unwrap();
            assert_eq!(reopened.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{}", vrt_path.display());
        }
    }

    #[test]
    fn mosaic_keeps_distinct_in_memory_sources_with_equivalent_subdataset_names() {
        let (a, b) = (tile(0.0, 4.0, 1.0), tile(4.0, 4.0, 2.0));
        let srcs = [MosaicSource { path: "NETCDF:a.nc:v".into(), ds: &a }, MosaicSource { path: r#"NETCDF:"a.nc":v"#.into(), ds: &b }];
        let merged = mosaic(&srcs, &MosaicOptions::default()).unwrap();
        let v = merged.raster.data.to_f64_vec();
        assert_eq!(&v[..8], &[-1.0, 1.0, 1.0, 1.0, -1.0, 2.0, 2.0, 2.0]);

        let (c, d) = (tile(0.0, 4.0, 3.0), tile(0.0, 4.0, 4.0));
        let sep_srcs = [MosaicSource { path: "NETCDF:a.nc:v".into(), ds: &c }, MosaicSource { path: r#"NETCDF:"a.nc":v"#.into(), ds: &d }];
        let separate = mosaic(&sep_srcs, &MosaicOptions { separate: true, ..Default::default() }).unwrap();
        assert_eq!(separate.band_count(), 2);
        let sv = separate.raster.data.to_f64_vec();
        assert_eq!(sv[1], 3.0);
        assert_eq!(sv[17], 4.0);
    }

    #[test]
    fn mosaics_adjacent_tiles() {
        let (a, b) = (tile(0.0, 4.0, 1.0), tile(4.0, 4.0, 2.0));
        let srcs = [MosaicSource { path: "a.tif".into(), ds: &a }, MosaicSource { path: "b.tif".into(), ds: &b }];
        let out = mosaic(&srcs, &MosaicOptions::default()).unwrap();
        assert_eq!((out.raster.cols, out.raster.rows), (8, 4));
        let v = out.raster.data.to_f64_vec();
        assert_eq!(&v[..8], &[-1.0, 1.0, 1.0, 1.0, -1.0, 2.0, 2.0, 2.0]);
        assert_eq!(out.nodata(), Some(-1.0));
        let vrt = build_vrt(&srcs, &MosaicOptions::default(), None).unwrap();
        assert_eq!(vrt.bands[0].color_interp.as_deref(), Some("Gray"));
        assert_eq!(vrt.bands[0].sources[1].dst_rect, [4.0, 0.0, 4.0, 4.0]);
        assert!(vrt.bands[0].sources[0].complex);
    }

    #[test]
    fn overlapping_tiles_later_wins_except_nodata() {
        let (a, b) = (tile(0.0, 4.0, 1.0), tile(2.0, 4.0, 2.0));
        let srcs = [MosaicSource { path: "a.tif".into(), ds: &a }, MosaicSource { path: "b.tif".into(), ds: &b }];
        let out = mosaic(&srcs, &MosaicOptions::default()).unwrap();
        assert_eq!(out.raster.cols, 6);
        // b's nodata pixel at (2, 0) lets a's value show through.
        assert_eq!(&out.raster.data.to_f64_vec()[..6], &[-1.0, 1.0, 1.0, 2.0, 2.0, 2.0]);
    }

    #[test]
    fn selected_and_separate_bands_keep_source_nodata_and_output_mapping() {
        let make = |values, nodata| {
            let mut ds = super::super::build_raster(
                Grid { width: 2, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
                values,
                DataType::I16,
                None,
                &Default::default(),
                |v, _| v,
            )
            .unwrap();
            ds.band_nodata = vec![None, Some(nodata)];
            ds
        };
        let a = make(vec![vec![1., 2.], vec![41., 42.]], -101.);
        let b = make(vec![vec![3., 4.], vec![-202., 84.]], -202.);
        let sources = [MosaicSource { path: "a.tif".into(), ds: &a }, MosaicSource { path: "b.tif".into(), ds: &b }];
        let selected = MosaicOptions { bands: vec![2, 1, 2], ..Default::default() };
        let vrt = build_vrt(&sources, &selected, None).unwrap();
        let nodata = vec![Some(-101.), None, Some(-101.)];
        assert_eq!(vrt.bands.iter().map(|band| band.nodata).collect::<Vec<_>>(), nodata);
        assert_eq!(vrt.bands.iter().map(|band| band.sources[1].nodata).collect::<Vec<_>>(), vec![Some(-202.), None, Some(-202.)]);
        let out = mosaic(&sources, &selected).unwrap();
        assert_eq!(out.raster.data.to_f64_vec(), vec![41., 84., 3., 4., 41., 84.]);
        assert_eq!(out.band_nodata, nodata);
        let mut without_nodata = a.clone();
        without_nodata.band_nodata = vec![None, None];
        let first_without_nodata =
            [MosaicSource { path: "a.tif".into(), ds: &without_nodata }, MosaicSource { path: "b.tif".into(), ds: &b }];
        let vrt = build_vrt(&first_without_nodata, &selected, None).unwrap();
        assert!(vrt.bands.iter().all(|band| band.nodata.is_none()));

        let separate = MosaicOptions { separate: true, ..selected.clone() };
        let vrt = build_vrt(&sources, &separate, None).unwrap();
        assert_eq!(
            vrt.bands.iter().map(|band| band.nodata).collect::<Vec<_>>(),
            vec![Some(-101.), None, Some(-101.), Some(-202.), None, Some(-202.)]
        );
        // GDAL indexes explicit nodata by the flattened output band, including -separate.
        for (src_nodata, expected) in [
            (Nodata::Values(vec![9., 8.]), vec![Some(9.), Some(8.), Some(8.), Some(8.), Some(8.), Some(8.)]),
            (Nodata::PerBand(vec![Some(9.), None]), vec![Some(9.), None, None, None, None, None]),
        ] {
            let vrt = build_vrt(&sources, &MosaicOptions { src_nodata, ..separate.clone() }, None).unwrap();
            assert_eq!(vrt.bands.iter().map(|band| band.nodata).collect::<Vec<_>>(), expected);
            assert_eq!(vrt.bands.iter().map(|band| band.sources[0].nodata).collect::<Vec<_>>(), expected);
        }

        let dir = tempfile::tempdir().unwrap();
        let paths = [dir.path().join("a.tif"), dir.path().join("b.tif")].map(|p| p.to_string_lossy().into_owned());
        for (ds, path) in [(&a, &paths[0]), (&b, &paths[1])] {
            crate::write_raster_dataset(ds, path, &Default::default()).unwrap();
        }
        let path = dir.path().join("mosaic.tif");
        mosaic_to_path(&paths, &selected, path.to_str().unwrap(), &Default::default()).unwrap();
        let streamed = crate::open_raster(path.to_str().unwrap()).unwrap();
        assert_eq!(streamed.raster.data.to_f64_vec(), out.raster.data.to_f64_vec());
        assert_eq!((1..=3).map(|b| streamed.band_nodata(b)).collect::<Vec<_>>(), nodata);
    }

    /// Overlapping tiles, offset in both directions, copied a few rows at a time, are the
    /// mosaic read whole.
    #[test]
    fn strips_give_the_whole_mosaic() {
        let dir = tempfile::tempdir().unwrap();
        let shifted = |x0: f64, y1: f64, k: f64| {
            let mut t = tile(x0, y1, 0.0);
            let v: Vec<f64> = (0..16).map(|i| if i % 5 == 0 { -1.0 } else { k * 100.0 + i as f64 }).collect();
            (0..16).for_each(|i| t.raster.set(0, i / 4, i % 4, v[i as usize]).unwrap());
            t
        };
        let tiles = [shifted(0.0, 4.0, 1.0), shifted(2.0, 6.0, 2.0), shifted(5.0, 3.0, 3.0)];
        let paths: Vec<String> = (0..3).map(|i| dir.path().join(format!("t{i}.tif")).to_str().unwrap().to_string()).collect();
        for (t, p) in tiles.iter().zip(&paths) {
            crate::write_raster_dataset(t, p, &Default::default()).unwrap();
        }
        let srcs: Vec<MosaicSource> = paths.iter().zip(&tiles).map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
        for o in [MosaicOptions::default(), MosaicOptions { separate: true, ..Default::default() }] {
            let whole = mosaic(&srcs, &o).unwrap();
            let (vrt, copies) = copy_plan(&srcs, &o).unwrap().expect("copied pixel for pixel");
            for rows in [1, 2, 3, 100] {
                let out = dir.path().join("out.tif");
                let mut lazy: Vec<crate::LazyRaster> = paths.iter().map(|p| crate::open_raster_lazy(p).unwrap()).collect();
                copy_in_strips(&vrt, &copies, &mut lazy, out.to_str().unwrap(), &Default::default(), rows).unwrap();
                let back = crate::open_raster(out.to_str().unwrap()).unwrap();
                assert_eq!(back.raster.data.to_f64_vec(), whole.raster.data.to_f64_vec(), "separate {} rows {rows}", o.separate);
                assert_eq!((back.geo_transform(), back.nodata()), (whole.geo_transform(), whole.nodata()));
            }
            mosaic_to_path(&paths, &o, dir.path().join("all.tif").to_str().unwrap(), &Default::default()).unwrap();
        }
        // Resampled sources are read whole.
        let o = MosaicOptions { resolution: ResolutionStrategy::User(0.5, 0.5), ..Default::default() };
        assert!(copy_plan(&srcs, &o).unwrap().is_none());
        let out = dir.path().join("resampled.tif");
        mosaic_to_path(&paths, &o, out.to_str().unwrap(), &Default::default()).unwrap();
        assert_eq!(
            crate::open_raster(out.to_str().unwrap()).unwrap().raster.data.to_f64_vec(),
            mosaic(&srcs, &o).unwrap().raster.data.to_f64_vec()
        );
    }

    /// Writes rasters, returning their paths.
    fn written(dir: &Path, tiles: &[RasterDataset]) -> Vec<String> {
        let paths: Vec<String> = (0..tiles.len()).map(|i| dir.join(format!("r{i}.tif")).to_str().unwrap().to_string()).collect();
        for (t, p) in tiles.iter().zip(&paths) {
            crate::write_raster_dataset(t, p, &Default::default()).unwrap();
        }
        paths
    }

    /// The bits of a raster's values, to compare them exactly (NaN included).
    fn bits(ds: &RasterDataset) -> Vec<u64> {
        ds.raster.data.to_f64_vec().iter().map(|v| v.to_bits()).collect()
    }

    /// Sources of different resolutions at fractional offsets, resampled by any method, are
    /// written a strip at a time with the values, georeferencing and nodata of the whole mosaic,
    /// whatever the strip height.
    #[test]
    fn resampled_strips_give_the_whole_mosaic() {
        let dir = tempfile::tempdir().unwrap();
        let mut coarse = tile(1.0, 7.0, 0.0);
        coarse.raster.cell_size_x = 2.0;
        coarse.raster.cell_size_y = 2.0;
        coarse.raster.y_min = 7.0 - 8.0;
        (0..16).for_each(|i| coarse.raster.set(0, i / 4, i % 4, if i % 6 == 0 { -1.0 } else { 50.0 + i as f64 }).unwrap());
        // A fine tile off the coarse one's grid by a fractional pixel.
        let mut fine = tile(0.3, 4.45, 7.0);
        (0..16).for_each(|i| fine.raster.set(0, i / 4, i % 4, if i == 5 { -1.0 } else { 7.0 + (i * 13 % 11) as f64 }).unwrap());
        let tiles = [coarse, fine];
        let paths = written(dir.path(), &tiles);
        let srcs: Vec<MosaicSource> = paths.iter().zip(&tiles).map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
        for resolution in [ResolutionStrategy::Highest, ResolutionStrategy::User(0.7, 0.7), ResolutionStrategy::User(1.3, 1.7)] {
            for resampling in [
                Resampling::Nearest,
                Resampling::Bilinear,
                Resampling::Cubic,
                Resampling::Lanczos,
                Resampling::Average,
                Resampling::Mode,
                Resampling::Sum,
            ] {
                for separate in [false, resampling == Resampling::Bilinear] {
                    let o = MosaicOptions { resolution, resampling, separate, ..Default::default() };
                    assert!(copy_plan(&srcs, &o).unwrap().is_none());
                    let whole = mosaic(&srcs, &o).unwrap();
                    let vrt = build_vrt(&srcs, &o, None).unwrap();
                    for rows in [1, 3, 7, whole.raster.rows] {
                        let out = dir.path().join("out.tif");
                        let mut lazy: Vec<crate::LazyRaster> = paths.iter().map(|p| crate::open_raster_lazy(p).unwrap()).collect();
                        resampled_in_strips(&vrt, &srcs, &mut lazy, out.to_str().unwrap(), &Default::default(), rows).unwrap();
                        let back = crate::open_raster(out.to_str().unwrap()).unwrap();
                        assert_eq!(bits(&back), bits(&whole), "{resolution:?} {resampling:?} separate {separate} rows {rows}");
                        assert_eq!(
                            (back.geo_transform(), back.nodata(), back.raster.bands),
                            (whole.geo_transform(), whole.nodata(), whole.raster.bands)
                        );
                    }
                    let out = dir.path().join("all.tif");
                    mosaic_to_path(&paths, &o, out.to_str().unwrap(), &Default::default()).unwrap();
                    assert_eq!(bits(&crate::open_raster(out.to_str().unwrap()).unwrap()), bits(&whole));
                }
            }
        }
    }

    /// GDAL's averaging works in chunks of about 1024 x 1024 source pixels, whose validity decides
    /// how each of their pixels is averaged: strips that cut chunks still give the whole mosaic.
    #[test]
    fn averaged_strips_follow_the_whole_reads_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (2300, 700);
        let cfg = RasterConfig {
            cols,
            rows,
            bands: 1,
            x_min: 0.15,
            y_min: 0.0,
            cell_size: 1.0,
            cell_size_y: Some(1.0),
            nodata: -9999.0,
            data_type: DataType::F32,
            ..Default::default()
        };
        let v: Vec<f32> = (0..cols * rows)
            .map(|i| {
                let (x, y) = (i % cols, i / cols);
                if (x > 1500 && y > 400 && (x + y) % 7 == 0) || (x < 40 && y < 30) {
                    -9999.0
                } else {
                    ((x * 31 + y * 17) % 1000) as f32 * 0.01
                }
            })
            .collect();
        let big = RasterDataset::new(Raster::from_data_native(cfg, RasterData::F32(v)).unwrap(), true);
        let tiles = [big];
        let paths = written(dir.path(), &tiles);
        let srcs: Vec<MosaicSource> = paths.iter().zip(&tiles).map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
        for (resolution, resampling) in [
            (ResolutionStrategy::User(2.3, 2.3), Resampling::Average),
            (ResolutionStrategy::User(1.6, 3.1), Resampling::Average),
            (ResolutionStrategy::User(1.6, 3.1), Resampling::Bilinear),
        ] {
            let o = MosaicOptions { resolution, resampling, ..Default::default() };
            let whole = mosaic(&srcs, &o).unwrap();
            let vrt = build_vrt(&srcs, &o, None).unwrap();
            for strip in [5, 37] {
                let out = dir.path().join("out.tif");
                let mut lazy: Vec<crate::LazyRaster> = paths.iter().map(|p| crate::open_raster_lazy(p).unwrap()).collect();
                resampled_in_strips(&vrt, &srcs, &mut lazy, out.to_str().unwrap(), &Default::default(), strip).unwrap();
                let back = crate::open_raster(out.to_str().unwrap()).unwrap();
                assert_eq!(bits(&back), bits(&whole), "{resolution:?} {resampling:?} rows {strip}");
            }
        }
    }

    /// HDF4 grids whose pixels aren't the mosaic's are resampled, whatever the strips they are streamed
    /// in, to the whole mosaic's values.
    #[cfg(feature = "hdf4")]
    #[test]
    fn hdf4_grids_are_resampled_in_strips() {
        let grids = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hdf4/grids.hdf");
        let paths = ["yx", "merged a"].map(|field| format!("HDF4_EOS:EOS_GRID:\"{}\":\"MOD Grid\":\"{field}\"", grids.display()));
        let full: Vec<RasterDataset> = paths.iter().map(|p| crate::open_raster(p).unwrap()).collect();
        let (x, y) = (full[0].geo_transform()[1], -full[0].geo_transform()[5]);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.tif").to_str().unwrap().to_string();
        for order in [[0, 1], [1, 0]] {
            let srcs: Vec<MosaicSource> = order.iter().map(|&i| MosaicSource { path: paths[i].clone(), ds: &full[i] }).collect();
            let paths: Vec<String> = order.iter().map(|&i| paths[i].clone()).collect();
            for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Average] {
                let o = MosaicOptions { resampling, resolution: ResolutionStrategy::User(x * 0.7, y * 1.3), ..Default::default() };
                assert!(copy_plan(&srcs, &o).unwrap().is_none(), "neither has the mosaic's pixel size");
                let whole = mosaic(&srcs, &o).unwrap();
                mosaic_to_path(&paths, &o, &out, &Default::default()).unwrap();
                assert_eq!(bits(&crate::open_raster(&out).unwrap()), bits(&whole), "{order:?} {resampling:?}");
                let vrt = build_vrt(&srcs, &o, None).unwrap();
                for strip in [1, 3, 7] {
                    let mut lazy: Vec<_> = paths.iter().map(|p| crate::open_raster_lazy(p).unwrap()).collect();
                    resampled_in_strips(&vrt, &srcs, &mut lazy, &out, &Default::default(), strip).unwrap();
                    assert_eq!(bits(&crate::open_raster(&out).unwrap()), bits(&whole), "{order:?} {resampling:?} rows {strip}");
                }
            }
        }
    }

    /// A VRT source that downsamples its own raster is read whole: a window of it pads its read by a
    /// fixed margin, which a strong reduction exceeds, so strips of it would lose kernel taps.
    #[test]
    fn downsampling_vrt_sources_give_the_whole_mosaic() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RasterConfig {
            cols: 1,
            rows: 40,
            bands: 1,
            x_min: 0.0,
            y_min: 0.0,
            cell_size: 1.0,
            data_type: DataType::F32,
            ..Default::default()
        };
        let mut v = vec![0f32; 40];
        v[6] = 100.0;
        let leaf = RasterDataset::new(Raster::from_data_native(cfg, RasterData::F32(v)).unwrap(), true);
        let leaf_tif = written(dir.path(), &[leaf]).remove(0);
        let vrt_path = dir.path().join("down.vrt").to_str().unwrap().to_string();
        let source = VrtSource {
            filename: leaf_tif.clone(),
            relative_to_vrt: false,
            band: 1,
            src_rect: [0.0, 0.0, 1.0, 40.0],
            dst_rect: [0.0, 0.0, 1.0, 4.0],
            complex: false,
            nodata: None,
            scale: None,
            lut: None,
            resampling: Resampling::Bilinear,
            properties: Some((1, 40, DataType::F32)),
        };
        let band = VrtBand {
            data_type: DataType::F32,
            nodata: None,
            description: None,
            color_interp: None,
            scale: None,
            offset: None,
            sources: vec![source],
        };
        VrtDataset { width: 1, height: 4, geo_transform: Some([0.0, 1.0, 0.0, 4.0, 0.0, -1.0]), srs: None, bands: vec![band] }
            .write(&vrt_path)
            .unwrap();
        let full = crate::open_raster(&vrt_path).unwrap();
        let srcs = [MosaicSource { path: vrt_path.clone(), ds: &full }];
        let o = MosaicOptions { resolution: ResolutionStrategy::User(0.5, 1.0), ..Default::default() };
        let whole = mosaic(&srcs, &o).unwrap();
        // Row 1's bilinear kernel reaches source row 6, ten source rows per VRT row.
        assert!(whole.raster.data.to_f64_vec()[2..4].iter().all(|&x| x > 0.0), "{:?}", whole.raster.data.to_f64_vec());
        // Strips of one row would read the VRT by windows and lose that tap: it is read whole.
        assert!(!crate::open_raster_lazy(&vrt_path).unwrap().windows_are_whole_slices());
        let out = dir.path().join("out.tif");
        mosaic_to_path(std::slice::from_ref(&vrt_path), &o, out.to_str().unwrap(), &Default::default()).unwrap();
        assert_eq!(bits(&crate::open_raster(out.to_str().unwrap()).unwrap()), bits(&whole));
        // A GeoTIFF source is still streamed.
        assert!(crate::open_raster_lazy(&leaf_tif).unwrap().windows_are_whole_slices());
    }

    #[test]
    fn remote_sources_keep_their_names() {
        let (a, b) = (tile(0.0, 4.0, 1.0), tile(4.0, 4.0, 2.0));
        for prefix in ["http://host/a", "https://host/a//b", "/vsicurl/https://host/a", "s3://bucket/a", "/vsizip//dir/a.zip"] {
            let names = [format!("{prefix}/1.tif"), format!("{prefix}/2.tif?x=1&y=2")];
            let sources = [MosaicSource { path: names[0].clone(), ds: &a }, MosaicSource { path: names[1].clone(), ds: &b }];
            for dir in [None, Some(Path::new(".")), Some(Path::new("/elsewhere"))] {
                let vrt = build_vrt(&sources, &MosaicOptions::default(), dir).unwrap();
                let written: Vec<_> = vrt.bands[0].sources.iter().map(|s| (s.filename.clone(), s.relative_to_vrt)).collect();
                assert_eq!(written, [(names[0].clone(), false), (names[1].clone(), false)], "{dir:?}");
            }
            assert_eq!(mosaic(&sources, &MosaicOptions::default()).unwrap().raster.cols, 8);
        }
    }

    #[test]
    fn separate_stacks_bands() {
        let (a, b) = (tile(0.0, 4.0, 1.0), tile(0.0, 4.0, 2.0));
        let srcs = [MosaicSource { path: "a.tif".into(), ds: &a }, MosaicSource { path: "b.tif".into(), ds: &b }];
        let out = mosaic(&srcs, &MosaicOptions { separate: true, ..Default::default() }).unwrap();
        assert_eq!(out.raster.bands, 2);
        assert_eq!(out.raster.data.to_f64_vec()[16 + 5], 2.0);
    }

    #[test]
    fn rejects_mismatched_band_counts_disjoint_separate_extent_and_bad_resolution() {
        let a = tile(0.0, 4.0, 1.0);
        let grid = Grid { width: 4, height: 4, geo_transform: [0.0, 1.0, 0.0, 4.0, 0.0, -1.0] };
        let b = super::super::build_raster(grid, vec![vec![1.0; 16], vec![2.0; 16]], DataType::F32, None, &SpatialRef::default(), |x, _| x)
            .unwrap();
        let srcs = [MosaicSource { path: "a.tif".into(), ds: &a }, MosaicSource { path: "b.tif".into(), ds: &b }];
        assert!(mosaic(&srcs, &MosaicOptions::default()).is_err());

        let single = [MosaicSource { path: "a.tif".into(), ds: &a }];
        for separate in [false, true] {
            assert!(
                mosaic(&single, &MosaicOptions { separate, extent: Some((100.0, 100.0, 110.0, 110.0)), ..Default::default() }).is_err()
            );
        }
        assert!(
            build_vrt(
                &[MosaicSource { path: "b.tif".into(), ds: &b }, MosaicSource { path: "a.tif".into(), ds: &a }],
                &MosaicOptions { separate: true, bands: vec![2], extent: Some((0.0, 0.0, 4.0, 4.0)), ..Default::default() },
                None,
            )
            .is_err()
        );
        assert!(mosaic(&single, &MosaicOptions { resolution: ResolutionStrategy::User(0.0, 1.0), ..Default::default() }).is_err());
    }

    /// A mosaic onto its source's pixels a quarter pixel east resamples the source by its method:
    /// `bilinear` and `average` give the ramp a quarter pixel on, and `nearest` the nearest pixels,
    /// copied a strip at a time. The mosaic, the mosaic written and the VRT written agree.
    #[test]
    fn a_grid_a_fraction_of_a_pixel_off_is_resampled() {
        let dir = tempfile::tempdir().unwrap();
        // 8 x 4 pixels of 1 m, a ramp in x: 0, 10, ..., 70.
        let grid = Grid { width: 8, height: 4, geo_transform: [0.0, 1.0, 0.0, 4.0, 0.0, -1.0] };
        let ramp = (0..32).map(|i| f64::from(i % 8) * 10.0).collect();
        let ds = super::super::build_raster(grid, vec![ramp], DataType::F32, None, &SpatialRef::default(), |x, _| x).unwrap();
        let path = dir.path().join("a.tif").to_string_lossy().into_owned();
        crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
        let sources = [MosaicSource { path: path.clone(), ds: &ds }];
        let shifted: Vec<f64> = (0..7).map(|c| f64::from(c) * 10.0 + 2.5).collect();
        for (resampling, row) in [
            (Resampling::Nearest, (0..7).map(|c| f64::from(c) * 10.0).collect()),
            (Resampling::Bilinear, shifted.clone()),
            (Resampling::Average, shifted),
        ] {
            let o = MosaicOptions { extent: Some((0.25, 0.0, 7.25, 4.0)), resampling, ..Default::default() };
            let rows = row.repeat(4);
            assert_eq!(mosaic(&sources, &o).unwrap().raster.data.to_f64_vec(), rows, "{resampling:?}");
            assert_eq!(copy_plan(&sources, &o).unwrap().is_some(), resampling == Resampling::Nearest, "{resampling:?}");
            let [written, vrt] = ["m.tif", "m.vrt"].map(|name| dir.path().join(name).to_string_lossy().into_owned());
            mosaic_to_path(std::slice::from_ref(&path), &o, &written, &Default::default()).unwrap();
            build_vrt(&sources, &o, Some(dir.path())).unwrap().write(&vrt).unwrap();
            for name in [&written, &vrt] {
                assert_eq!(crate::open_raster(name).unwrap().raster.data.to_f64_vec(), rows, "{resampling:?} {name}");
            }
        }
    }

    /// A mosaic whose extent cuts through a source keeps the source's pixels past the extent
    /// within reach of a resampling kernel at its edges. Onto 0.5 m pixels from x = 2 to 6 of the
    /// 1 m ramp `0, 10, ..., 70`, `bilinear` and `cubic` give the row `warp` gives onto the same
    /// grid, `17.5, 22.5, ..., 52.5`, within 1e-4: in the mosaic, the mosaic written a strip at a
    /// time, and the VRT written, read whole and by windows of one pixel. The VRT places the whole
    /// source from x = -4 output pixels.
    #[test]
    fn a_kernel_at_an_edge_of_the_extent_reads_the_source_past_it() {
        let dir = tempfile::tempdir().unwrap();
        let grid = Grid { width: 8, height: 4, geo_transform: [0.0, 1.0, 0.0, 4.0, 0.0, -1.0] };
        let ramp = (0..32).map(|i| f64::from(i % 8) * 10.0).collect();
        let ds = super::super::build_raster(grid, vec![ramp], DataType::F32, None, &SpatialRef::default(), |x, _| x).unwrap();
        let path = dir.path().join("a.tif").to_string_lossy().into_owned();
        crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
        let sources = [MosaicSource { path: path.clone(), ds: &ds }];
        let row: Vec<f64> = (0..8).map(|c| 17.5 + 5.0 * f64::from(c)).collect();
        let near =
            |got: &[f64], expected: &[f64]| got.len() == expected.len() && got.iter().zip(expected).all(|(a, b)| (a - b).abs() <= 1e-4);
        for resampling in [Resampling::Bilinear, Resampling::Cubic] {
            let (extent, resolution) = ((2.0, 0.0, 6.0, 4.0), (0.5, 0.5));
            let warped =
                warp(&[&ds], &WarpOptions { extent: Some(extent), resolution: Some(resolution), resampling, ..Default::default() })
                    .unwrap()
                    .raster
                    .data
                    .to_f64_vec();
            assert!(near(&warped, &row.repeat(8)), "{resampling:?} warp: {warped:?}");
            let o =
                MosaicOptions { extent: Some(extent), resolution: ResolutionStrategy::User(0.5, 0.5), resampling, ..Default::default() };
            let built = build_vrt(&sources, &o, Some(dir.path())).unwrap();
            let [written, vrt] = ["m.tif", "m.vrt"].map(|name| dir.path().join(name).to_string_lossy().into_owned());
            mosaic_to_path(std::slice::from_ref(&path), &o, &written, &Default::default()).unwrap();
            built.write(&vrt).unwrap();
            assert_eq!(VrtDataset::from_xml(&std::fs::read_to_string(&vrt).unwrap()).unwrap().bands, built.bands);
            let mut lazy = crate::open_raster_lazy(&vrt).unwrap();
            let by_pixel: Vec<f64> = (0..64)
                .map(|i| lazy.read_window(crate::Window::new(i % 8, i / 8, 1, 1), &Default::default()).unwrap().raster.data.to_f64_vec()[0])
                .collect();
            for (how, got) in [
                ("mosaic", mosaic(&sources, &o).unwrap().raster.data.to_f64_vec()),
                ("written", crate::open_raster(&written).unwrap().raster.data.to_f64_vec()),
                ("VRT", crate::open_raster(&vrt).unwrap().raster.data.to_f64_vec()),
                ("VRT by windows", by_pixel),
            ] {
                assert!(near(&got, &warped), "{resampling:?} {how}: {got:?}");
            }
            let source = &built.bands[0].sources[0];
            assert_eq!((source.src_rect, source.dst_rect), ([0.0, 0.0, 8.0, 4.0], [-4.0, 0.0, 16.0, 8.0]));
        }
    }

    /// Resampled strips handle multi-band sources (band > 1), deduplicate identical repeated-band
    /// reads within a strip, and preserve an existing output GeoTIFF if a source read fails.
    #[test]
    fn resampled_strips_support_multiband_repeated_bands_and_preserve_existing_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let grid = Grid { width: 8, height: 8, geo_transform: [0.0, 1.0, 0.0, 8.0, 0.0, -1.0] };
        let b1: Vec<f64> = (0..64).map(f64::from).collect();
        let b2: Vec<f64> = (0..64).map(|i| 100.0 + f64::from(i)).collect();
        let b3: Vec<f64> = (0..64).map(|i| 200.0 + f64::from(i)).collect();
        let ds = super::super::build_raster(grid, vec![b1, b2, b3], DataType::F32, None, &SpatialRef::default(), |x, _| x).unwrap();
        let src_path = dir.path().join("multi.tif").to_string_lossy().into_owned();
        crate::write_raster_dataset(&ds, &src_path, &Default::default()).unwrap();

        // Multi-band with repeated band 3 and band 2 resampled by bilinear onto 2 m pixels.
        let o = MosaicOptions {
            bands: vec![3, 2, 3],
            resolution: ResolutionStrategy::User(2.0, 2.0),
            resampling: Resampling::Bilinear,
            ..Default::default()
        };
        let sources = [MosaicSource { path: src_path.clone(), ds: &ds }];
        let expected = mosaic(&sources, &o).unwrap().raster.data.to_f64_vec();
        let out_path = dir.path().join("out.tif").to_string_lossy().into_owned();
        let vrt = build_vrt(&sources, &o, None).unwrap();
        let mut lazy = vec![crate::open_raster_lazy(&src_path).unwrap()];
        resampled_in_strips(&vrt, &sources, &mut lazy, &out_path, &Default::default(), 2).unwrap();
        let written = crate::open_raster(&out_path).unwrap().raster.data.to_f64_vec();
        assert_eq!(written, expected);

        // Replacing an existing output preserves its restrictive permissions on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            resampled_in_strips(&vrt, &sources, &mut lazy, &out_path, &Default::default(), 2).unwrap();
            let mode = std::fs::metadata(&out_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "staged replacement must preserve destination permissions");
        }

        // A link to an output stays one, and the file it names, in another folder, is replaced, whatever
        // its name, with the sidecar of the link, here an old one, removed.
        #[cfg(unix)]
        let linked = {
            let real = dir.path().join("real");
            std::fs::create_dir(&real).unwrap();
            let (file, link) = (real.join("out.bin"), dir.path().join("link.tif"));
            std::fs::copy(&src_path, &file).unwrap();
            std::fs::hard_link(&file, real.join("other")).unwrap();
            let sidecar = dir.path().join("link.tif.aux.xml");
            std::fs::write(&sidecar, "<PAMDataset/>").unwrap();
            std::os::unix::fs::symlink(&file, &link).unwrap();
            resampled_in_strips(&vrt, &sources, &mut lazy, link.to_str().unwrap(), &Default::default(), 2).unwrap();
            assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
            assert_eq!(std::fs::read(&file).unwrap(), std::fs::read(&out_path).unwrap());
            assert!(!sidecar.exists());
            // With overviews, the output is written whole.
            std::fs::hard_link(&file, real.join("another")).unwrap();
            let overviews = crate::RasterWriteOptions { overviews: vec![2], ..Default::default() };
            resampled_in_strips(&vrt, &sources, &mut lazy, link.to_str().unwrap(), &overviews, 2).unwrap();
            assert_eq!(crate::open_raster(file.to_str().unwrap()).unwrap().raster.data.to_f64_vec(), expected);
            // A file with other links is written in place, as every strip writer does: they follow it.
            assert_eq!(std::fs::read(real.join("another")).unwrap(), std::fs::read(&file).unwrap());
            // Without them, a failed write below leaves the file as it was.
            std::fs::remove_file(real.join("other")).unwrap();
            std::fs::remove_file(real.join("another")).unwrap();
            resampled_in_strips(&vrt, &sources, &mut lazy, link.to_str().unwrap(), &Default::default(), 2).unwrap();
            Some((real, link.to_string_lossy().into_owned()))
        };
        #[cfg(not(unix))]
        let linked: Option<(std::path::PathBuf, String)> = None;

        // Trigger a deterministic source read failure after StripWriter::create and verify the
        // existing output GeoTIFF on disk is preserved unchanged with no leftover staged files.
        let existing_bytes = std::fs::read(&out_path).unwrap();
        let mut failing_vrt = vrt.clone();
        failing_vrt.bands[0].sources[0].band = 99;
        let files = |dir: &std::path::Path| std::fs::read_dir(dir).unwrap().count();
        for (folder, out) in linked.into_iter().chain([(dir.path().to_path_buf(), out_path)]) {
            let before = files(&folder);
            let res = resampled_in_strips(&failing_vrt, &sources, &mut lazy, &out, &Default::default(), 2);
            assert!(res.is_err(), "expected out-of-range source band read to fail");
            assert_eq!(std::fs::read(&out).unwrap(), existing_bytes, "existing output must be preserved on error");
            assert_eq!(files(&folder), before, "staged files must be removed on failure");
            assert_eq!(std::fs::symlink_metadata(&out).unwrap().is_symlink(), out.ends_with("link.tif"));
        }
    }

    /// A resampled mosaic written over what is already at the output path, in every state it can be
    /// in: a plain file, a link (to a file in another folder), a file with another hard link, an
    /// empty file or nothing, with an old `.aux.xml` and `.msk` beside it or not. A write that
    /// succeeds gives the whole mosaic, keeps a link and the file's permissions, and leaves no old
    /// sidecar; one that fails keeps the file and its sidecars and leaves no temporary file, except
    /// for a new, an empty and a hard-linked file, which are written in place and removed.
    #[test]
    fn resampled_mosaic_over_every_kind_of_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let grid = Grid { width: 8, height: 8, geo_transform: [0.0, 1.0, 0.0, 8.0, 0.0, -1.0] };
        let band: Vec<f64> = (0..64).map(f64::from).collect();
        let ds = super::super::build_raster(grid, vec![band], DataType::F32, None, &SpatialRef::default(), |x, _| x).unwrap();
        let src_path = dir.path().join("src.tif").to_string_lossy().into_owned();
        crate::write_raster_dataset(&ds, &src_path, &Default::default()).unwrap();
        let o = MosaicOptions { resolution: ResolutionStrategy::User(2.0, 2.0), resampling: Resampling::Bilinear, ..Default::default() };
        let sources = [MosaicSource { path: src_path.clone(), ds: &ds }];
        let expected = mosaic(&sources, &o).unwrap().raster.data.to_f64_vec();
        let vrt = build_vrt(&sources, &o, None).unwrap();
        let mut failing = vrt.clone();
        failing.bands[0].sources[0].band = 99;
        let mut lazy = vec![crate::open_raster_lazy(&src_path).unwrap()];
        let files = |dir: &std::path::Path| std::fs::read_dir(dir).unwrap().count();
        for (kind, driver) in
            ["none", "plain", "link", "hard", "empty"].into_iter().flat_map(|k| [(k, None), (k, Some(crate::formats::RasterDriver::Cog))])
        {
            if cfg!(not(unix)) && matches!(kind, "link" | "hard") {
                continue;
            }
            let write_options = crate::RasterWriteOptions { driver, ..Default::default() };
            for (sidecar, msk) in [(false, false), (true, false), (false, true), (true, true)] {
                for fail in [false, true] {
                    let case = format!("{kind} cog={} aux={sidecar} msk={msk} fail={fail}", driver.is_some());
                    let folder = tempfile::tempdir_in(dir.path()).unwrap();
                    let real = folder.path().join("real");
                    std::fs::create_dir(&real).unwrap();
                    let out = folder.path().join("out.tif");
                    let file = if kind == "link" { real.join("file.bin") } else { out.clone() };
                    match kind {
                        "none" => {}
                        "empty" => std::fs::write(&file, b"").unwrap(),
                        _ => drop(std::fs::copy(&src_path, &file).unwrap()),
                    }
                    let peer = real.join("peer");
                    if kind == "hard" {
                        std::fs::hard_link(&file, &peer).unwrap();
                    }
                    #[cfg(unix)]
                    {
                        if kind == "link" {
                            std::os::unix::fs::symlink(&file, &out).unwrap();
                        }
                        if kind != "none" {
                            use std::os::unix::fs::PermissionsExt;
                            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
                        }
                    }
                    let aux = folder.path().join("out.tif.aux.xml");
                    let mask = folder.path().join("out.tif.msk");
                    if sidecar {
                        std::fs::write(&aux, "<PAMDataset/>").unwrap();
                    }
                    if msk {
                        std::fs::write(&mask, b"old").unwrap();
                    }
                    let old = std::fs::read(&file).ok();
                    let before = files(folder.path()) + files(&real);
                    let result = resampled_in_strips(
                        if fail { &failing } else { &vrt },
                        &sources,
                        &mut lazy,
                        out.to_str().unwrap(),
                        &write_options,
                        2,
                    );
                    if fail {
                        assert!(result.is_err(), "{case}");
                        if matches!(kind, "none" | "empty" | "hard") {
                            // Written in place: the incomplete output is removed (another link to a hard-linked
                            // file is left with the file's emptied content).
                            assert!(!file.exists(), "{case}: the incomplete output is removed");
                        } else {
                            assert_eq!(std::fs::read(&file).ok(), old, "{case}: the old file is kept");
                            assert_eq!(aux.exists(), sidecar, "{case}: the sidecar is kept");
                            assert_eq!(mask.exists(), msk, "{case}: the .msk is kept");
                            assert_eq!(files(folder.path()) + files(&real), before, "{case}: temporary files are removed");
                        }
                    } else {
                        result.unwrap_or_else(|e| panic!("{case}: {e}"));
                        assert_eq!(crate::open_raster(out.to_str().unwrap()).unwrap().raster.data.to_f64_vec(), expected, "{case}");
                        if kind != "none" {
                            assert!(!aux.exists() && !mask.exists(), "{case}: the old sidecars are removed");
                        }
                        if kind == "hard" {
                            assert_eq!(std::fs::read(&peer).unwrap(), std::fs::read(&file).unwrap(), "{case}: the other link follows");
                        }
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            assert_eq!(std::fs::symlink_metadata(&out).unwrap().is_symlink(), kind == "link", "{case}");
                            if kind != "none" {
                                assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o640, "{case}: mode");
                            }
                        }
                    }
                }
            }
        }
    }

    /// Catches a resampled mosaic over a hard-linked output being written in place by strips: a
    /// source whose pixels cannot be read then emptied the file and its other link.
    #[cfg(unix)]
    #[test]
    fn a_failed_resampled_mosaic_keeps_a_hard_linked_output() {
        let dir = tempfile::tempdir().unwrap();
        let grid = Grid { width: 256, height: 256, geo_transform: [0.0, 1.0, 0.0, 256.0, 0.0, -1.0] };
        let band: Vec<f64> = (0..256 * 256).map(|i| f64::from(i % 251)).collect();
        let ds = super::super::build_raster(grid, vec![band], DataType::F32, None, &SpatialRef::default(), |x, _| x).unwrap();
        let src = dir.path().join("src.tif").to_string_lossy().into_owned();
        let deflate = crate::RasterWriteOptions { compression: Some("DEFLATE".into()), ..Default::default() };
        crate::write_raster_dataset(&ds, &src, &deflate).unwrap();
        let out = dir.path().join("out.tif");
        std::fs::copy(&src, &out).unwrap();
        std::fs::hard_link(&out, dir.path().join("peer.tif")).unwrap();
        let old = std::fs::read(&out).unwrap();
        // The pixels cut off, the header kept.
        let bytes = std::fs::read(&src).unwrap();
        std::fs::write(&src, &bytes[..bytes.len() * 3 / 4]).unwrap();
        assert!(crate::open_raster_lazy(&src).is_ok(), "the header must still open");
        let o = MosaicOptions { resolution: ResolutionStrategy::User(2.0, 2.0), resampling: Resampling::Bilinear, ..Default::default() };
        assert!(mosaic_to_path(std::slice::from_ref(&src), &o, out.to_str().unwrap(), &Default::default()).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), old);
        assert_eq!(std::fs::read(dir.path().join("peer.tif")).unwrap(), old);
    }

    #[test]
    fn resampled_mosaic_over_existing_output_removes_stale_msk_sidecar_and_keeps_source_msk() {
        use crate::formats::RasterDriver;
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, cols: usize, rows: usize, xres: f64, val: u8| -> String {
            let path = dir.path().join(name).to_str().unwrap().to_string();
            let cfg = crate::raster::RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, ..Default::default() };
            let r = crate::raster::Raster::from_data_native(cfg, RasterData::U8(vec![val; cols * rows])).unwrap();
            let mut ds = RasterDataset::with_driver(r, RasterDriver::GTiff, false);
            ds.set_geo_transform([0.0, xres, 0.0, 8.0, 0.0, -xres]);
            ds.raster.crs.epsg = Some(32610);
            let opts = crate::RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() };
            crate::write_raster_dataset(&ds, &path, &opts).unwrap();
            path
        };
        // Two sources of different resolutions trigger `resampled_in_strips`.
        let a = make("a.tif", 8, 8, 1.0, 5);
        let b = make("b.tif", 4, 4, 2.0, 9);
        for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
            let out_name = if driver == RasterDriver::Cog { "out_cog.tif" } else { "out_gtiff.tif" };
            let out = dir.path().join(out_name).to_str().unwrap().to_string();
            let msk_name = format!("{out_name}.msk");
            let msk = make(&msk_name, 8, 8, 1.0, 0);
            let opts = crate::RasterWriteOptions { driver: Some(driver), ..Default::default() };
            let mo = MosaicOptions { resolution: ResolutionStrategy::Highest, ..Default::default() };
            // Creating a new file beside an orphan .msk keeps the sidecar, matching GDAL 3.13.3.
            mosaic_to_path(&[a.clone(), b.clone()], &mo, &out, &opts).unwrap();
            assert!(std::path::Path::new(&msk).exists(), "{driver:?}: orphan .msk stays");
            assert!(crate::LazyRaster::open(&out).unwrap().has_mask(), "{driver:?}");
            // Overwriting an existing file with a resampled mosaic removes the stale .msk.
            mosaic_to_path(&[a.clone(), b.clone()], &mo, &out, &opts).unwrap();
            assert!(!std::path::Path::new(&msk).exists(), "{driver:?}: resampled mosaic removes stale .msk");
            let mut r = crate::LazyRaster::open(&out).unwrap();
            assert!(!r.has_mask(), "{driver:?}");
            assert_eq!(r.read().unwrap().raster.data.to_f64_vec(), vec![9.0; 64]);
            // When out.tif.msk is itself one of the mosaic sources, it must not be deleted.
            make(&msk_name, 8, 8, 1.0, 12);
            mosaic_to_path(&[msk.clone(), b.clone()], &mo, &out, &opts).unwrap();
            assert!(std::path::Path::new(&msk).exists(), "{driver:?}: source .msk must not be deleted");
        }
    }

    #[test]
    fn preserves_band_descriptions_and_dst_srs_on_unknown_crs_sources() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, x0: f64, res: f64, descs: [&str; 2]| {
            let grid = Grid { width: 2, height: 2, geo_transform: [x0, res, 0.0, 4.0, 0.0, -res] };
            let mut ds = super::super::build_raster(
                grid,
                vec![vec![1.0; 4], vec![2.0; 4]],
                crate::DataType::U8,
                None,
                &SpatialRef::default(),
                |x, _| x,
            )
            .unwrap();
            ds.band_metadata =
                descs.into_iter().map(|d| crate::BandMetadata { description: Some(d.to_string()), ..Default::default() }).collect();
            let path = dir.path().join(name).to_str().unwrap().to_string();
            crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
            (path, ds)
        };
        let (p1, d1) = make("u1.tif", 0.0, 1.0, ["elev", "slope"]);
        let (p2, d2) = make("u2.tif", 2.0, 2.0, ["elev2", "aspect"]);
        let srcs = [MosaicSource { path: p1.clone(), ds: &d1 }, MosaicSource { path: p2.clone(), ds: &d2 }];
        let utm = SpatialRef::from_epsg(32610).unwrap();

        // Plain copy + unknown source CRS retains `dst_srs` and selected band descriptions.
        let o_b2 = MosaicOptions { bands: vec![2], dst_srs: Some(utm.clone()), ..Default::default() };
        let mem_b2 = mosaic(&[MosaicSource { path: p1.clone(), ds: &d1 }], &o_b2).unwrap();
        assert!(mem_b2.crs().same_as(&utm));
        assert_eq!(mem_b2.band_metadata[0].description.as_deref(), Some("slope"));

        let out_copy = dir.path().join("copy.tif").to_str().unwrap().to_string();
        mosaic_to_path(std::slice::from_ref(&p1), &o_b2, &out_copy, &Default::default()).unwrap();
        let disk_copy = crate::open_raster(&out_copy).unwrap();
        assert!(disk_copy.crs().same_as(&utm));
        assert_eq!(disk_copy.band_metadata[0].description.as_deref(), Some("slope"));

        // Resampled + separate retains per-source descriptions and `dst_srs`.
        let o_sep = MosaicOptions {
            separate: true,
            bands: vec![2],
            resolution: ResolutionStrategy::Highest,
            dst_srs: Some(utm.clone()),
            ..Default::default()
        };
        let mem_sep = mosaic(&srcs, &o_sep).unwrap();
        assert!(mem_sep.crs().same_as(&utm));
        let descs: Vec<_> = mem_sep.band_metadata.iter().map(|m| m.description.as_deref()).collect();
        assert_eq!(descs, vec![Some("slope"), Some("aspect")]);

        let out_res = dir.path().join("resampled.tif").to_str().unwrap().to_string();
        mosaic_to_path(&[p1, p2], &o_sep, &out_res, &Default::default()).unwrap();
        let disk_res = crate::open_raster(&out_res).unwrap();
        assert!(disk_res.crs().same_as(&utm));
        let disk_descs: Vec<_> = disk_res.band_metadata.iter().map(|m| m.description.as_deref()).collect();
        assert_eq!(disk_descs, vec![Some("slope"), Some("aspect")]);
    }
}
