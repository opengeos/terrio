// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! GDAL-3.13 conformance geospatial operations (`warp`, `crop`, `project_xy`,
//! `rasterize`, `sample`, `zonal`, `contour`, `dem`).

use savvy::{IntegerSexp, NotAvailableValue, OwnedListSexp, OwnedRealSexp, RealSexp, Sexp, StringSexp, savvy};
use terrio::{
    crs::{SpatialRef, Transformer},
    formats::VectorDriver,
    ops::{
        Resampling,
        contour::{ContourOptions, contour_lazy},
        dem::{DemOptions, DemProduct, GradientAlg, Shading, TriAlg, dem},
        pixel_info::{IncludeFields, PixelInfoOptions, Position, PositionCrs, pixel_info},
        raster_clip::bbox_window,
        rasterize::{Grid, MergeAlg, RasterizeOptions, rasterize, rasterize_on},
        warp::{Cutline, WarpOptions, warp_lazy},
        zonal::{Statistic, ZonalBand, ZonalOptions, ZonalRaster, ZonalSource, ZonalWeight, zonal_stats},
    },
};

use crate::adapter::{parse_srs_opt, to_err};
use crate::rast::{TrRast, set_band_descriptions};
use crate::vect::{TrVect, layer_attributes_to_sexp};

// Reproject, resample, clip, or align a raster (`terrio::ops::warp::warp_lazy`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_warp_impl(
    r: &TrRast,
    dst_crs: &str,
    src_crs: &str,
    res: RealSexp,
    extent: RealSexp,
    size: IntegerSexp,
    method: &str,
    tap: bool,
) -> savvy::Result<TrRast> {
    let resampling = Resampling::parse(method).map_err(to_err)?;
    let explicit_src = parse_srs_opt(src_crs)?;
    let effective_src = if explicit_src.is_some() {
        explicit_src
    } else if r.crs_override.is_some() {
        let s = r.effective_srs()?;
        if s.is_unknown() { None } else { Some(s) }
    } else {
        None
    };
    let mut opts = WarpOptions {
        src_srs: effective_src,
        dst_srs: parse_srs_opt(dst_crs)?,
        resampling,
        target_aligned_pixels: tap,
        ..Default::default()
    };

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

    let mut lazy = r.to_lazy_handle()?;
    let mut ds = warp_lazy(&mut lazy, &opts).map_err(to_err)?;
    if r.names_override.is_some() {
        set_band_descriptions(&mut ds, &r.effective_names()?);
    }
    Ok(TrRast::from_dataset(ds, None))
}

// Crop a raster to `[xmin, xmax, ymin, ymax]` using lazy window reads, with optional polygon masking.
#[savvy]
pub fn tr_crop_bbox_impl(r: &TrRast, ext: RealSexp) -> savvy::Result<TrRast> {
    let e = ext.as_slice();
    if e.len() != 4 {
        return Err(savvy::Error::new("`ext` must have 4 values"));
    }
    // `gdal raster clip --bbox`: snapped outward; the bbox must lie within the raster.
    let (gt, width, height, _) = r.grid_metadata()?;
    let w = bbox_window(&gt, width, height, [e[0], e[2], e[1], e[3]]).map_err(to_err)?;
    let empty_bands = savvy::OwnedIntegerSexp::new(0)?;
    r.read_window(w.x as i32, w.y as i32, w.width as i32, w.height as i32, IntegerSexp::try_from(Sexp::from(empty_bands))?, -1, false)
}

// Crop a raster to a polygon layer's extent (`gdal raster clip --geometry --only-bbox`), or crop
// and mask it to the polygons (`gdalwarp -cutline -crop_to_cutline`).
#[savvy]
pub fn tr_crop_vect_impl(r: &TrRast, v: &TrVect, mask: bool, touches: bool) -> savvy::Result<TrRast> {
    let layer = v.active_layer()?;
    if !mask {
        let r_srs = r.effective_srs()?;
        let v_srs = SpatialRef::from_layer(layer);
        let work = if !r_srs.is_unknown() && !v_srs.is_unknown() && !r_srs.same_as(&v_srs) {
            terrio::vector::reproject_layer(layer, &r_srs).map_err(to_err)?
        } else {
            layer.clone()
        };
        let (min_x, min_y, max_x, max_y) =
            terrio::vector::layer_extent(&work).ok_or_else(|| savvy::Error::new("the vector layer has no geometry"))?;
        let mut ext_sxp = OwnedRealSexp::new(4)?;
        ext_sxp.as_mut_slice().copy_from_slice(&[min_x, max_x, min_y, max_y]);
        return tr_crop_bbox_impl(r, RealSexp::try_from(Sexp::from(ext_sxp))?);
    }
    if touches {
        return Err(savvy::Error::new("`touches = TRUE` is not supported for cutline masks yet"));
    }
    let cutline = Cutline::from_vector(&terrio::VectorDataset::new(vec![layer.clone()], VectorDriver::GeoJSON)).map_err(to_err)?;
    let src_srs = if r.crs_override.is_some() { Some(r.effective_srs()?).filter(|s| !s.is_unknown()) } else { None };
    let opts = WarpOptions { src_srs, cutline: Some(cutline), crop_to_cutline: true, ..Default::default() };
    let mut lazy = r.to_lazy_handle()?;
    let mut ds = warp_lazy(&mut lazy, &opts).map_err(to_err)?;
    if r.names_override.is_some() {
        set_band_descriptions(&mut ds, &r.effective_names()?);
    }
    Ok(TrRast::from_dataset(ds, None))
}

// Project 2D coordinates `(x, y)` from `from_crs` to `to_crs` using pure-Rust `terrio-crs`.
#[savvy]
pub fn tr_project_xy_impl(x: RealSexp, y: RealSexp, from_crs: &str, to_crs: &str) -> savvy::Result<Sexp> {
    if x.len() != y.len() {
        return Err(savvy::Error::new("`x` and `y` must have equal length"));
    }
    let src = SpatialRef::parse(from_crs).map_err(to_err)?;
    let dst = SpatialRef::parse(to_crs).map_err(to_err)?;
    let tx = Transformer::new(&src, &dst).map_err(to_err)?;

    let n = x.len();
    let mut pairs: Vec<(f64, f64)> =
        x.iter().zip(y.iter()).map(|(&xi, &yi)| if xi.is_na() || yi.is_na() { (f64::NAN, f64::NAN) } else { (xi, yi) }).collect();
    tx.transform_slice_or_nan(&mut pairs).map_err(to_err)?;

    let mut out_x = OwnedRealSexp::new(n)?;
    let mut out_y = OwnedRealSexp::new(n)?;
    for (i, (nx, ny)) in pairs.into_iter().enumerate() {
        if nx.is_nan() || ny.is_nan() {
            out_x.set_na(i)?;
            out_y.set_na(i)?;
        } else {
            out_x.set_elt(i, nx)?;
            out_y.set_elt(i, ny)?;
        }
    }

    let mut out = OwnedListSexp::new(2, true)?;
    out.set_name_and_value(0, "x", out_x)?;
    out.set_name_and_value(1, "y", out_y)?;
    Ok(out.into())
}

// Rasterize a `TrVect` onto a template `TrRast` grid (or burn onto an existing raster).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_rasterize_impl(
    v: &TrVect,
    template: &TrRast,
    field: &str,
    burn: f64,
    init: f64,
    has_init: bool,
    nodata: f64,
    has_nodata: bool,
    touches: bool,
    add: bool,
    update: bool,
) -> savvy::Result<TrRast> {
    let layer = v.active_layer()?;
    let (gt, cols, rows, r_srs) = template.grid_metadata()?;
    let grid = Grid { geo_transform: gt, cols, rows, crs: r_srs.clone() };
    let v_srs = SpatialRef::from_layer(layer);
    let work_layer = if !r_srs.is_unknown() && !v_srs.is_unknown() && !r_srs.same_as(&v_srs) {
        terrio::vector::reproject_layer(layer, &r_srs).map_err(to_err)?
    } else {
        layer.clone()
    };

    let attr_opt = if field.trim().is_empty() { None } else { Some(field.to_string()) };
    let burn_vals = if attr_opt.is_some() { Vec::new() } else { vec![burn] };
    let nd_val = if has_nodata { Some(nodata) } else { None };
    let init_vals = if has_init {
        vec![init]
    } else if let Some(nd) = nd_val {
        vec![nd]
    } else {
        vec![0.0]
    };

    let out_ds = if update {
        let opts = RasterizeOptions {
            burn_values: burn_vals,
            attribute: attr_opt,
            grid: None,
            init: Vec::new(),
            nodata: None,
            all_touched: touches,
            merge: if add { MergeAlg::Add } else { MergeAlg::Replace },
            ..Default::default()
        };
        let tmpl_ds = template.materialize_dataset()?;
        rasterize_on(&tmpl_ds, &[work_layer], &opts).map_err(to_err)?
    } else {
        let opts = RasterizeOptions {
            burn_values: burn_vals,
            attribute: attr_opt,
            grid: Some(grid),
            init: init_vals,
            nodata: nd_val,
            all_touched: touches,
            merge: if add { MergeAlg::Add } else { MergeAlg::Replace },
            ..Default::default()
        };
        rasterize(&[work_layer], &opts).map_err(to_err)?
    };
    Ok(TrRast::from_dataset(out_ds, None))
}

// CRS-aware tiled point sampling & kernel interpolation on a lazy or in-memory raster.
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_sample_impl(
    r: &TrRast,
    x: RealSexp,
    y: RealSexp,
    crs: &str,
    method: &str,
    bands: IntegerSexp,
    overview: i32,
    unscale: bool,
) -> savvy::Result<Sexp> {
    if x.len() != y.len() {
        return Err(savvy::Error::new("`x` and `y` must have equal length"));
    }
    let resampling = Resampling::parse(method).map_err(to_err)?;
    let mut band_vec = Vec::new();
    for &b in bands.iter() {
        if b <= 0 {
            return Err(savvy::Error::new("Band indices must be >= 1"));
        }
        band_vec.push(b as usize);
    }
    let ov = if overview >= 0 { Some(overview as usize) } else { None };
    let eff_names = r.effective_names()?;
    let eff_srs = r.effective_srs()?;
    let mut lazy = r.to_lazy_handle()?;
    let total_bands = lazy.band_count();
    let queried_bands: Vec<usize> = if band_vec.is_empty() { (1..=total_bands).collect() } else { band_vec.clone() };

    let (pos_crs, positions): (PositionCrs, Vec<Position>) = if r.crs_override.is_some() && !crs.trim().is_empty() {
        let req_srs = match crs.trim().to_ascii_lowercase().as_str() {
            "wgs84" => SpatialRef::from_epsg(4326).map_err(to_err)?,
            _ => SpatialRef::parse(crs.trim()).map_err(to_err)?,
        };
        if !eff_srs.is_unknown() && !req_srs.same_as(&eff_srs) {
            let tx = Transformer::new(&req_srs, &eff_srs).map_err(to_err)?;
            let mut pairs: Vec<(f64, f64)> =
                x.iter().zip(y.iter()).map(|(&xi, &yi)| if xi.is_na() || yi.is_na() { (f64::NAN, f64::NAN) } else { (xi, yi) }).collect();
            tx.transform_slice_or_nan(&mut pairs).map_err(to_err)?;
            (PositionCrs::Dataset, pairs.into_iter().map(|(px, py)| Position::new(px, py)).collect())
        } else {
            (
                PositionCrs::Dataset,
                x.iter()
                    .zip(y.iter())
                    .map(|(&xi, &yi)| if xi.is_na() || yi.is_na() { Position::new(f64::NAN, f64::NAN) } else { Position::new(xi, yi) })
                    .collect(),
            )
        }
    } else {
        let pc = if crs.trim().is_empty() { PositionCrs::Dataset } else { PositionCrs::parse(crs).map_err(to_err)? };
        let pts = x
            .iter()
            .zip(y.iter())
            .map(|(&xi, &yi)| if xi.is_na() || yi.is_na() { Position::new(f64::NAN, f64::NAN) } else { Position::new(xi, yi) })
            .collect();
        (pc, pts)
    };

    let opts = PixelInfoOptions {
        bands: band_vec,
        overview: ov,
        position_crs: Some(pos_crs),
        resampling,
        promote_pixel_value_to_z: false,
        include_fields: IncludeFields::None,
    };

    let info = pixel_info(&mut lazy, &positions, &opts).map_err(to_err)?;
    let n_pts = positions.len();
    let n_b = queried_bands.len();
    let mut out = OwnedListSexp::new(n_b, true)?;

    for (j, &b1) in queried_bands.iter().enumerate() {
        let col_name = eff_names.get(b1 - 1).cloned().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("lyr.{b1}"));
        let mut col = OwnedRealSexp::new(n_pts)?;
        for (i, loc) in info.locations.iter().enumerate() {
            let val_opt = loc.bands.get(j).and_then(|bv| if unscale { bv.unscaled.or(bv.value) } else { bv.value });
            match val_opt {
                Some(v) if !v.is_nan() => col.set_elt(i, v)?,
                _ => col.set_na(i)?,
            }
        }
        out.set_name_and_value(j, &col_name, col)?;
    }

    Ok(out.into())
}

// Exact fractional-coverage or center/all-touched zonal statistics (`terrio::ops::zonal::zonal_stats`).
#[savvy]
pub fn tr_zonal_impl(r: &TrRast, zones: &TrVect, stats: StringSexp, fractional: bool, touches: bool) -> savvy::Result<Sexp> {
    let mut parsed_stats = Vec::with_capacity(stats.len());
    for s in stats.iter() {
        let normalized = match s.trim().to_ascii_lowercase().as_str() {
            "sd" | "stdev" | "std" | "std_dev" => "stddev".to_string(),
            other => other.to_string(),
        };
        let st = Statistic::parse(&normalized).map_err(to_err)?;
        parsed_stats.push(st);
    }
    if parsed_stats.is_empty() {
        parsed_stats.push(Statistic::Mean);
    }

    let eff_names = r.effective_names()?;
    let eff_srs = r.effective_srs()?;
    let lazy = r.to_lazy_handle()?;
    let nbands = lazy.band_count();
    let zbands: Vec<ZonalBand> = (1..=nbands)
        .map(|b1| {
            let prefix = if nbands == 1 {
                "__z_".to_string()
            } else {
                let nm = eff_names.get(b1 - 1).cloned().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("b{b1}"));
                format!("{nm}_")
            };
            ZonalBand::new(b1, prefix)
        })
        .collect();

    let mut zone_work = zones.active_layer()?.clone();
    if r.crs_override.is_some() {
        let z_srs = SpatialRef::from_layer(&zone_work);
        if !z_srs.is_unknown() && !eff_srs.is_unknown() && !z_srs.same_as(&eff_srs) {
            zone_work = terrio::vector::reproject_layer(&zone_work, &eff_srs).map_err(to_err)?;
        }
        lazy.crs().apply_to_layer(&mut zone_work);
    }

    let mut sources = vec![ZonalSource { raster: ZonalRaster::Open(lazy), bands: zbands }];

    let opts = ZonalOptions {
        fractional,
        weights: None,
        stats: parsed_stats,
        all_touched: if fractional { false } else { touches },
        dst_srs: None,
        decimal_places: None,
    };

    let res_layer = zonal_stats(&zone_work, &mut sources, &opts).map_err(to_err)?;
    layer_attributes_to_sexp(&res_layer)
}

// Weighted zonal statistics with an explicit weight raster (`WeightedMean`, `WeightedSum`, `WeightedStdDev`).
#[savvy]
pub fn tr_zonal_weighted_impl(
    r: &TrRast,
    zones: &TrVect,
    weight_rast: &TrRast,
    stats: StringSexp,
    fractional: bool,
    touches: bool,
) -> savvy::Result<Sexp> {
    let mut parsed_stats = Vec::with_capacity(stats.len());
    for s in stats.iter() {
        let normalized = match s.trim().to_ascii_lowercase().as_str() {
            "mean" | "weighted_mean" => "weighted_mean".to_string(),
            "sum" | "weighted_sum" => "weighted_sum".to_string(),
            "sd" | "stdev" | "std" | "std_dev" | "weighted_std_dev" | "weighted_sd" | "weighted_stddev" => "weighted_stddev".to_string(),
            other => other.to_string(),
        };
        parsed_stats.push(Statistic::parse(&normalized).map_err(to_err)?);
    }

    let eff_names = r.effective_names()?;
    let eff_srs = r.effective_srs()?;
    let lazy = r.to_lazy_handle()?;
    let w_lazy = weight_rast.to_lazy_handle()?;
    let nbands = lazy.band_count();
    let zbands: Vec<ZonalBand> = (1..=nbands)
        .map(|b1| {
            let prefix = if nbands == 1 {
                "__z_".to_string()
            } else {
                let nm = eff_names.get(b1 - 1).cloned().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("b{b1}"));
                format!("{nm}_")
            };
            ZonalBand::new(b1, prefix)
        })
        .collect();

    let mut zone_work = zones.active_layer()?.clone();
    if r.crs_override.is_some() {
        let z_srs = SpatialRef::from_layer(&zone_work);
        if !z_srs.is_unknown() && !eff_srs.is_unknown() && !z_srs.same_as(&eff_srs) {
            zone_work = terrio::vector::reproject_layer(&zone_work, &eff_srs).map_err(to_err)?;
        }
        lazy.crs().apply_to_layer(&mut zone_work);
    }

    let mut sources = vec![ZonalSource { raster: ZonalRaster::Open(lazy), bands: zbands }];

    let opts = ZonalOptions {
        fractional,
        weights: Some(ZonalWeight::new(w_lazy, 1)),
        stats: parsed_stats,
        all_touched: if fractional { false } else { touches },
        dst_srs: None,
        decimal_places: None,
    };

    let res_layer = zonal_stats(&zone_work, &mut sources, &opts).map_err(to_err)?;
    layer_attributes_to_sexp(&res_layer)
}

// Generate contour lines or filled polygon isobands (`terrio::ops::contour::contour_lazy`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_contour_impl(
    r: &TrRast,
    interval: f64,
    has_interval: bool,
    levels: RealSexp,
    offset: f64,
    band: i32,
    polygons: bool,
    field_name: &str,
) -> savvy::Result<TrVect> {
    if band <= 0 {
        return Err(savvy::Error::new("`band` must be >= 1"));
    }
    let mut opts = ContourOptions {
        band: band as usize,
        interval: if has_interval && interval > 0.0 { Some(interval) } else { None },
        levels: levels.as_slice().to_vec(),
        offset,
        polygons,
        ..Default::default()
    };
    if !field_name.trim().is_empty() {
        opts.field_name = field_name.to_string();
    }
    let mut lazy = r.to_lazy_handle()?;
    let mut layer = contour_lazy(&mut lazy, &opts).map_err(to_err)?;
    if r.crs_override.is_some() {
        let eff_srs = r.effective_srs()?;
        if eff_srs.is_unknown() {
            layer.crs = None;
        } else {
            eff_srs.apply_to_layer(&mut layer);
        }
    }
    Ok(TrVect::from_layer(layer, VectorDriver::GeoJSON))
}

// Compute DEM terrain derivatives (`hillshade`, `slope`, `aspect`, `TRI`, `TPI`, `roughness`).
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_dem_impl(
    r: &TrRast,
    mode: &str,
    band: i32,
    z_factor: f64,
    scale: f64,
    has_scale: bool,
    azimuth: f64,
    altitude: f64,
    alg: &str,
    slope_percent: bool,
    compute_edges: bool,
) -> savvy::Result<TrRast> {
    if band <= 0 {
        return Err(savvy::Error::new("`band` must be >= 1"));
    }
    let product = DemProduct::parse(mode).map_err(to_err)?;
    let mut opts = DemOptions {
        band: band as usize,
        z: z_factor,
        scale: if has_scale { Some(scale) } else { None },
        azimuth,
        altitude,
        slope_percent,
        compute_edges,
        ..Default::default()
    };
    match alg.trim().to_ascii_lowercase().as_str() {
        "" | "horn" | "standard" => {}
        "zevenbergenthorne" | "zevenbergen_thorne" | "zt" => {
            opts.gradient = GradientAlg::ZevenbergenThorne;
        }
        "wilson" => {
            opts.tri = TriAlg::Wilson;
        }
        "riley" => {
            opts.tri = TriAlg::Riley;
        }
        "multidirectional" => {
            opts.shading = Shading::MultiDirectional;
        }
        "combined" => {
            opts.shading = Shading::Combined;
        }
        "igor" => {
            opts.shading = Shading::Igor;
        }
        other => {
            return Err(savvy::Error::new(format!("Unsupported DEM algorithm option: '{other}'")));
        }
    }

    let ds = r.materialize_dataset()?;
    let out_ds = dem(&ds, product, &opts).map_err(to_err)?;
    Ok(TrRast::from_dataset(out_ds, None))
}
