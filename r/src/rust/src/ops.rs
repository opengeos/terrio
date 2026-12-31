// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! GDAL 3.13.3 conformance geospatial operations (`warp`, `crop`, `clip_vector`, `mosaic`, `project_xy`,
//! `zonal`, `dem`, `contour`, `rasterize`, `polygonize`, `sample`, `fill_nodata`). `interpolate_na` has no GDAL equivalent.

use savvy::{IntegerSexp, NotAvailableValue, OwnedListSexp, OwnedRealSexp, OwnedStringSexp, RealSexp, Sexp, StringSexp, savvy};
use terrio::{
    DataType, Gcp, RasterWriteOptions, VectorWriteOptions, Window, WindowOptions,
    crs::{SpatialRef, TransformOptions, Transformer},
    formats::{RasterDriver, VectorDriver},
    ops::{
        Resampling,
        contour::{ContourOptions, contour_lazy, parse_level},
        dem::{
            ColorMap, ColorSelection, DemOptions, DemProduct, GradientAlg, Shading, TriAlg, color_relief, color_relief_lazy,
            color_relief_to_path, dem, dem_lazy, dem_to_path,
        },
        fill_nodata::{FillNodataOptions, Interpolation, fill_nodata, fill_nodata_lazy, raster_mask, raster_mask_lazy},
        gcp::GcpMethod,
        interpolate_na::{InterpolateNaMethod, InterpolateNaOptions, interpolate_na},
        mosaic::{MosaicOptions, MosaicSource, ResolutionStrategy, build_vrt, mosaic, mosaic_to_path, output_survives_a_failed_mosaic},
        overview::OverviewSelection,
        pixel_info::{IncludeFields, PixelInfo, PixelInfoOptions, Position, PositionCrs, pixel_info, pixel_info_layer},
        polygonize::{PolygonizeOptions, polygonize},
        raster_clip::{BboxSnap, bbox_window_snapped, clip_window, vector_bbox_window_snapped},
        rasterize::{Grid, MergeAlg, RasterizeOptions, rasterize, rasterize_on},
        rpc::{Rpc, RpcOptions, read_rpc},
        vector_clip::{ClipRegion, ClipTemplateOptions, clip as clip_vector},
        vector_filter::{WriteMode, open_layers as open_vector_layers, select_layers, write_vector_with_mode},
        warp::{AlphaBand, Cutline, KernelVersion, Nodata, WarpOptions, warp_lazy, warp_onto, warp_to_path, with_file_gcps},
        zonal::{Statistic, ZonalBand, ZonalOptions, ZonalRaster, ZonalSource, ZonalWeight, zonal_stats},
    },
};

use crate::adapter::{parse_srs_opt, parse_vector_driver, to_err};
use crate::rast::TrRast;
use crate::vect::{TrVect, layer_attributes_to_owned_list};

fn parse_alpha_band(s: &str, name: &str) -> savvy::Result<AlphaBand> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return Ok(AlphaBand::Auto);
    }
    if trimmed.eq_ignore_ascii_case("none") || trimmed == "0" {
        return Ok(AlphaBand::None);
    }
    if trimmed.eq_ignore_ascii_case("last") {
        return Ok(AlphaBand::Last);
    }
    match trimmed.parse::<usize>() {
        Ok(b) if b >= 1 => Ok(AlphaBand::Band(b)),
        _ => Err(savvy::Error::new(format!("`{name}` must be \"auto\", \"none\", \"last\", or a 1-based band index"))),
    }
}

fn zip_pairs(keys: StringSexp, vals: StringSexp, name: &str) -> savvy::Result<Vec<(String, String)>> {
    if keys.len() != vals.len() {
        return Err(savvy::Error::new(format!("`{name}` keys and values must have the same length")));
    }
    Ok(keys.iter().zip(vals.iter()).map(|(k, v)| (k.to_string(), v.to_string())).collect())
}

#[allow(clippy::too_many_arguments)]
fn build_warp_options(
    dst_crs: &str,
    src_crs: &str,
    res: RealSexp,
    extent: RealSexp,
    size: IntegerSexp,
    ext_crs: &str,
    resampling: &str,
    target_aligned_pixels: bool,
    crop_to_cutline: bool,
    cutline_all_touched: bool,
    src_nodata: &str,
    dst_nodata: &str,
    src_alpha: &str,
    dst_alpha: &str,
    datatype: &str,
    error_threshold: f64,
    overview: &str,
    kernel_version: &str,
    grid_invariant: i32,
    to_keys: StringSexp,
    to_vals: StringSexp,
    wo_keys: StringSexp,
    wo_vals: StringSexp,
    gcp_pixel: RealSexp,
    gcp_line: RealSexp,
    gcp_x: RealSexp,
    gcp_y: RealSexp,
    gcp_z: RealSexp,
    gcp_id: StringSexp,
    gcp_info: StringSexp,
    order: i32,
    gcp_method: &str,
    force_file_rpc: bool,
    rpc_keys: StringSexp,
    rpc_vals: StringSexp,
    dst: &str,
    format: &str,
    compress: &str,
    tile_size: i32,
    bigtiff: bool,
    has_creation_options: bool,
    cutline: Option<&TrVect>,
    has_init: bool,
) -> savvy::Result<(WarpOptions, bool)> {
    let resampling = Resampling::parse(resampling).map_err(to_err)?;
    let has_dst = !dst.is_empty();
    let fmt_trimmed = format.trim();
    let ends_vrt = dst.to_ascii_lowercase().ends_with(".vrt");
    let is_vrt = fmt_trimmed.eq_ignore_ascii_case("VRT") || (fmt_trimmed.is_empty() && ends_vrt);
    if ends_vrt && !is_vrt {
        return Err(savvy::Error::new("a `.vrt` output needs `format = \"VRT\"` or no format"));
    }
    if has_dst {
        terrio::__private::ensure_vrt_local_output(dst, (!fmt_trimmed.is_empty()).then_some(fmt_trimmed)).map_err(to_err)?;
    }
    if !has_dst && (!format.is_empty() || !compress.is_empty() || tile_size > 0 || bigtiff || has_creation_options) {
        return Err(savvy::Error::new("`format`, `compress`, `tile_size`, `bigtiff` and `options` apply when `dst` is given"));
    }
    if is_vrt {
        if !has_dst {
            return Err(savvy::Error::new("a VRT output requires `dst`"));
        }
        if !compress.trim().is_empty() || tile_size > 0 || bigtiff || has_creation_options {
            return Err(savvy::Error::new("creation options do not apply to a VRT output"));
        }
        if has_init {
            return Err(savvy::Error::new("`init` is not supported for a VRT output"));
        }
    }
    if cutline.is_none() && cutline_all_touched {
        return Err(savvy::Error::new("`cutline_all_touched = TRUE` requires `cutline`"));
    }
    if cutline.is_none() && crop_to_cutline {
        return Err(savvy::Error::new("`crop_to_cutline = TRUE` requires `cutline`"));
    }
    let nodata = |s: &str| if s.is_empty() { Ok(Nodata::Auto) } else { Nodata::parse(s).map_err(to_err) };
    let to_pairs = zip_pairs(to_keys, to_vals, "transformer_options")?;
    terrio::__private::check_transformer_options(to_pairs.iter().map(|(k, _)| k.as_str()), &[]).map_err(to_err)?;
    let wo_pairs = zip_pairs(wo_keys, wo_vals, "warp_options")?;
    let has_gcps = !gcp_pixel.is_empty();
    let has_rpc = force_file_rpc || !rpc_keys.is_empty();
    if has_gcps && has_rpc {
        return Err(savvy::Error::new("Specify either `gcps` or `rpc`, not both"));
    }
    if !(0..=3).contains(&order) {
        return Err(savvy::Error::new("`order` must be 0, 1, 2, or 3"));
    }
    let gcp_method = GcpMethod::parse(gcp_method).map_err(to_err)?;
    if has_rpc && (gcp_method != GcpMethod::Auto || order != 0) {
        return Err(savvy::Error::new("`order` and `gcp_method` cannot be combined with `rpc`"));
    }
    let n_gcps = gcp_pixel.len();
    if gcp_line.len() != n_gcps
        || gcp_x.len() != n_gcps
        || gcp_y.len() != n_gcps
        || gcp_z.len() != n_gcps
        || gcp_id.len() != n_gcps
        || gcp_info.len() != n_gcps
    {
        return Err(savvy::Error::new("`gcps` columns must have equal length"));
    }
    let mut gcps = Vec::with_capacity(n_gcps);
    for (i, (((((&pixel, &line), &x), &y), &z), (id, info))) in gcp_pixel
        .iter()
        .zip(gcp_line.iter())
        .zip(gcp_x.iter())
        .zip(gcp_y.iter())
        .zip(gcp_z.iter())
        .zip(gcp_id.iter().zip(gcp_info.iter()))
        .enumerate()
    {
        if !pixel.is_finite() || !line.is_finite() || !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return Err(savvy::Error::new("`gcps` coordinates must be finite numbers"));
        }
        gcps.push(Gcp {
            id: if id.is_empty() { (i + 1).to_string() } else { id.to_string() },
            info: info.to_string(),
            pixel,
            line,
            x,
            y,
            z,
        });
    }
    let rpc = if !rpc_keys.is_empty() {
        let rpc_pairs = zip_pairs(rpc_keys, rpc_vals, "rpc")?;
        Some(Rpc::from_metadata(&rpc_pairs).map_err(to_err)?)
    } else {
        None
    };
    let mut opts = WarpOptions {
        src_srs: parse_srs_opt(src_crs)?,
        dst_srs: parse_srs_opt(dst_crs)?,
        extent_srs: parse_srs_opt(ext_crs)?,
        resampling,
        target_aligned_pixels,
        crop_to_cutline,
        cutline_all_touched,
        src_nodata: nodata(src_nodata)?,
        dst_nodata: nodata(dst_nodata)?,
        src_alpha: parse_alpha_band(src_alpha, "src_alpha")?,
        dst_alpha: parse_alpha_band(dst_alpha, "dst_alpha")?,
        output_type: if datatype.is_empty() { None } else { Some(terrio::ops::parse_data_type(datatype).map_err(to_err)?) },
        error_threshold,
        overview: if overview.is_empty() { OverviewSelection::Auto } else { OverviewSelection::parse(overview).map_err(to_err)? },
        kernel_version: KernelVersion::parse_or_configured(if kernel_version.is_empty() { None } else { Some(kernel_version) })
            .map_err(to_err)?,
        gcps,
        order: order as u32,
        gcp_method,
        rpc,
        transform_options: TransformOptions::from_options(&to_pairs).map_err(to_err)?,
        rpc_options: RpcOptions::from_options(&to_pairs).map_err(to_err)?,
        ..Default::default()
    };
    match grid_invariant {
        -1 => {}
        0 => opts.grid_invariant = false,
        1 => opts.grid_invariant = true,
        _ => return Err(savvy::Error::new("`grid_invariant` must be TRUE, FALSE, or NULL")),
    }
    for (k, v) in wo_pairs {
        match k.to_ascii_uppercase().as_str() {
            "SOURCE_EXTRA" => {
                opts.source_extra = Some(v.trim().parse().map_err(|_| savvy::Error::new("SOURCE_EXTRA must be a non-negative integer"))?);
            }
            "SAMPLE_STEPS" if v.trim().eq_ignore_ascii_case("ALL") => opts.sample_steps_all = true,
            "SAMPLE_STEPS" => return Err(savvy::Error::new("SAMPLE_STEPS only accepts \"ALL\"")),
            _ => return Err(savvy::Error::new(format!("unsupported warp option '{k}'"))),
        }
    }

    if let Some(v) = cutline {
        let layer = v.active_layer()?;
        opts.cutline = Some(Cutline::from_vector(&terrio::VectorDataset::new(vec![layer.clone()], VectorDriver::GeoJSON)).map_err(to_err)?);
    }

    if !res.is_empty() {
        let s = res.as_slice();
        if s.len() == 1 {
            opts.resolution = Some((s[0], s[0]));
        } else if s.len() == 2 {
            opts.resolution = Some((s[0], s[1]));
        } else {
            return Err(savvy::Error::new("`res` must have length 1 or 2"));
        }
    }

    if !extent.is_empty() {
        if extent.len() != 4 {
            return Err(savvy::Error::new("`ext` must be length 4 `c(xmin, xmax, ymin, ymax)`"));
        }
        let e = extent.as_slice();
        // terrio WarpOptions::extent expects `(min_x, min_y, max_x, max_y)`
        opts.extent = Some((e[0], e[2], e[1], e[3]));
    }

    if !size.is_empty() {
        if size.len() != 2 {
            return Err(savvy::Error::new("`size` must be length 2 `c(ncol, nrow)`"));
        }
        let sz = size.as_slice();
        if sz[0] <= 0 || sz[1] <= 0 {
            return Err(savvy::Error::new("`size` dimensions must be positive"));
        }
        opts.size = Some((sz[0] as usize, sz[1] as usize));
    }

    Ok((opts, is_vrt))
}

fn has_explicit_geotransform(ds: &terrio::RasterDataset) -> bool {
    if ds.geotransform_present == Some(false) {
        return false;
    }
    let default_gt = [0.0, 1.0, 0.0, ds.raster.rows as f64, 0.0, -1.0];
    ds.affine.is_some() || ds.geotransform_present == Some(true) || ds.geo_transform() != default_gt
}

fn rpc_from_header(header: &terrio::RasterDataset) -> savvy::Result<Option<Rpc>> {
    for (band, domain, items) in &header.metadata_domains {
        if band.is_none() && domain.eq_ignore_ascii_case("RPC") && !items.is_empty() {
            return Rpc::from_metadata(items).map(Some).map_err(to_err);
        }
    }
    Ok(None)
}

fn prepare_source_warp_options_with_header(
    header: &terrio::RasterDataset,
    mut opts: WarpOptions,
    force_file_rpc: bool,
    src_path: Option<&str>,
) -> savvy::Result<WarpOptions> {
    if force_file_rpc {
        if opts.rpc.is_none() {
            let rpc = match src_path {
                Some(path) => match read_rpc(path).map_err(to_err)? {
                    Some(rpc) => Some(rpc),
                    None => rpc_from_header(header)?,
                },
                None => rpc_from_header(header)?,
            };
            opts.rpc = Some(rpc.ok_or_else(|| savvy::Error::new("source raster has no RPC metadata"))?);
        }
        return Ok(opts);
    }
    let force_file_gcps = opts.gcps.is_empty() && (opts.gcp_method != GcpMethod::Auto || opts.order != 0);
    if force_file_gcps {
        let gcps = if !header.gcps.is_empty() {
            header.gcps.clone()
        } else if let Some(path) = src_path {
            terrio::read_gcps(path).map_err(to_err)?
        } else {
            Vec::new()
        };
        if gcps.is_empty() {
            return Err(savvy::Error::new("source raster has no GCPs; supply `gcps` or omit `order` and `gcp_method`"));
        }
        opts.gcps = gcps;
        return Ok(opts);
    }
    if opts.gcps.is_empty() && opts.rpc.is_none() && header.geolocation.is_none() && !has_explicit_geotransform(header) {
        if !header.gcps.is_empty() {
            opts.gcps = header.gcps.clone();
            return Ok(opts);
        }
        if src_path.is_none()
            && let Some(rpc) = rpc_from_header(header)?
        {
            opts.rpc = Some(rpc);
            return Ok(opts);
        }
    }
    if let Some(path) = src_path {
        return Ok(with_file_gcps(&opts, path, header).map_err(to_err)?.into_owned());
    }
    Ok(opts)
}

fn prepare_source_warp_options(r: &TrRast, opts: WarpOptions, force_file_rpc: bool, meta_path: &str) -> savvy::Result<WarpOptions> {
    let src_path = r.source_path().or_else(|| (!meta_path.is_empty()).then_some(meta_path));
    match &r.inner {
        crate::rast::RastInner::Eager { ds } => prepare_source_warp_options_with_header(ds, opts, force_file_rpc, src_path),
        crate::rast::RastInner::Lazy { lazy, .. } => {
            let guard = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
            let header = guard.header();
            drop(guard);
            prepare_source_warp_options_with_header(&header, opts, force_file_rpc, src_path)
        }
    }
}

// Estimate uncompressed output bytes for a single-source warp without reading pixels.
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_warp_planned_bytes_impl(
    r: &TrRast,
    dst_crs: &str,
    src_crs: &str,
    res: RealSexp,
    extent: RealSexp,
    size: IntegerSexp,
    ext_crs: &str,
    resampling: &str,
    target_aligned_pixels: bool,
    crop_to_cutline: bool,
    cutline_all_touched: bool,
    src_nodata: &str,
    dst_nodata: &str,
    src_alpha: &str,
    dst_alpha: &str,
    datatype: &str,
    error_threshold: f64,
    overview: &str,
    kernel_version: &str,
    grid_invariant: i32,
    to_keys: StringSexp,
    to_vals: StringSexp,
    wo_keys: StringSexp,
    wo_vals: StringSexp,
    gcp_pixel: RealSexp,
    gcp_line: RealSexp,
    gcp_x: RealSexp,
    gcp_y: RealSexp,
    gcp_z: RealSexp,
    gcp_id: StringSexp,
    gcp_info: StringSexp,
    order: i32,
    gcp_method: &str,
    force_file_rpc: bool,
    rpc_keys: StringSexp,
    rpc_vals: StringSexp,
    meta_path: &str,
    has_init: bool,
    cutline: Option<&TrVect>,
) -> savvy::Result<Sexp> {
    let (opts, _) = build_warp_options(
        dst_crs,
        src_crs,
        res,
        extent,
        size,
        ext_crs,
        resampling,
        target_aligned_pixels,
        crop_to_cutline,
        cutline_all_touched,
        src_nodata,
        dst_nodata,
        src_alpha,
        dst_alpha,
        datatype,
        error_threshold,
        overview,
        kernel_version,
        grid_invariant,
        to_keys,
        to_vals,
        wo_keys,
        wo_vals,
        gcp_pixel,
        gcp_line,
        gcp_x,
        gcp_y,
        gcp_z,
        gcp_id,
        gcp_info,
        order,
        gcp_method,
        force_file_rpc,
        rpc_keys,
        rpc_vals,
        "",
        "",
        "",
        0,
        false,
        false,
        cutline,
        has_init,
    )?;
    let opts = prepare_source_warp_options(r, opts, force_file_rpc, meta_path)?;
    let bytes = r.dispatch(
        |ds| terrio::ops::warp::planned_output_bytes(ds, &opts).map_err(to_err),
        |g| {
            if has_init && g.has_mask() {
                return Err(savvy::Error::new("`init` is not supported for a masked raster source"));
            }
            let header = g.header();
            terrio::ops::warp::planned_output_bytes(&header, &opts).map_err(to_err)
        },
    )?;
    let mut out = OwnedRealSexp::new(1)?;
    out.set_elt(0, bytes as f64)?;
    Ok(out.into())
}

// Reproject, resample, clip, or align a raster (`warp_to_path` / `warp_lazy` / `warp_onto`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_warp_impl(
    r: &TrRast,
    dst_crs: &str,
    src_crs: &str,
    res: RealSexp,
    extent: RealSexp,
    size: IntegerSexp,
    ext_crs: &str,
    resampling: &str,
    target_aligned_pixels: bool,
    crop_to_cutline: bool,
    cutline_all_touched: bool,
    src_nodata: &str,
    dst_nodata: &str,
    src_alpha: &str,
    dst_alpha: &str,
    datatype: &str,
    error_threshold: f64,
    overview: &str,
    kernel_version: &str,
    grid_invariant: i32,
    to_keys: StringSexp,
    to_vals: StringSexp,
    wo_keys: StringSexp,
    wo_vals: StringSexp,
    gcp_pixel: RealSexp,
    gcp_line: RealSexp,
    gcp_x: RealSexp,
    gcp_y: RealSexp,
    gcp_z: RealSexp,
    gcp_id: StringSexp,
    gcp_info: StringSexp,
    order: i32,
    gcp_method: &str,
    force_file_rpc: bool,
    rpc_keys: StringSexp,
    rpc_vals: StringSexp,
    meta_path: &str,
    dst: &str,
    format: &str,
    compress: &str,
    tile_size: i32,
    bigtiff: bool,
    copy_metadata: bool,
    co_keys: StringSexp,
    co_vals: StringSexp,
    cutline: Option<&TrVect>,
    init: Option<&TrRast>,
) -> savvy::Result<TrRast> {
    let has_dst = !dst.is_empty();
    let (mut opts, is_vrt) = build_warp_options(
        dst_crs,
        src_crs,
        res,
        extent,
        size,
        ext_crs,
        resampling,
        target_aligned_pixels,
        crop_to_cutline,
        cutline_all_touched,
        src_nodata,
        dst_nodata,
        src_alpha,
        dst_alpha,
        datatype,
        error_threshold,
        overview,
        kernel_version,
        grid_invariant,
        to_keys,
        to_vals,
        wo_keys,
        wo_vals,
        gcp_pixel,
        gcp_line,
        gcp_x,
        gcp_y,
        gcp_z,
        gcp_id,
        gcp_info,
        order,
        gcp_method,
        force_file_rpc,
        rpc_keys,
        rpc_vals,
        dst,
        format,
        compress,
        tile_size,
        bigtiff,
        !co_keys.is_empty(),
        cutline,
        init.is_some(),
    )?;
    opts.copy_metadata = copy_metadata;
    let opts = prepare_source_warp_options(r, opts, force_file_rpc, meta_path)?;
    // Validate creation/write options before performing any warp work.
    let wo = if has_dst { Some(write_options(format, compress, tile_size, bigtiff, co_keys, co_vals)?) } else { None };

    if let Some(init_r) = init {
        if r.to_lazy_handle()?.has_mask() {
            return Err(savvy::Error::new("`init` is not supported for a masked raster source"));
        }
        let src_ds = r.materialize_dataset()?;
        let init_ds = init_r.materialize_dataset()?;
        let ds = warp_onto(&[&src_ds], &opts, &init_ds.raster.data).map_err(to_err)?;
        let (init_crs, ds_crs) = (init_ds.crs(), ds.crs());
        let same_crs = (init_crs.is_unknown() && ds_crs.is_unknown()) || init_crs.same_as(&ds_crs);
        let (init_gt, ds_gt) = (init_ds.geo_transform(), ds.geo_transform());
        let px = ds_gt[1].hypot(ds_gt[4]);
        let py = ds_gt[2].hypot(ds_gt[5]);
        let origin_tol = |origin: f64, pixel: f64| (1e-6 * pixel).max(1e-12 * origin.abs()).max(1e-12);
        let coeff_tol = |c: f64| 1e-9 * c.abs().max(1e-12);
        let same_gt = (init_gt[0] - ds_gt[0]).abs() <= origin_tol(ds_gt[0], px)
            && (init_gt[3] - ds_gt[3]).abs() <= origin_tol(ds_gt[3], py)
            && (init_gt[1] - ds_gt[1]).abs() <= coeff_tol(ds_gt[1])
            && (init_gt[2] - ds_gt[2]).abs() <= coeff_tol(ds_gt[2])
            && (init_gt[4] - ds_gt[4]).abs() <= coeff_tol(ds_gt[4])
            && (init_gt[5] - ds_gt[5]).abs() <= coeff_tol(ds_gt[5]);
        let same_grid = init_ds.raster.cols == ds.raster.cols && init_ds.raster.rows == ds.raster.rows && same_crs && same_gt;
        if !same_grid {
            return Err(savvy::Error::new("`init` must be on the output grid: same size, extent, resolution and CRS"));
        }
        if let Some(mut wo) = wo {
            let lazy = r.to_lazy_handle()?;
            lazy.keep_source_mask(&mut wo, dst);
            drop(lazy);
            let init_lazy = init_r.to_lazy_handle()?;
            init_lazy.keep_source_mask(&mut wo, dst);
            drop(init_lazy);
            terrio::write_raster_dataset(&ds, dst, &wo).map_err(to_err)?;
            return TrRast::open_path(dst, true);
        }
        return Ok(TrRast::from_dataset(ds));
    }

    if let Some(wo) = wo.as_ref() {
        // Keep cutline non-VRT warps on warp_lazy() so only the cutline window is read,
        // and only stream non-VRT outputs from stamped local files or remote URLs.
        let stream_src = if is_vrt {
            r.source_path()
        } else if cutline.is_none() {
            r.stream_source_path()
        } else {
            None
        };
        if let Some(src_path) = stream_src {
            warp_to_path(&[src_path.to_string()], &opts, dst, wo).map_err(to_err)?;
            return TrRast::open_path(dst, true);
        }
        if is_vrt {
            return Err(savvy::Error::new("a VRT output requires a path-backed raster source"));
        }
    }

    let mut lazy = r.to_lazy_handle()?;
    let ds = warp_lazy(&mut lazy, &opts).map_err(to_err)?;
    if let Some(mut wo) = wo {
        lazy.keep_source_mask(&mut wo, dst);
        drop(lazy);
        terrio::write_raster_dataset(&ds, dst, &wo).map_err(to_err)?;
        return TrRast::open_path(dst, true);
    }
    Ok(TrRast::from_dataset(ds))
}

fn read_window_as_raster(r: &TrRast, w: terrio::Window) -> savvy::Result<TrRast> {
    TrRast::from_memory(clip_window(&mut r.to_lazy_handle()?, w).map_err(to_err)?)
}

fn crop_bbox_inner(r: &TrRast, bbox: [f64; 4], snap: BboxSnap) -> savvy::Result<TrRast> {
    let (gt, width, height, _) = r.grid_metadata()?;
    let w = bbox_window_snapped(&gt, width, height, bbox, snap).map_err(to_err)?;
    read_window_as_raster(r, Window::new(w.x, w.y, w.width, w.height))
}

// Crop a raster to `[xmin, xmax, ymin, ymax]` using lazy window reads with `snap` (`out`, `in`, `near`).
#[savvy]
pub fn tr_crop_bbox_impl(r: &TrRast, ext: RealSexp, snap: &str) -> savvy::Result<TrRast> {
    let e = ext.as_slice();
    if e.len() != 4 {
        return Err(savvy::Error::new("`ext` must have 4 values"));
    }
    let snap = BboxSnap::parse(snap).map_err(to_err)?;
    crop_bbox_inner(r, [e[0], e[2], e[1], e[3]], snap)
}

// Crop a raster to a vector layer's extent (`gdal raster clip --geometry --only-bbox`) with `snap`.
#[savvy]
pub fn tr_crop_vect_impl(r: &TrRast, v: &TrVect, snap: &str) -> savvy::Result<TrRast> {
    let snap = BboxSnap::parse(snap).map_err(to_err)?;
    let (gt, width, height, srs) = r.grid_metadata()?;
    let w = vector_bbox_window_snapped(&gt, width, height, &srs, v.active_layer()?, snap).map_err(to_err)?;
    read_window_as_raster(r, Window::new(w.x, w.y, w.width, w.height))
}

// Project 2D or 3D coordinates `(x, y[, z])` from `from_crs` to `to_crs` using pure-Rust `terrio-crs`.
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_project_xy_impl(
    x: RealSexp,
    y: RealSexp,
    z: RealSexp,
    has_z: bool,
    from_crs: &str,
    to_crs: &str,
    src_epoch: f64,
    dst_epoch: f64,
    allow_ballpark: i32,
    only_best: bool,
    promote_to_3d: bool,
) -> savvy::Result<Sexp> {
    if x.len() != y.len() {
        return Err(savvy::Error::new("`x` and `y` must have equal length"));
    }
    if has_z && z.len() != x.len() {
        return Err(savvy::Error::new("`z` must have the same length as `x` and `y`"));
    }
    let src = SpatialRef::parse(from_crs).map_err(to_err)?;
    let dst = SpatialRef::parse(to_crs).map_err(to_err)?;
    let geocentric = src.is_geocentric() || dst.is_geocentric();
    let opts = TransformOptions {
        source_coordinate_epoch: opt_f64(src_epoch),
        target_coordinate_epoch: opt_f64(dst_epoch),
        allow_ballpark: if allow_ballpark < 0 { None } else { Some(allow_ballpark != 0) },
        only_best,
        promote_to_3d,
    };
    let tx = Transformer::with_options(&src, &dst, &opts).map_err(to_err)?;

    let n = x.len();
    let mut out_x = OwnedRealSexp::new(n)?;
    let mut out_y = OwnedRealSexp::new(n)?;
    let xs = x.as_slice();
    let ys = y.as_slice();

    if has_z {
        let zs = z.as_slice();
        let mut out_z = OwnedRealSexp::new(n)?;
        for i in 0..n {
            let (xi, yi, zi) = (xs[i], ys[i], zs[i]);
            if xi.is_na() || xi.is_nan() || yi.is_na() || yi.is_nan() {
                out_x.set_na(i)?;
                out_y.set_na(i)?;
                out_z.set_na(i)?;
                continue;
            }
            let z_missing = zi.is_na() || zi.is_nan();
            if z_missing && geocentric {
                out_x.set_na(i)?;
                out_y.set_na(i)?;
                out_z.set_na(i)?;
                continue;
            }
            let res = if z_missing {
                tx.transform_domain(xi, yi).map(|p| p.map(|(nx, ny)| (nx, ny, f64::NAN)))
            } else {
                tx.transform_3d_domain(xi, yi, zi)
            };
            match res {
                Ok(Some((nx, ny, nz))) => {
                    if nx.is_nan() || ny.is_nan() {
                        out_x.set_na(i)?;
                        out_y.set_na(i)?;
                        out_z.set_na(i)?;
                    } else {
                        out_x.set_elt(i, nx)?;
                        out_y.set_elt(i, ny)?;
                        if z_missing || nz.is_nan() {
                            out_z.set_na(i)?;
                        } else {
                            out_z.set_elt(i, nz)?;
                        }
                    }
                }
                Ok(None) => {
                    out_x.set_na(i)?;
                    out_y.set_na(i)?;
                    out_z.set_na(i)?;
                }
                Err(e) => return Err(to_err(e)),
            }
        }
        tx.check_policy().map_err(to_err)?;
        let mut out = OwnedListSexp::new(3, true)?;
        out.set_name_and_value(0, "x", out_x)?;
        out.set_name_and_value(1, "y", out_y)?;
        out.set_name_and_value(2, "z", out_z)?;
        return Ok(out.into());
    }

    for i in 0..n {
        let (xi, yi) = (xs[i], ys[i]);
        if xi.is_na() || xi.is_nan() || yi.is_na() || yi.is_nan() {
            out_x.set_na(i)?;
            out_y.set_na(i)?;
            continue;
        }
        match tx.transform_domain(xi, yi) {
            Ok(Some((nx, ny))) => {
                if nx.is_nan() || ny.is_nan() {
                    out_x.set_na(i)?;
                    out_y.set_na(i)?;
                } else {
                    out_x.set_elt(i, nx)?;
                    out_y.set_elt(i, ny)?;
                }
            }
            Ok(None) => {
                out_x.set_na(i)?;
                out_y.set_na(i)?;
            }
            Err(e) => return Err(to_err(e)),
        }
    }
    tx.check_policy().map_err(to_err)?;

    let mut out = OwnedListSexp::new(2, true)?;
    out.set_name_and_value(0, "x", out_x)?;
    out.set_name_and_value(1, "y", out_y)?;
    Ok(out.into())
}

// Zonal statistics (`terrio::ops::zonal::zonal_stats`, as `terrio.zonal_stats`). Rasters are added
// one at a time (`add`), then `run` summarizes their bands over the zones.
#[savvy]
pub struct TrZonalPlan {
    sources: Vec<ZonalSource>,
}

#[savvy]
impl TrZonalPlan {
    pub fn new() -> savvy::Result<Self> {
        Ok(Self { sources: Vec::new() })
    }

    // Summarize `bands` of `r` into fields `{prefix}_b{band}_{stat}`.
    pub fn add(&mut self, r: &TrRast, bands: IntegerSexp, prefix: &str) -> savvy::Result<()> {
        if prefix.trim().is_empty() {
            return Err(savvy::Error::new("raster field prefixes cannot be empty"));
        }
        let mut zbands = Vec::with_capacity(bands.len());
        for b in bands.iter() {
            if *b < 1 {
                return Err(savvy::Error::new("`bands` must be >= 1"));
            }
            zbands.push(ZonalBand::new(*b as usize, format!("{prefix}_b{b}")));
        }
        self.sources.push(ZonalSource { raster: ZonalRaster::Open(r.to_lazy_handle()?), bands: zbands });
        Ok(())
    }

    // An empty `stats` is the default set, an empty `dst_crs` or negative `decimal_places` is unset.
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &mut self,
        zones: &TrVect,
        layer: &str,
        stats: StringSexp,
        all_touched: bool,
        dst_crs: &str,
        decimal_places: i32,
        fractional: bool,
        weight_band: i32,
        weights: Option<&TrRast>,
    ) -> savvy::Result<TrVect> {
        let stats = if stats.is_empty() {
            ZonalOptions::default().stats
        } else {
            stats.iter().map(|s| Statistic::parse(s.trim())).collect::<terrio::Result<Vec<_>>>().map_err(to_err)?
        };
        let weights = match weights {
            Some(w) if stats.iter().any(|s| s.uses_weights()) => {
                if weight_band < 1 {
                    return Err(savvy::Error::new("`weight_band` must be >= 1"));
                }
                Some(ZonalWeight::new(w.to_lazy_handle()?, weight_band as usize))
            }
            _ => None,
        };
        let dst_srs = if dst_crs.trim().is_empty() { None } else { Some(SpatialRef::parse_literal(dst_crs).map_err(to_err)?) };
        let decimal_places = if decimal_places < 0 {
            None
        } else {
            Some(u8::try_from(decimal_places).map_err(|_| savvy::Error::new("`decimal_places` must be <= 255"))?)
        };
        let opts = ZonalOptions { fractional, weights, stats, all_touched, dst_srs, decimal_places };
        let zone_layer =
            if layer.is_empty() { zones.active_layer()?.clone() } else { zones.with_active_layer(layer)?.active_layer()?.clone() };
        let out = zonal_stats(&zone_layer, &mut self.sources, &opts).map_err(to_err)?;
        Ok(TrVect::from_layer(out, VectorDriver::GeoJSON))
    }
}

// Raster write options from Python's `format`, `compress`, `tile_size`, `bigtiff` and `options`.
// Empty strings and non-positive `tile_size` mean "not given"; creation option names are
// case-insensitive and must be unique.
pub(crate) fn write_options(
    format: &str,
    compress: &str,
    tile_size: i32,
    bigtiff: bool,
    co_keys: StringSexp,
    co_vals: StringSexp,
) -> savvy::Result<RasterWriteOptions> {
    let driver = crate::adapter::parse_raster_driver(format)?;
    let compression = if compress.trim().is_empty() { None } else { Some(compress.trim().to_string()) };
    let tile_size = if tile_size > 0 { Some(tile_size as u32) } else { None };
    if co_keys.len() != co_vals.len() {
        return Err(savvy::Error::new("`options` keys and values must have equal length"));
    }
    let mut seen = std::collections::HashSet::new();
    let mut creation_options = Vec::with_capacity(co_keys.len());
    for (k, v) in co_keys.iter().zip(co_vals.iter()) {
        if !seen.insert(k.to_ascii_uppercase()) {
            return Err(savvy::Error::new(format!("duplicate creation option '{k}' (names are case-insensitive)")));
        }
        creation_options.push((k.to_string(), v.to_string()));
    }
    Ok(RasterWriteOptions { driver, compression, tile_size, bigtiff, creation_options, ..Default::default() })
}

fn opt_f64(v: f64) -> Option<f64> {
    if v.is_nan() { None } else { Some(v) }
}

fn read_color_file(file: &str) -> savvy::Result<String> {
    std::fs::read_to_string(file).map_err(|e| savvy::Error::new(format!("cannot read the color file '{file}': {e}")))
}

// Terrain products and color relief (`terrio::ops::dem`). An empty string or NaN is an unset option.
// With `dst`, the source is read and the result written by strips, and `dst` is reopened lazily.
#[allow(clippy::too_many_arguments)]
fn build_dem_options(
    processing: &str,
    dst: &str,
    color_file: &str,
    band: i32,
    z: f64,
    scale: f64,
    xscale: f64,
    yscale: f64,
    azimuth: f64,
    altitude: f64,
    combined: bool,
    multidirectional: bool,
    igor: bool,
    alg: &str,
    percent: bool,
    trigonometric: bool,
    zero_for_flat: bool,
    compute_edges: bool,
    alpha: bool,
    exact_color_entry: bool,
    nearest_color_entry: bool,
    format: &str,
    compress: &str,
    tile_size: i32,
    bigtiff: bool,
    has_creation_options: bool,
    kernel_version: &str,
    max_memory_mib: f64,
) -> savvy::Result<(Option<DemProduct>, DemOptions)> {
    let invalid = |m: &str| Err(savvy::Error::new(m));
    if band <= 0 {
        return invalid("`band` must be >= 1");
    }
    if [combined, multidirectional, igor].iter().filter(|b| **b).count() > 1 {
        return invalid("`combined`, `multidirectional` and `igor` exclude each other");
    }
    if multidirectional && !azimuth.is_nan() {
        return invalid("`multidirectional` and `azimuth` exclude each other");
    }
    if igor && !altitude.is_nan() {
        return invalid("`igor` and `altitude` exclude each other");
    }
    if exact_color_entry && nearest_color_entry {
        return invalid("`exact_color_entry` and `nearest_color_entry` exclude each other");
    }
    let color = processing.eq_ignore_ascii_case("color-relief");
    if !color && (alpha || exact_color_entry || nearest_color_entry) {
        return invalid("`alpha`, `exact_color_entry` and `nearest_color_entry` apply to \"color-relief\" only");
    }
    let product = if color { None } else { Some(DemProduct::parse(processing).map_err(to_err)?) };
    if product != Some(DemProduct::Slope) && percent {
        return invalid("`percent` applies to \"slope\" only");
    }
    if product != Some(DemProduct::Aspect) && (trigonometric || zero_for_flat) {
        return invalid("`trigonometric` and `zero_for_flat` apply to \"aspect\" only");
    }
    if product != Some(DemProduct::Hillshade) && (combined || multidirectional || igor || !azimuth.is_nan() || !altitude.is_nan()) {
        return invalid("`combined`, `multidirectional`, `igor`, `azimuth` and `altitude` apply to \"hillshade\" only");
    }
    if color != !color_file.is_empty() {
        return invalid("`color_file` is needed by \"color-relief\", and only by it");
    }
    let has_dst = !dst.is_empty();
    if !has_dst && !max_memory_mib.is_nan() {
        return invalid("`max_memory_mib` applies when `dst` is given");
    }
    if !has_dst && (!format.is_empty() || !compress.is_empty() || tile_size > 0 || bigtiff || has_creation_options) {
        return invalid("`format`, `compress`, `tile_size`, `bigtiff` and `options` apply when `dst` is given");
    }
    if format.eq_ignore_ascii_case("VRT") || dst.to_ascii_lowercase().ends_with(".vrt") {
        return invalid("a VRT output is not supported by `tr_dem()`");
    }
    let mut o = DemOptions {
        kernel_version: KernelVersion::parse(kernel_version).map_err(to_err)?,
        band: band as usize,
        z,
        scale: opt_f64(scale),
        xscale: opt_f64(xscale),
        yscale: opt_f64(yscale),
        azimuth: opt_f64(azimuth).unwrap_or(315.0),
        altitude: opt_f64(altitude).unwrap_or(45.0),
        shading: if combined {
            Shading::Combined
        } else if multidirectional {
            Shading::MultiDirectional
        } else if igor {
            Shading::Igor
        } else {
            Shading::Standard
        },
        slope_percent: percent,
        trigonometric,
        zero_for_flat,
        compute_edges,
        alpha,
        color_selection: if exact_color_entry {
            ColorSelection::Exact
        } else if nearest_color_entry {
            ColorSelection::Nearest
        } else {
            ColorSelection::Interpolate
        },
        max_memory_mib: opt_f64(max_memory_mib),
        ..Default::default()
    };
    if !alg.is_empty() {
        match product {
            Some(DemProduct::Tri) => o.tri = TriAlg::parse(alg).map_err(to_err)?,
            Some(DemProduct::Hillshade | DemProduct::Slope | DemProduct::Aspect) => o.gradient = GradientAlg::parse(alg).map_err(to_err)?,
            _ => return invalid("`alg` applies to hillshade, slope, aspect and TRI"),
        }
    }
    Ok((product, o))
}

// Estimate uncompressed output bytes for a DEM product without reading pixels.
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_dem_planned_bytes_impl(
    r: &TrRast,
    processing: &str,
    color_file: &str,
    band: i32,
    z: f64,
    scale: f64,
    xscale: f64,
    yscale: f64,
    azimuth: f64,
    altitude: f64,
    combined: bool,
    multidirectional: bool,
    igor: bool,
    alg: &str,
    percent: bool,
    trigonometric: bool,
    zero_for_flat: bool,
    compute_edges: bool,
    alpha: bool,
    exact_color_entry: bool,
    nearest_color_entry: bool,
    kernel_version: &str,
) -> savvy::Result<Sexp> {
    let (product, o) = build_dem_options(
        processing,
        "",
        color_file,
        band,
        z,
        scale,
        xscale,
        yscale,
        azimuth,
        altitude,
        combined,
        multidirectional,
        igor,
        alg,
        percent,
        trigonometric,
        zero_for_flat,
        compute_edges,
        alpha,
        exact_color_entry,
        nearest_color_entry,
        "",
        "",
        0,
        false,
        false,
        kernel_version,
        f64::NAN,
    )?;
    if product.is_none() {
        let _ = read_color_file(color_file)?;
    }
    let plan = |ds: &terrio::RasterDataset| match product {
        Some(p) => terrio::ops::dem::planned_output_bytes(ds, p, &o).map_err(to_err),
        None => terrio::ops::dem::planned_color_relief_output_bytes(ds, &o).map_err(to_err),
    };
    let bytes = r.dispatch(plan, |g| plan(&g.header()))?;
    let mut out = OwnedRealSexp::new(1)?;
    out.set_elt(0, bytes as f64)?;
    Ok(out.into())
}

// Terrain derivatives (`terrio::ops::dem::{dem, dem_to_path, color_relief, color_relief_to_path}`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_dem_impl(
    r: &TrRast,
    processing: &str,
    dst: &str,
    color_file: &str,
    band: i32,
    z: f64,
    scale: f64,
    xscale: f64,
    yscale: f64,
    azimuth: f64,
    altitude: f64,
    combined: bool,
    multidirectional: bool,
    igor: bool,
    alg: &str,
    percent: bool,
    trigonometric: bool,
    zero_for_flat: bool,
    compute_edges: bool,
    alpha: bool,
    exact_color_entry: bool,
    nearest_color_entry: bool,
    format: &str,
    compress: &str,
    tile_size: i32,
    bigtiff: bool,
    co_keys: StringSexp,
    co_vals: StringSexp,
    kernel_version: &str,
    max_memory_mib: f64,
) -> savvy::Result<TrRast> {
    let (product, o) = build_dem_options(
        processing,
        dst,
        color_file,
        band,
        z,
        scale,
        xscale,
        yscale,
        azimuth,
        altitude,
        combined,
        multidirectional,
        igor,
        alg,
        percent,
        trigonometric,
        zero_for_flat,
        compute_edges,
        alpha,
        exact_color_entry,
        nearest_color_entry,
        format,
        compress,
        tile_size,
        bigtiff,
        !co_keys.is_empty(),
        kernel_version,
        max_memory_mib,
    )?;
    let has_dst = !dst.is_empty();

    if has_dst {
        let options = write_options(format, compress, tile_size, bigtiff, co_keys, co_vals)?;
        let mut lazy = r.to_lazy_handle()?;
        match product {
            Some(p) => dem_to_path(&mut lazy, p, &o, dst, &options).map_err(to_err)?,
            None => {
                let text = read_color_file(color_file)?;
                let map = ColorMap::parse_lazy(&text, &mut lazy, o.band, None, o.max_memory_mib).map_err(to_err)?;
                color_relief_to_path(&mut lazy, &map, &o, dst, &options).map_err(to_err)?;
            }
        }
        drop(lazy);
        return TrRast::open_path(dst, true);
    }
    let out_ds = r.dispatch(
        |ds| {
            match product {
                Some(p) => dem(ds, p, &o),
                None => {
                    let text = read_color_file(color_file)?;
                    ColorMap::parse(&text, ds, o.band, None).and_then(|m| color_relief(ds, &m, &o))
                }
            }
            .map_err(to_err)
        },
        |g| {
            match product {
                Some(p) => dem_lazy(g, p, &o),
                None => {
                    let text = read_color_file(color_file)?;
                    ColorMap::parse_lazy(&text, g, o.band, None, o.max_memory_mib).and_then(|m| color_relief_lazy(g, &m, &o))
                }
            }
            .map_err(to_err)
        },
    )?;
    Ok(TrRast::from_dataset(out_ds))
}

// Fill holes in a raster band using GDAL's four-quadrant search (`terrio::ops::fill_nodata`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_fill_nodata_impl(
    r: &TrRast,
    dst: &str,
    band: i32,
    max_distance: f64,
    interpolation: &str,
    smoothing_iterations: i32,
    format: &str,
    compress: &str,
    tile_size: i32,
    bigtiff: bool,
    co_keys: StringSexp,
    co_vals: StringSexp,
    mask: Option<&TrRast>,
) -> savvy::Result<TrRast> {
    if band <= 0 {
        return Err(savvy::Error::new("`band` must be >= 1"));
    }
    if !max_distance.is_finite() || max_distance < 0.0 {
        return Err(savvy::Error::new("`max_distance` must be finite and non-negative"));
    }
    if smoothing_iterations < 0 {
        return Err(savvy::Error::new("`smoothing_iterations` must be >= 0"));
    }
    let interpolation = Interpolation::parse(interpolation).map_err(to_err)?;

    let has_dst = !dst.is_empty();
    if !has_dst && (!format.is_empty() || !compress.is_empty() || tile_size > 0 || bigtiff || !co_keys.is_empty()) {
        return Err(savvy::Error::new("`format`, `compress`, `tile_size`, `bigtiff` and `options` apply when `dst` is given"));
    }
    if format.trim().eq_ignore_ascii_case("VRT") || dst.to_ascii_lowercase().ends_with(".vrt") {
        return Err(savvy::Error::new("a VRT output is not supported by `tr_fill_nodata()`"));
    }
    let wo = if has_dst { Some(write_options(format, compress, tile_size, bigtiff, co_keys, co_vals)?) } else { None };

    let (_, cols, rows, _) = r.grid_metadata()?;
    // Compute mask bytes before dispatching `r` so `r` and `mask` never hold Mutex locks
    // simultaneously (including when `mask` is the same `TrRast` as `r`).
    let mask_bytes = match mask {
        Some(m) => Some(m.dispatch(|ds| raster_mask(ds, cols, rows).map_err(to_err), |g| raster_mask_lazy(g, cols, rows).map_err(to_err))?),
        None => None,
    };
    let opts = FillNodataOptions {
        band: band as usize,
        mask: mask_bytes.as_deref(),
        max_distance,
        interpolation,
        smoothing_iterations: smoothing_iterations as usize,
    };
    let out = r.dispatch(|ds| fill_nodata(ds, &opts).map_err(to_err), |g| fill_nodata_lazy(g, &opts).map_err(to_err))?;

    if let Some(mut wo) = wo {
        r.dispatch(
            |_| Ok(()),
            |g| {
                g.keep_source_mask(&mut wo, dst);
                Ok(())
            },
        )?;
        if let Some(m) = mask {
            m.dispatch(
                |_| Ok(()),
                |g| {
                    g.keep_source_mask(&mut wo, dst);
                    Ok(())
                },
            )?;
        }
        let msk_sidecar = format!("{dst}.msk");
        if std::path::Path::new(&msk_sidecar).is_file() {
            let driver = wo.driver.or_else(|| terrio::formats::RasterDriver::for_extension(dst));
            let is_tiff = matches!(driver, Some(terrio::formats::RasterDriver::GTiff | terrio::formats::RasterDriver::Cog));
            let sidecar_remains = wo.keep_mask_sidecar || !std::path::Path::new(dst).exists() || !is_tiff;
            if sidecar_remains {
                if !is_tiff {
                    return Err(savvy::Error::new(
                        "cannot write `dst` beside a retained `.msk` sidecar in a format without internal masks",
                    ));
                }
                let vals = out
                    .read_window_f64(
                        Window::full(out.raster.cols, out.raster.rows),
                        &terrio::FloatReadOptions { bands: vec![1], overview: None, unscale: false },
                    )
                    .map_err(to_err)?;
                wo.mask = Some(vals.into_iter().map(|v| if v.is_nan() { 0u8 } else { 255u8 }).collect());
            }
        }
        terrio::write_raster_dataset(&out, dst, &wo).map_err(to_err)?;
        return TrRast::open_path(dst, true);
    }
    Ok(TrRast::from_dataset(out))
}

// Fill the missing pixels of a band from all its valid ones (`terrio::ops::interpolate_na`).
#[savvy]
pub fn tr_interpolate_na_impl(r: &TrRast, method: &str, band: i32, nan_missing: bool, mask: Option<&TrRast>) -> savvy::Result<TrRast> {
    if band <= 0 {
        return Err(savvy::Error::new("`band` must be >= 1"));
    }
    let band = band as usize;
    let method = InterpolateNaMethod::parse(method).map_err(to_err)?;
    let (_, cols, rows, _) = r.grid_metadata()?;
    let mask = mask.map(|m| raster_mask(&m.materialize_dataset()?, cols, rows).map_err(to_err)).transpose()?;
    let fill = |ds: &terrio::RasterDataset, band, own: Option<&[u8]>| {
        interpolate_na(ds, &InterpolateNaOptions { band, mask: mask.as_deref().or(own), method, nan_missing }).map_err(to_err)
    };
    let out = r.dispatch(
        |ds| fill(ds, band, None),
        |g| {
            // One plane read alone would pass for a real band.
            if g.is_complex() {
                return Err(savvy::Error::new("interpolate_na requires real-valued bands"));
            }
            let window = Window::full(cols, rows);
            // Only the band to fill is read, and it becomes band 1.
            let ds = g.read_window(window, &WindowOptions { bands: vec![band], overview: None }).map_err(to_err)?;
            let own = if mask.is_none() { g.read_mask(window, None).map_err(to_err)? } else { None };
            fill(&ds, 1, own.as_deref())
        },
    )?;
    Ok(TrRast::from_dataset(out))
}

fn opt_scalar_f64(v: RealSexp, name: &str) -> savvy::Result<Option<f64>> {
    if v.is_empty() {
        return Ok(None);
    }
    if v.len() != 1 {
        return Err(savvy::Error::new(format!("`{name}` must be NULL or length 1")));
    }
    let val = v.as_slice()[0];
    if val.is_na() { Ok(None) } else { Ok(Some(val)) }
}

// Extract contour lines or polygons from a raster band (`terrio::ops::contour::contour_lazy`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_contour_impl(
    r: &TrRast,
    band: i32,
    interval: RealSexp,
    offset: f64,
    exp_base: RealSexp,
    levels: StringSexp,
    nodata: RealSexp,
    ignore_nodata: bool,
    with_z: bool,
    field_name: &str,
    polygons: bool,
    min_field_name: &str,
    max_field_name: &str,
    layer_name: &str,
) -> savvy::Result<TrVect> {
    if band <= 0 {
        return Err(savvy::Error::new("`band` must be >= 1"));
    }
    let mut parsed_levels = Vec::with_capacity(levels.len());
    for lv in levels.iter() {
        let trimmed = lv.trim();
        let v = parse_level(trimmed).map_err(to_err)?;
        if !trimmed.eq_ignore_ascii_case("min") && !trimmed.eq_ignore_ascii_case("max") && !v.is_finite() {
            return Err(savvy::Error::new(format!("invalid contour level '{lv}'")));
        }
        parsed_levels.push(v);
    }
    let opts = ContourOptions {
        band: band as usize,
        interval: opt_scalar_f64(interval, "interval")?,
        offset,
        exp_base: opt_scalar_f64(exp_base, "exp_base")?,
        levels: parsed_levels,
        nodata: opt_scalar_f64(nodata, "nodata")?,
        ignore_nodata,
        with_z,
        field_name: field_name.into(),
        polygons,
        min_field_name: min_field_name.into(),
        max_field_name: max_field_name.into(),
        layer_name: layer_name.into(),
    };
    let mut lazy = r.to_lazy_handle()?;
    let layer = contour_lazy(&mut lazy, &opts).map_err(to_err)?;
    Ok(TrVect::from_layer(layer, VectorDriver::GeoJSON))
}

// Convert connected equal-valued raster regions into polygons (`terrio::ops::polygonize`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_polygonize_impl(
    r: &TrRast,
    dst: &str,
    band: i32,
    field_name: &str,
    layer_name: &str,
    connectedness: i32,
    ignore_nodata: bool,
    format: &str,
    co_keys: StringSexp,
    co_vals: StringSexp,
    append: bool,
    overwrite: bool,
    mask: Option<&TrRast>,
) -> savvy::Result<TrVect> {
    if band <= 0 {
        return Err(savvy::Error::new("`band` must be >= 1"));
    }
    if connectedness != 4 && connectedness != 8 {
        return Err(savvy::Error::new("`connectedness` must be 4 or 8"));
    }
    if field_name.trim().is_empty() {
        return Err(savvy::Error::new("`field_name` must be non-empty"));
    }
    if append && overwrite {
        return Err(savvy::Error::new("`append` and `overwrite` cannot both be TRUE"));
    }

    let has_dst = !dst.is_empty();
    if !has_dst && (!format.is_empty() || !co_keys.is_empty() || append || overwrite) {
        return Err(savvy::Error::new("`format`, `options`, `append` and `overwrite` apply when `dst` is given"));
    }
    let write_cfg = if has_dst {
        let driver = parse_vector_driver(format)?;
        if co_keys.len() != co_vals.len() {
            return Err(savvy::Error::new("`options` keys and values must have equal length"));
        }
        let mut vwo = VectorWriteOptions { driver, ..Default::default() };
        vwo.set_creation_options(dst, co_keys.iter().zip(co_vals.iter())).map_err(to_err)?;
        let mode = if append {
            WriteMode::Append
        } else if overwrite {
            WriteMode::Overwrite
        } else {
            WriteMode::Create
        };
        Some((vwo, mode))
    } else {
        None
    };

    // Materialize `mask` before `r` so `r` and `mask` never hold Mutex locks simultaneously
    // (including when `mask` is the same `TrRast` as `r`).
    let mask_ds = match mask {
        Some(m) => Some(m.dispatch(
            |ds| {
                if ds.complex {
                    return Err(savvy::Error::new("the mask raster must be real-valued"));
                }
                Ok(ds.clone())
            },
            |g| {
                if g.is_complex() {
                    return Err(savvy::Error::new("the mask raster must be real-valued"));
                }
                g.read_window(Window::full(g.width(), g.height()), &WindowOptions { bands: vec![1], overview: None }).map_err(to_err)
            },
        )?),
        None => None,
    };

    let src_ds = r.materialize_dataset()?;
    if src_ds.complex {
        return Err(savvy::Error::new("polygonize requires real-valued bands"));
    }

    let resolved_layer = if !layer_name.is_empty() {
        layer_name.to_string()
    } else if has_dst {
        std::path::Path::new(dst).file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or("polygonized").to_string()
    } else {
        "polygonized".to_string()
    };

    let opts = PolygonizeOptions {
        band: (band - 1) as usize,
        field_name: field_name.to_string(),
        layer_name: resolved_layer,
        connectedness8: connectedness == 8,
        ignore_nodata,
        mask: mask_ds,
    };
    let layer = polygonize(&src_ds, &opts).map_err(to_err)?;
    if let Some((vwo, mode)) = write_cfg {
        write_vector_with_mode(std::slice::from_ref(&layer), dst, &vwo, mode).map_err(to_err)?;
        let out_driver = vwo.driver.or_else(|| VectorDriver::for_extension(dst)).unwrap_or(VectorDriver::GeoJSON);
        return Ok(TrVect::from_layer(layer, out_driver));
    }
    Ok(TrVect::from_layer(layer, VectorDriver::GeoJSON))
}

// Burn vector geometries into a raster (`terrio::ops::rasterize::{rasterize, rasterize_on}`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_rasterize_impl(
    v: &TrVect,
    burn: RealSexp,
    attribute: &str,
    where_clause: &str,
    res: RealSexp,
    extent: RealSexp,
    size: IntegerSexp,
    target_aligned_pixels: bool,
    datatype: &str,
    init: RealSexp,
    nodata: RealSexp,
    all_touched: bool,
    add: bool,
    crs: &str,
    layers: StringSexp,
    like: Option<&TrRast>,
    background: Option<&TrRast>,
) -> savvy::Result<TrRast> {
    let burn_values: Vec<f64> = burn.iter().copied().collect();
    let attribute = if attribute.is_empty() { None } else { Some(attribute.to_string()) };
    if burn_values.is_empty() && attribute.is_none() {
        return Err(savvy::Error::new("give `burn` or `attribute`"));
    }

    let resolution = if res.is_empty() {
        None
    } else if res.len() == 1 {
        let s = res.as_slice()[0];
        Some((s, s))
    } else if res.len() == 2 {
        let s = res.as_slice();
        Some((s[0], s[1]))
    } else {
        return Err(savvy::Error::new("`res` must have length 1 or 2"));
    };

    let extent = if extent.is_empty() {
        None
    } else if extent.len() == 4 {
        let e = extent.as_slice();
        Some((e[0], e[2], e[1], e[3]))
    } else {
        return Err(savvy::Error::new("`ext` must have length 4"));
    };

    let size = if size.is_empty() {
        None
    } else if size.len() == 2 {
        let sz = size.as_slice();
        if sz[0] < 0 || sz[1] < 0 {
            return Err(savvy::Error::new("`size` dimensions must be non-negative"));
        }
        Some((sz[0] as usize, sz[1] as usize))
    } else {
        return Err(savvy::Error::new("`size` must have length 2"));
    };

    let assign_srs = parse_srs_opt(crs)?;
    let grid = match like {
        Some(r) => {
            let (geo_transform, cols, rows, template_crs) = r.grid_metadata()?;
            Some(Grid { geo_transform, cols, rows, crs: assign_srs.clone().unwrap_or(template_crs) })
        }
        None => None,
    };

    let data_type = if datatype.is_empty() {
        None
    } else {
        Some(DataType::from_str(datatype).ok_or_else(|| savvy::Error::new(format!("unknown data type '{datatype}'")))?)
    };

    let init_values: Vec<f64> = init.iter().copied().collect();
    let bg_ds = background.map(TrRast::materialize_dataset).transpose()?;
    let target_dtype = match &bg_ds {
        Some(ds) => ds.raster.data_type,
        None => data_type.unwrap_or(DataType::F64),
    };
    if !matches!(target_dtype, DataType::F32 | DataType::F64) {
        if burn_values.iter().any(|v| v.is_nan()) {
            return Err(savvy::Error::new("`burn` cannot contain `NaN` for an integer datatype"));
        }
        if bg_ds.is_none() && init_values.iter().any(|v| v.is_nan()) {
            return Err(savvy::Error::new("`init` cannot contain `NaN` for an integer datatype"));
        }
    }

    let opts = RasterizeOptions {
        burn_values,
        attribute,
        where_clause: if where_clause.is_empty() { None } else { Some(where_clause.to_string()) },
        resolution,
        size,
        extent,
        target_aligned: target_aligned_pixels,
        grid,
        data_type,
        init: init_values,
        nodata: opt_scalar_f64(nodata, "nodata")?,
        all_touched,
        merge: if add { MergeAlg::Add } else { MergeAlg::Replace },
        assign_srs,
    };

    let out = if layers.is_empty() {
        let single = std::slice::from_ref(v.active_layer()?);
        match &bg_ds {
            Some(bg) => rasterize_on(bg, single, &opts).map_err(to_err)?,
            None => rasterize(single, &opts).map_err(to_err)?,
        }
    } else {
        let selected = layers.iter().map(|name| v.layer_by_name(name).cloned()).collect::<savvy::Result<Vec<_>>>()?;
        match &bg_ds {
            Some(bg) => rasterize_on(bg, &selected, &opts).map_err(to_err)?,
            None => rasterize(&selected, &opts).map_err(to_err)?,
        }
    };
    Ok(TrRast::from_dataset(out))
}

fn sample_band_list(info: &PixelInfo, display_names: &[String], unscale: bool, missing: Option<&[bool]>) -> savvy::Result<OwnedListSexp> {
    let n_rows = missing.map_or(info.locations.len(), <[bool]>::len);
    let mut band_list = OwnedListSexp::new(info.bands.len(), true)?;
    for (j, &b1) in info.bands.iter().enumerate() {
        let fallback;
        let col_name = match b1.checked_sub(1).and_then(|idx| display_names.get(idx)) {
            Some(s) if !s.is_empty() => s.as_str(),
            _ => {
                fallback = format!("lyr.{b1}");
                fallback.as_str()
            }
        };
        let mut col = OwnedRealSexp::new(n_rows)?;
        match missing {
            None => {
                for (i, loc) in info.locations.iter().enumerate() {
                    let val = loc.bands.get(j).and_then(|bv| if unscale { bv.unscaled } else { bv.value });
                    match val {
                        Some(val) if !val.is_nan() => col.set_elt(i, val)?,
                        _ => col.set_na(i)?,
                    }
                }
            }
            Some(missing) => {
                let mut loc_idx = 0usize;
                for (row, &is_na) in missing.iter().enumerate() {
                    if is_na {
                        col.set_na(row)?;
                    } else {
                        let val = info
                            .locations
                            .get(loc_idx)
                            .and_then(|loc| loc.bands.get(j))
                            .and_then(|bv| if unscale { bv.unscaled } else { bv.value });
                        loc_idx += 1;
                        match val {
                            Some(val) if !val.is_nan() => col.set_elt(row, val)?,
                            _ => col.set_na(row)?,
                        }
                    }
                }
            }
        }
        band_list.set_name_and_value(j, col_name, col)?;
    }
    Ok(band_list)
}

// Query raster pixel values at coordinate positions or vector geometries
// (`terrio::ops::pixel_info::{pixel_info, pixel_info_layer}`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_sample_impl(
    r: &TrRast,
    x: RealSexp,
    y: RealSexp,
    position_crs: &str,
    resampling: &str,
    bands: IntegerSexp,
    overview: i32,
    unscale: bool,
    bind: bool,
    use_bit64: bool,
    v: Option<&TrVect>,
) -> savvy::Result<Sexp> {
    let mut band_vec = Vec::with_capacity(bands.len());
    for &b in bands.iter() {
        if b.is_na() || b <= 0 {
            return Err(savvy::Error::new("`bands` must contain 1-based integers >= 1"));
        }
        band_vec.push(b as usize);
    }
    let ov = if overview >= 0 {
        Some(overview as usize)
    } else if overview == -1 {
        None
    } else {
        return Err(savvy::Error::new("`overview` must be >= 0"));
    };
    let resampling = Resampling::parse(resampling).map_err(to_err)?;
    let pos_crs = if position_crs.trim().is_empty() { None } else { Some(PositionCrs::parse(position_crs).map_err(to_err)?) };
    let opts = PixelInfoOptions {
        bands: band_vec,
        overview: ov,
        position_crs: pos_crs,
        resampling,
        promote_pixel_value_to_z: false,
        include_fields: if v.is_some() && bind { IncludeFields::All } else { IncludeFields::None },
    };

    let display_names = r.display_names()?;
    let mut lazy = r.to_lazy_handle()?;

    if let Some(vect) = v {
        let info = pixel_info_layer(&mut lazy, vect.active_layer()?, &opts).map_err(to_err)?;
        let band_list = sample_band_list(&info, &display_names, unscale, None)?;
        let mut out = OwnedListSexp::new(if bind { 2 } else { 1 }, true)?;
        out.set_name_and_value(0, "bands", band_list)?;
        if bind {
            let mut attr_layer = terrio::Layer::new("sample_attrs");
            for f in &info.fields {
                attr_layer.add_field(f.clone());
            }
            attr_layer.features = info
                .locations
                .into_iter()
                .enumerate()
                .map(|(i, loc)| terrio::Feature { fid: i as u64 + 1, geometry: None, attributes: loc.attributes })
                .collect();
            let attrs = layer_attributes_to_owned_list(&attr_layer, use_bit64)?;
            out.set_name_and_value(1, "attrs", attrs)?;
        }
        return Ok(out.into());
    }

    if x.len() != y.len() {
        return Err(savvy::Error::new("`x` and `y` must have equal length"));
    }
    let n_rows = x.len();
    let mut missing = Vec::with_capacity(n_rows);
    let mut positions = Vec::with_capacity(n_rows);
    for (&xi, &yi) in x.iter().zip(y.iter()) {
        if xi.is_na() || yi.is_na() || xi.is_nan() || yi.is_nan() {
            missing.push(true);
        } else {
            missing.push(false);
            positions.push(Position::new(xi, yi));
        }
    }
    let info = pixel_info(&mut lazy, &positions, &opts).map_err(to_err)?;
    let band_list = sample_band_list(&info, &display_names, unscale, Some(&missing))?;
    let mut out = OwnedListSexp::new(1, true)?;
    out.set_name_and_value(0, "bands", band_list)?;
    Ok(out.into())
}

// Drain pending core warnings so R can surface them via `warning(..., call. = FALSE)`.
#[savvy]
pub fn tr_take_warnings_impl() -> savvy::Result<Sexp> {
    let msgs = terrio::warnings::take();
    let mut out = OwnedStringSexp::new(msgs.len())?;
    for (i, m) in msgs.iter().enumerate() {
        out.set_elt(i, m)?;
    }
    Ok(out.into())
}

fn opt_non_empty(s: &str) -> Option<String> {
    if s.trim().is_empty() { None } else { Some(s.to_string()) }
}

// Clip vector features to a bbox, polygon geometry, or vector/raster template
// (`terrio::ops::vector_clip::clip`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_clip_vector_impl(
    src_str: &str,
    ext: RealSexp,
    geometry_text: &str,
    like_str: &str,
    like_vect_active_only: bool,
    crs: &str,
    layer: &str,
    like_layer: &str,
    like_where: &str,
    like_sql: &str,
    src_vect: Option<&TrVect>,
    geometry_vect: Option<&TrVect>,
    like_vect: Option<&TrVect>,
    like_rast: Option<&TrRast>,
) -> savvy::Result<TrVect> {
    let _ = terrio::warnings::take();

    let has_ext = !ext.is_empty();
    let has_geom = !geometry_text.trim().is_empty() || geometry_vect.is_some();
    let has_like = !like_str.trim().is_empty() || like_vect.is_some() || like_rast.is_some();
    if usize::from(has_ext) + usize::from(has_geom) + usize::from(has_like) != 1 {
        return Err(savvy::Error::new("Provide exactly one of `ext`, `geometry`, or `like`"));
    }

    let like_layer_opt = opt_non_empty(like_layer);
    let like_where_opt = opt_non_empty(like_where);
    let like_sql_opt = opt_non_empty(like_sql);
    if !has_like && (like_layer_opt.is_some() || like_where_opt.is_some() || like_sql_opt.is_some()) {
        return Err(savvy::Error::new("`like_layer`, `like_where`, and `like_sql` require `like`"));
    }
    let crs_opt = if crs.trim().is_empty() {
        None
    } else {
        if has_like {
            return Err(savvy::Error::new("`crs` applies only to `ext` or `geometry`"));
        }
        Some(SpatialRef::parse_literal(crs.trim()).map_err(to_err)?)
    };

    let template = ClipTemplateOptions { layer: like_layer_opt, where_clause: like_where_opt, sql: like_sql_opt };

    let region = if has_ext {
        if ext.len() != 4 {
            return Err(savvy::Error::new("`ext` must have 4 coordinates"));
        }
        let e = ext.as_slice();
        // R `.ext_internal()` uses `[xmin, xmax, ymin, ymax]`; `ClipRegion::bbox` expects `[xmin, ymin, xmax, ymax]`.
        ClipRegion::bbox([e[0], e[2], e[1], e[3]], crs_opt).map_err(to_err)?
    } else if !geometry_text.trim().is_empty() {
        ClipRegion::parse(geometry_text, crs_opt).map_err(to_err)?
    } else if let Some(gv) = geometry_vect {
        let lyr = gv.active_layer()?;
        if lyr.features.len() != 1 {
            return Err(savvy::Error::new("`geometry` must contain exactly one polygonal feature"));
        }
        let Some(g) = &lyr.features[0].geometry else {
            return Err(savvy::Error::new("null clip geometry"));
        };
        if !matches!(g, terrio::Geometry::Polygon { .. } | terrio::Geometry::MultiPolygon(_)) {
            return Err(savvy::Error::new("`geometry` must contain a polygon or multipolygon feature"));
        }
        let mut r = ClipRegion::from_layer(lyr).map_err(to_err)?;
        if let Some(given_crs) = crs_opt {
            match &r.crs {
                Some(existing_crs) if !existing_crs.same_as(&given_crs) => {
                    return Err(savvy::Error::new(
                        "`geometry` already carries a different CRS than `crs`; omit `crs` or transform `geometry` with `tr_to_crs()`",
                    ));
                }
                None => r.crs = Some(given_crs),
                Some(_) => {}
            }
        }
        r
    } else if let Some(lr) = like_rast {
        if template.layer.is_some() || template.where_clause.is_some() || template.sql.is_some() {
            return Err(savvy::Error::new("`like_layer`, `like_where`, and `like_sql` require a vector template"));
        }
        let header = lr.to_lazy_handle()?.header();
        ClipRegion::from_raster(&header).map_err(to_err)?
    } else if !like_str.trim().is_empty() {
        let trimmed = like_str.trim_start();
        if trimmed.starts_with('{') && !std::path::Path::new(like_str).is_file() {
            let ds =
                terrio::memory::open_vector_bytes(like_str.as_bytes().to_vec(), "template.geojson", &Default::default()).map_err(to_err)?;
            ClipRegion::from_layers(&ds.layers, &template).map_err(to_err)?
        } else if terrio::memory::is_geometry_text(like_str) && !std::path::Path::new(like_str).is_file() {
            let lyr = terrio::memory::parse_geometry_text(like_str, "template").map_err(to_err)?;
            ClipRegion::from_layers(std::slice::from_ref(&lyr), &template).map_err(to_err)?
        } else {
            ClipRegion::from_path(like_str, &template).map_err(to_err)?
        }
    } else if let Some(lv) = like_vect {
        if like_vect_active_only && template.layer.is_none() {
            ClipRegion::from_layers(std::slice::from_ref(lv.active_layer()?), &template).map_err(to_err)?
        } else {
            ClipRegion::from_layers(&lv.ds.layers, &template).map_err(to_err)?
        }
    } else {
        return Err(savvy::Error::new("Provide exactly one of `ext`, `geometry`, or `like`"));
    };

    let layer_opt = opt_non_empty(layer);
    let owned_layer;
    let input_layer = if let Some(sv) = src_vect {
        sv.active_layer()?
    } else if !src_str.trim().is_empty() {
        let trimmed = src_str.trim_start();
        if trimmed.starts_with('{') && !std::path::Path::new(src_str).is_file() {
            let mut layers = terrio::memory::open_vector_bytes(src_str.as_bytes().to_vec(), "input.geojson", &Default::default())
                .map_err(to_err)?
                .layers;
            if let Some(name) = layer_opt {
                layers = select_layers(layers, &[name]).map_err(to_err)?;
            }
            if layers.len() != 1 {
                return Err(savvy::Error::new("`tr_clip_vector()` needs one input layer; select it with `layer`"));
            }
            owned_layer = layers.remove(0);
            &owned_layer
        } else if terrio::memory::is_geometry_text(src_str) && !std::path::Path::new(src_str).is_file() {
            let lyr = terrio::memory::parse_geometry_text(src_str, "layer").map_err(to_err)?;
            if let Some(name) = layer_opt
                && lyr.name != name
            {
                return Err(savvy::Error::new(format!("Layer '{name}' not found")));
            }
            owned_layer = lyr;
            &owned_layer
        } else {
            let mut layers = open_vector_layers(
                src_str,
                &terrio::VectorOpenOptions {
                    layers: layer_opt.into_iter().collect(),
                    spatial_filter: region.input_filter(src_str),
                    ..Default::default()
                },
            )
            .map_err(to_err)?;
            if layers.len() != 1 {
                return Err(savvy::Error::new("`tr_clip_vector()` needs one input layer; select it with `layer`"));
            }
            owned_layer = layers.remove(0);
            &owned_layer
        }
    } else {
        return Err(savvy::Error::new("`x` must be a `terrio_vect` or vector path, URL, or GeoJSON string"));
    };

    let out = clip_vector(input_layer, &region).map_err(to_err)?;
    Ok(TrVect::from_layer(out, VectorDriver::GeoJSON))
}

fn stores_pixels_exactly(write: &RasterWriteOptions) -> bool {
    const LOSSLESS: [&str; 9] = ["NONE", "DEFLATE", "ZIP", "LZW", "ZSTD", "PACKBITS", "LERC", "LERC_DEFLATE", "LERC_ZSTD"];
    const NEUTRAL: [&str; 14] = [
        "TILED",
        "BLOCKXSIZE",
        "BLOCKYSIZE",
        "BLOCKSIZE",
        "BIGTIFF",
        "PREDICTOR",
        "ZLEVEL",
        "ZSTD_LEVEL",
        "NUM_THREADS",
        "INTERLEAVE",
        "OVERVIEWS",
        "OVERVIEW_RESAMPLING",
        "RESAMPLING",
        "SPARSE_OK",
    ];
    let lossless = |name: &str| LOSSLESS.contains(&name.to_ascii_uppercase().as_str());
    write.compression.as_deref().is_none_or(lossless)
        && write.creation_options.iter().all(|(key, value)| {
            let key = key.to_ascii_uppercase();
            if key == "COMPRESS" { lossless(value) } else { NEUTRAL.contains(&key.as_str()) }
        })
}

fn writes_by_strips(path: &str, write: &RasterWriteOptions) -> bool {
    let name = path.to_ascii_lowercase();
    let readable = terrio::formats::allowed_drivers(Some(terrio::formats::Kind::Raster))
        .is_none_or(|list| list.iter().any(|d| terrio::formats::canonical_driver_name(d) == "GTIFF"));
    readable
        && matches!(write.driver.or_else(|| RasterDriver::for_extension(path)), Some(RasterDriver::GTiff | RasterDriver::Cog))
        && stores_pixels_exactly(write)
        && (name.ends_with(".tif") || name.ends_with(".tiff"))
        && output_survives_a_failed_mosaic(path)
}

enum MosaicInput {
    Path(String),
    Rast { lazy: Box<terrio::LazyRaster>, source_path: Option<String>, stream_path: Option<String> },
}

// Raster mosaic (`terrio::ops::mosaic::{build_vrt, mosaic, mosaic_to_path}`).
// Inputs are added via `add_path` / `add_rast`, then mosaicked in `run`.
#[savvy]
pub struct TrMosaicPlan {
    inputs: Vec<MosaicInput>,
}

#[savvy]
impl TrMosaicPlan {
    pub fn new() -> savvy::Result<Self> {
        Ok(Self { inputs: Vec::new() })
    }

    pub fn add_path(&mut self, path: &str) -> savvy::Result<()> {
        if path.trim().is_empty() {
            return Err(savvy::Error::new("source paths cannot be empty"));
        }
        self.inputs.push(MosaicInput::Path(path.to_string()));
        Ok(())
    }

    pub fn add_rast(&mut self, r: &TrRast, allow_path: bool) -> savvy::Result<()> {
        let source_path = if allow_path { r.source_path().map(str::to_string) } else { None };
        let stream_path = if allow_path { r.stream_source_path().map(str::to_string) } else { None };
        let lazy = r.to_lazy_handle()?;
        self.inputs.push(MosaicInput::Rast { lazy: Box::new(lazy), source_path, stream_path });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &mut self,
        dst: &str,
        resolution: &str,
        res: RealSexp,
        extent: RealSexp,
        ext_crs: &str,
        target_aligned_pixels: bool,
        separate: bool,
        bands: IntegerSexp,
        nodata: &str,
        src_nodata: &str,
        dst_nodata: &str,
        resampling: &str,
        dst_crs: &str,
        format: &str,
        compress: &str,
        tile_size: i32,
        bigtiff: bool,
        co_keys: StringSexp,
        co_vals: StringSexp,
    ) -> savvy::Result<TrRast> {
        let _ = terrio::warnings::take();
        if self.inputs.is_empty() {
            return Err(savvy::Error::new("`x` must contain at least one source raster"));
        }

        let resolution = if !res.is_empty() {
            let s = res.as_slice();
            match s.len() {
                1 => ResolutionStrategy::User(s[0], s[0]),
                2 => ResolutionStrategy::User(s[0], s[1]),
                _ => return Err(savvy::Error::new("`res` must have length 1 or 2")),
            }
        } else {
            ResolutionStrategy::parse(resolution).map_err(to_err)?
        };

        let ext_opt = if extent.is_empty() {
            None
        } else if extent.len() == 4 {
            let e = extent.as_slice();
            Some((e[0], e[2], e[1], e[3]))
        } else {
            return Err(savvy::Error::new("`ext` must be length 4 `c(xmin, xmax, ymin, ymax)`"));
        };

        let mut band_vec = Vec::with_capacity(bands.len());
        for &b in bands.iter() {
            if b.is_na() || b < 1 {
                return Err(savvy::Error::new("`bands` must contain 1-based integers >= 1"));
            }
            band_vec.push(b as usize);
        }

        let base_nd = if nodata.is_empty() { None } else { Some(Nodata::parse(nodata).map_err(to_err)?) };
        let pick_nd = |s: &str| -> savvy::Result<Nodata> {
            if !s.is_empty() {
                Nodata::parse(s).map_err(to_err)
            } else if let Some(nd) = &base_nd {
                Ok(nd.clone())
            } else {
                Ok(Nodata::Auto)
            }
        };

        let ext_srs = parse_srs_opt(ext_crs)?;
        let o = MosaicOptions {
            resolution,
            extent: ext_opt,
            target_aligned_pixels,
            separate,
            bands: band_vec,
            src_nodata: pick_nd(src_nodata)?,
            dst_nodata: pick_nd(dst_nodata)?,
            resampling: Resampling::parse(resampling).map_err(to_err)?,
            dst_srs: parse_srs_opt(dst_crs)?,
        };

        if let (Some(ext_s), Some(dst_s)) = (&ext_srs, &o.dst_srs)
            && !ext_s.is_unknown()
            && !dst_s.is_unknown()
            && !ext_s.same_as(dst_s)
        {
            return Err(savvy::Error::new("`ext`'s CRS differs from `dst_crs`; transform `ext` first"));
        }

        let has_dst = !dst.is_empty();
        if !has_dst && (!format.is_empty() || !compress.is_empty() || tile_size > 0 || bigtiff || !co_keys.is_empty()) {
            return Err(savvy::Error::new("`format`, `compress`, `tile_size`, `bigtiff` and `options` apply when `dst` is given"));
        }
        if has_dst {
            terrio::__private::ensure_vrt_local_output(dst, (!format.trim().is_empty()).then_some(format.trim())).map_err(to_err)?;
        }

        let drv_opt = crate::adapter::parse_raster_driver(format)?;
        let has_vrt_suffix = {
            let check = |s: &str| {
                let trimmed = s.trim_end_matches(['/', '\\']);
                trimmed.len() >= 4 && trimmed.as_bytes()[trimmed.len() - 4..].eq_ignore_ascii_case(b".vrt")
            };
            has_dst && (check(dst) || check(dst.split(['?', '#']).next().unwrap_or(dst)))
        };
        if let Some(d) = drv_opt
            && has_dst
        {
            if has_vrt_suffix && d != RasterDriver::VRT {
                return Err(savvy::Error::new(
                    "incompatible `dst` extension and `format`: a `.vrt` destination requires `format = \"VRT\"` (or `format = NULL`)",
                ));
            }
            if d == RasterDriver::VRT && RasterDriver::for_extension(dst).is_some_and(|ext_d| ext_d != RasterDriver::VRT) {
                return Err(savvy::Error::new(
                    "incompatible `dst` extension and `format`: `format = \"VRT\"` requires a `.vrt` destination",
                ));
            }
        }
        let is_vrt = match drv_opt {
            Some(d) => d == RasterDriver::VRT,
            None => has_vrt_suffix,
        };

        let check_ext_against_first = |first_crs: &SpatialRef| -> savvy::Result<()> {
            if o.dst_srs.is_none()
                && let Some(ext_s) = &ext_srs
                && !ext_s.is_unknown()
                && !first_crs.is_unknown()
                && !ext_s.same_as(first_crs)
            {
                return Err(savvy::Error::new("`ext`'s CRS differs from the output mosaic's CRS; transform `ext` first"));
            }
            Ok(())
        };

        if is_vrt {
            if !compress.trim().is_empty() || tile_size > 0 || bigtiff || !co_keys.is_empty() {
                return Err(savvy::Error::new("creation options do not apply to a VRT output"));
            }
            let mut verified = Vec::with_capacity(self.inputs.len());
            for inp in &self.inputs {
                match inp {
                    MosaicInput::Path(src_path) => {
                        if src_path == dst || terrio::ops::overwrites(dst, std::slice::from_ref(src_path)) {
                            return Err(savvy::Error::new("a virtual mosaic cannot overwrite one of its sources"));
                        }
                        verified.push((src_path.as_str(), None));
                    }
                    MosaicInput::Rast { lazy, source_path: Some(src_path), .. } => {
                        if src_path == dst || terrio::ops::overwrites(dst, std::slice::from_ref(src_path)) {
                            return Err(savvy::Error::new("a virtual mosaic cannot overwrite one of its sources"));
                        }
                        verified.push((src_path.as_str(), Some(lazy.as_ref())));
                    }
                    MosaicInput::Rast { source_path: None, .. } => {
                        return Err(savvy::Error::new(
                            "a virtual mosaic references its sources: pass file paths/URLs or unmodified path-backed rasters (or pass the original path / write a materialized mosaic)",
                        ));
                    }
                }
            }
            let mut headers = Vec::with_capacity(verified.len());
            for (src_path, lazy_opt) in verified {
                let ds = match lazy_opt {
                    Some(lazy) => lazy.header(),
                    None => terrio::open_raster_lazy_or_whole(src_path).map_err(to_err)?.into_lazy().header(),
                };
                headers.push((src_path.to_string(), ds));
            }
            check_ext_against_first(&headers[0].1.crs())?;
            if let Some(target_srs) = &o.dst_srs
                && !target_srs.is_unknown()
            {
                for (src_path, ds) in &headers {
                    if !ds.crs().is_unknown() && !ds.crs().same_as(target_srs) {
                        return Err(savvy::Error::new(format!(
                            "'{}' is in another CRS ({}, not {target_srs}): reproject it, or write a raster instead of a VRT",
                            terrio::vsi::redact_diagnostic_location(src_path),
                            ds.crs()
                        )));
                    }
                }
            }
            let sources: Vec<MosaicSource> = headers.iter().map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
            let dir = std::path::Path::new(dst).parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
            build_vrt(&sources, &o, Some(dir)).map_err(to_err)?.write(dst).map_err(to_err)?;
            return TrRast::open_path(dst, true);
        }

        let wo = if has_dst { Some(write_options(format, compress, tile_size, bigtiff, co_keys, co_vals)?) } else { None };
        if let Some(wo_ref) = wo.as_ref()
            && writes_by_strips(dst, wo_ref)
        {
            let stream_paths: Option<Vec<String>> = self
                .inputs
                .iter()
                .map(|inp| match inp {
                    MosaicInput::Path(p) => Some(p.clone()),
                    MosaicInput::Rast { stream_path, .. } => stream_path.clone(),
                })
                .collect();
            if let Some(paths) = stream_paths {
                if ext_srs.is_some() && o.dst_srs.is_none() {
                    let first_hdr = terrio::open_raster_lazy_or_whole(&paths[0]).map_err(to_err)?.into_lazy().header();
                    check_ext_against_first(&first_hdr.crs())?;
                }
                mosaic_to_path(&paths, &o, dst, wo_ref).map_err(to_err)?;
                return TrRast::open_path(dst, true);
            }
        }

        let mut loaded = Vec::with_capacity(self.inputs.len());
        for (idx, inp) in self.inputs.iter_mut().enumerate() {
            match inp {
                MosaicInput::Path(p) => loaded.push((p.clone(), terrio::open_raster(p).map_err(to_err)?)),
                MosaicInput::Rast { lazy, source_path, .. } => {
                    let ds = match lazy.dataset() {
                        Some(ds) => ds.clone(),
                        None => lazy.read().map_err(to_err)?,
                    };
                    loaded.push((source_path.clone().unwrap_or_else(|| format!("source_{}", idx + 1)), ds));
                }
            }
        }
        check_ext_against_first(&loaded[0].1.crs())?;
        let sources: Vec<MosaicSource> = loaded.iter().map(|(p, ds)| MosaicSource { path: p.clone(), ds }).collect();
        let out = mosaic(&sources, &o).map_err(to_err)?;
        if let Some(mut wo_val) = wo {
            for inp in &self.inputs {
                match inp {
                    MosaicInput::Path(p) => wo_val.keep_source_mask(dst, std::slice::from_ref(p)),
                    MosaicInput::Rast { lazy, .. } => lazy.keep_source_mask(&mut wo_val, dst),
                }
            }
            terrio::write_raster_dataset(&out, dst, &wo_val).map_err(to_err)?;
            return TrRast::open_path(dst, true);
        }
        Ok(TrRast::from_dataset(out))
    }
}
