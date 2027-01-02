// SPDX-FileCopyrightText: Copyright (c) 2002, i3 - information integration and imaging Fort Collin, CO
// SPDX-FileCopyrightText: Copyright (c) 2008-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2021, CLS
// SPDX-FileCopyrightText: Copyright (c) 2003, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2007-2012, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2002, i3 - information integration and imaging Fort Collins, CO
// SPDX-FileCopyrightText: Copyright (c) 2007-2015, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2015, Faza Mahamood
// SPDX-FileCopyrightText: Copyright (c) 1999, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2008-2012, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     alg/gdaltransformer.cpp
//     alg/gdalwarpoperation.cpp
//     alg/gdalwarpkernel.cpp
//     apps/gdalwarp_lib.cpp
//   GDAL v3.12.1:
//     gcore/gdal_misc.cpp
//     alg/gdalwarper.cpp

//! Reprojection and resampling: an equivalent of `gdalwarp`.
//!
//! The output grid, the coordinate transformation and the resampling kernels follow GDAL's warper
//! closely. Default sampling anchors approximation spans to the output lattice and uses local
//! kernel footprints, so aligned tiles and memory chunks retain values. Explicit
//! `grid_invariant: false` selects GDAL's chunk-dependent reference sampling. With it, the source
//! window of a kernel other than `sum` also reaches a pole of the source's CRS inside or beside its
//! chunk, which the points sampled along the chunk's edges do not bound. `sum` deliberately uses exact
//! corner footprints rather than GDAL 3.13.3's area-kernel approximation; reprojected sums can
//! therefore differ even with an exact transformer (`-et 0`). See the sum conformance notes.
//! Other kernels follow these rules:
//!
//! - the default output grid is GDAL's `GDALSuggestedWarpOutput2()`, followed by `gdalwarp`'s
//!   adjustments for `-te`, `-tr`, `-ts` and `-tap`;
//! - destination pixel centres are mapped to the source through GDAL's approximate transformer
//!   (linear interpolation along each output row, with a maximum error of 0.125 pixel), on the
//!   same chunks of the output GDAL processes in reference mode (64 MB of working memory);
//! - the kernels (nearest, bilinear, cubic, cubic spline, Lanczos and the area-based methods)
//!   reproduce GDAL's warp kernel, including its treatment of nodata and of image edges.

use super::Ct as Transformer;
use super::overview::OverviewSelection;
use super::{Grid, Resampling, apply_gt, invert_gt, is_nodata, warp_round};
use crate::cancel::Cancellation;
use crate::crs::{SpatialRef, TransformOptions};
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Error, RasterDataset, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

mod lookup;
mod reach;
pub mod window;

pub use lookup::{NearestWarpOptions, NearestWarpPlan};

/// Source or destination alpha band selection for [`WarpOptions`].
///
/// Mirrors GDAL 3.13.3's `nSrcAlphaBand` / `nDstAlphaBand` warp options and
/// `gdalwarp`'s `-srcalpha`, `-nosrcalpha`, and `-dstalpha` flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AlphaBand {
    /// Automatic selection (the default):
    /// - For [`WarpOptions::src_alpha`]: uses the last band of the source when there are at
    ///   least two bands and its color interpretation is `"Alpha"`, matching `gdalwarp` and
    ///   `GDALReprojectImage` (GDAL 3.13.3).
    /// - For [`WarpOptions::dst_alpha`]: mirrors the source alpha band when that band has the
    ///   `"Alpha"` color interpretation; otherwise no destination alpha band.
    #[default]
    Auto,
    /// Disable alpha band handling (like `gdalwarp -nosrcalpha`).
    None,
    /// Use the last band:
    /// - For [`WarpOptions::src_alpha`]: treats the last source band as alpha even if it is
    ///   not tagged `"Alpha"` (like `gdalwarp -srcalpha`).
    /// - For [`WarpOptions::dst_alpha`]: writes alpha to the last output band, appending a
    ///   new band when the source has no alpha band (like `gdalwarp -dstalpha`).
    Last,
    /// Use an explicit 1-based band index.
    ///
    /// For [`WarpOptions::src_alpha`], must be in `1..=source_bands` (with at least two
    /// source bands so at least one data band remains). For [`WarpOptions::dst_alpha`], must
    /// be in `1..=data_bands + 1`.
    Band(usize),
}

/// Nodata handling for an input or the output.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Nodata {
    /// Use the value the dataset declares (for the output: the source's).
    #[default]
    Auto,
    /// Ignore any declared value.
    None,
    /// These values, one per band (the last one repeats for the remaining bands).
    Values(Vec<f64>),
    /// Per-band values, with `None` disabling nodata for that band. The last repeats.
    PerBand(Vec<Option<f64>>),
}

impl Nodata {
    /// Parses `none` or a space- or comma-separated list of values (`nan` allowed).
    pub fn parse(s: &str) -> Result<Self> {
        if s.trim().eq_ignore_ascii_case("none") {
            return Ok(Self::None);
        }
        let values = s
            .split([' ', ','])
            .filter(|t| !t.is_empty())
            .map(|t| t.parse::<f64>().map_err(|_| Error::InvalidArgument(format!("invalid nodata value '{t}'"))))
            .collect::<Result<Vec<_>>>()?;
        if values.is_empty() {
            return Err(Error::InvalidArgument("empty nodata value".into()));
        }
        Ok(Self::Values(values))
    }

    pub(crate) fn value(&self, band: usize) -> Option<f64> {
        match self {
            Self::Values(v) => v.get(band).or(v.last()).copied(),
            Self::PerBand(v) => v.get(band).or(v.last()).copied().flatten(),
            _ => None,
        }
    }
}

/// Polygons, each a list of rings (exterior first), each a list of `(x, y)` vertices.
pub type Polygons = Vec<Vec<Vec<(f64, f64)>>>;

/// A cutline: polygons whose outside is masked out of the sources.
#[derive(Debug, Clone, Default)]
pub struct Cutline {
    /// Polygons, each a list of rings (exterior first), each a list of `(x, y)` vertices.
    pub polygons: Polygons,
    /// The CRS of the coordinates; the source's when unknown.
    pub srs: Option<SpatialRef>,
}

impl Cutline {
    /// The union of the polygons of all features of a vector dataset's layers.
    pub fn from_vector(ds: &crate::VectorDataset) -> Result<Self> {
        let mut polygons = Vec::new();
        let mut srs = None;
        for layer in &ds.layers {
            let s = SpatialRef::from_layer(layer);
            if srs.is_none() && !s.is_unknown() {
                srs = Some(s);
            }
            for f in &layer.features {
                if let Some(g) = &f.geometry {
                    collect_polygons(g, &mut polygons);
                }
            }
        }
        if polygons.is_empty() {
            return Err(Error::InvalidArgument("the cutline has no polygons".into()));
        }
        Ok(Self { polygons, srs })
    }

    /// Reads a cutline from a vector file, or from WKT or GeoJSON text.
    pub fn open(path: &str) -> Result<Self> {
        Self::from_vector(&crate::memory::open_vector_or_geometries(path, &Default::default())?)
    }

    fn map(&self, f: &dyn Fn(f64, f64) -> Option<(f64, f64)>) -> Result<Polygons> {
        self.polygons
            .iter()
            .map(|p| {
                p.iter()
                    .map(|r| r.iter().map(|&(x, y)| f(x, y).ok_or_else(|| Error::Crs("cannot transform the cutline".into()))).collect())
                    .collect()
            })
            .collect()
    }
}

fn collect_polygons(g: &crate::vector::Geometry, out: &mut Polygons) {
    use crate::vector::Geometry as G;
    let ring = |r: &crate::vector::geometry::Ring| r.0.iter().map(|c| (c.x, c.y)).collect::<Vec<_>>();
    let mut push_poly = |exterior: &crate::vector::geometry::Ring, interiors: &[crate::vector::geometry::Ring]| {
        if exterior.0.is_empty() {
            return;
        }
        let rings = std::iter::once(exterior).chain(interiors).filter(|r| !r.0.is_empty()).map(ring).collect();
        out.push(rings);
    };
    match g {
        G::Polygon { exterior, interiors } => push_poly(exterior, interiors),
        G::MultiPolygon(ps) => {
            for (e, i) in ps {
                push_poly(e, i);
            }
        }
        G::GeometryCollection(gs) => gs.iter().for_each(|g| collect_polygons(g, out)),
        _ => {}
    }
}

/// The GDAL release whose behavior terrio reproduces where releases differ: warp and resampled
/// reads, overviews, and what the bindings' rasterio-compatible layer reports. Terrain arithmetic
/// ([`super::dem::DemOptions`]) takes it explicitly only.
///
/// The default is [`KernelVersion::configured`]: the `TERRIO_GDAL_COMPAT` configuration option
/// (`3.12` or `3.13`), else GDAL 3.13.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelVersion {
    /// Window-ratio scales and the GDAL 3.12 bilinear/cubic threshold.
    Gdal312,
    /// Local transformed-square scales and the GDAL 3.13 bilinear/cubic threshold.
    Gdal313,
}

/// The configuration option choosing the default [`KernelVersion`].
pub const GDAL_COMPAT_OPTION: &str = "TERRIO_GDAL_COMPAT";

impl KernelVersion {
    /// Parse a supported GDAL version.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim() {
            "3.12" => Ok(Self::Gdal312),
            "3.13" => Ok(Self::Gdal313),
            _ => Err(Error::InvalidArgument("kernel version must be 3.12 or 3.13".into())),
        }
    }

    /// The version `TERRIO_GDAL_COMPAT` selects for the calling thread (see [`crate::config::get`]),
    /// else GDAL 3.13. An unsupported value is reported as a warning and ignored.
    pub fn configured() -> Self {
        crate::config::get(GDAL_COMPAT_OPTION).map_or(Self::Gdal313, |v| {
            Self::parse(&v).unwrap_or_else(|_| {
                crate::warnings::warn(format!("{GDAL_COMPAT_OPTION}={v} is not 3.12 or 3.13: GDAL 3.13 behavior is used"));
                Self::Gdal313
            })
        })
    }

    /// The version as GDAL numbers it (`3.12`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gdal312 => "3.12",
            Self::Gdal313 => "3.13",
        }
    }

    /// The version a binding's optional argument names, else the configured one.
    pub fn parse_or_configured(value: Option<&str>) -> Result<Self> {
        value.map_or_else(|| Ok(Self::configured()), Self::parse)
    }
}

impl Default for KernelVersion {
    fn default() -> Self {
        Self::configured()
    }
}

/// GDAL 3.13.3 samples chunk by chunk; this is an explicit reference-reproduction mode.
pub(crate) fn grid_invariant_configured() -> bool {
    crate::config::get("TERRIO_WARP_GRID").is_none_or(|value| {
        let selected = value.trim();
        if selected.eq_ignore_ascii_case("GDAL") {
            false
        } else {
            if !selected.eq_ignore_ascii_case("STABLE") {
                crate::warnings::warn(format!("TERRIO_WARP_GRID={value} is not GDAL or STABLE: stable sampling is used"));
            }
            true
        }
    })
}

/// The coordinate operation options a warp's transformer options may hold.
const COORDINATE_OPERATION_OPTIONS: [&str; 3] = ["ALLOW_BALLPARK", "ONLY_BEST", "PROMOTE_TO_3D"];

/// Refuses the transformer options (`gdalwarp -to`) that a warp does not read, so that a misspelt
/// `ONLY_BEST`, or an option of GDAL's that terrio lacks (`COORDINATE_OPERATION`), is not lost.
/// `others` are the ones the caller reads itself.
pub(crate) fn check_transformer_options<'a>(names: impl IntoIterator<Item = &'a str>, others: &[&str]) -> Result<()> {
    let supported = || others.iter().chain(&COORDINATE_OPERATION_OPTIONS).chain(&super::rpc::RpcOptions::NAMES).copied();
    for name in names {
        // `RpcOptions::from_options` refuses `RPC_FOOTPRINT` itself.
        if !supported().chain(["RPC_FOOTPRINT"]).any(|s| s.eq_ignore_ascii_case(name)) {
            let supported = supported().collect::<Vec<_>>().join(", ");
            return Err(Error::InvalidArgument(format!("unsupported transformer option '{name}' (supported: {supported})")));
        }
    }
    Ok(())
}

/// Applies a transformer method (GDAL 3.13.3's `SRC_METHOD`, `gdalwarp -to METHOD=`) that reads the
/// sources' own georeferencing to `o`: `GEOTRANSFORM` for the sources at `paths`, or
/// `GCP_POLYNOMIAL`, `GCP_TPS` or `GCP_HOMOGRAPHY` for the first. Another method changes nothing.
///
/// # Errors
/// When a source has no such georeferencing, as GDAL has it, and for the geotransforms of several
/// sources when one has geolocation arrays too.
pub(crate) fn apply_source_method(o: &mut WarpOptions, paths: &[String], method: &str) -> Result<()> {
    let gcp_method = match method.to_ascii_uppercase().as_str() {
        "GEOTRANSFORM" => None,
        "GCP_POLYNOMIAL" => Some(super::gcp::GcpMethod::Polynomial),
        "GCP_TPS" => Some(super::gcp::GcpMethod::Tps),
        "GCP_HOMOGRAPHY" => Some(super::gcp::GcpMethod::Homography),
        _ => return Ok(()),
    };
    if let (Some(gcp_method), Some(path)) = (gcp_method, paths.first()) {
        let ds = crate::open_raster_lazy(path)?.header();
        o.gcp_method = gcp_method;
        o.gcps = if ds.gcps.is_empty() { crate::read_gcps(path)? } else { ds.gcps };
        if o.gcps.is_empty() {
            return Err(Error::InvalidArgument(format!("{path} has no GCPs")));
        }
        return Ok(());
    }
    for path in paths {
        let ds = crate::open_raster_lazy(path)?.header();
        o.src_transform = forced_geotransform(&ds, path, paths.len() == 1)?;
    }
    Ok(())
}

/// The [`WarpOptions::src_transform`] that makes a warp use the geotransform of the raster at `path`:
/// `None` when it does so by itself, which it does without geolocation arrays. That option is every
/// source's, so only a source warped `alone` can have one.
fn forced_geotransform(ds: &RasterDataset, path: &str, alone: bool) -> Result<Option<[f64; 6]>> {
    if !has_geotransform(ds) {
        return Err(Error::InvalidArgument(format!("{path} has no geotransform")));
    }
    if ds.geolocation.is_none() {
        return Ok(None);
    }
    if !alone {
        return Err(Error::Unsupported(format!("{path} has geolocation arrays: warp it alone by its geotransform")));
    }
    Ok(Some(ds.geo_transform()))
}

/// Whether a raster declares an affine geotransform rather than an unreferenced pixel grid
/// (Reference: GDAL 3.13.3).
fn has_geotransform(ds: &RasterDataset) -> bool {
    if ds.geotransform_present == Some(false) {
        return false;
    }
    let default_gt = [0.0, 1.0, 0.0, ds.raster.rows as f64, 0.0, -1.0];
    ds.affine.is_some() || ds.geotransform_present == Some(true) || ds.geo_transform() != default_gt
}

/// Options for [`warp`], named after `gdalwarp`'s.
#[derive(Debug, Clone)]
pub struct WarpOptions {
    /// GDAL kernel behavior to reproduce: [`KernelVersion::configured`] by default.
    pub kernel_version: KernelVersion,
    /// Make coordinates and kernel footprints independent of windows and memory chunks.
    /// Enabled by default; `TERRIO_WARP_GRID=GDAL` selects GDAL's chunk-dependent reference behavior.
    pub grid_invariant: bool,
    /// Treat an unrotated geographic source covering exactly one turn of longitude as periodic:
    /// interpolation neighbors wrap across its stored edge. Enabled by default. `false` keeps
    /// them inside the stored columns, as for a regional source, for fields that are not
    /// continuous across that edge (longitudes, class codes, per-tile products). Area methods
    /// and `sum` count both stored edges under a footprint across the cut either way.
    pub periodic_longitude: bool,
    /// Coordinate operation selection controls.
    pub transform_options: crate::crs::TransformOptions,
    /// Require geolocation-array georeferencing (`-geoloc`). Arrays are used automatically
    /// when present, unless GCPs or RPCs were explicitly supplied.
    pub geoloc: bool,
    /// An in-memory coordinate-array transformer for the first source, including WASM inputs.
    pub geolocation: Option<super::geolocation::GeolocationTransformer>,
    /// The sources' CRS, overriding what they declare (`-s_srs`).
    pub src_srs: Option<SpatialRef>,
    /// An explicit source affine transform, for serialized VRT transformers.
    pub src_transform: Option<[f64; 6]>,
    /// An explicit GDAL-order homography, for serialized VRT transformers.
    pub homography: Option<[f64; 9]>,
    /// The output CRS (`-t_srs`). By default, the first source's.
    pub dst_srs: Option<SpatialRef>,
    /// The output resolution `(x, y)`, both positive (`-tr`). A crop to the cutline takes one with a zero as
    /// unset.
    pub resolution: Option<(f64, f64)>,
    /// The output extent `(min_x, min_y, max_x, max_y)` (`-te`).
    pub extent: Option<(f64, f64, f64, f64)>,
    /// The CRS of [`WarpOptions::extent`], when not the output's (`-te_srs`).
    pub extent_srs: Option<SpatialRef>,
    /// The output size `(width, height)`; a 0 is computed from the other (`-ts`).
    pub size: Option<(usize, usize)>,
    /// The output geotransform, in GDAL's order: any affine grid, rotated or not, of
    /// [`WarpOptions::size`] pixels (which it needs, both non-zero). Excludes the extent, the
    /// resolution, `-tap` and cropping to the cutline.
    pub dst_transform: Option<[f64; 6]>,
    /// Align the output extent on multiples of the resolution (`-tap`; needs a resolution).
    pub target_aligned_pixels: bool,
    /// The resampling method (`-r`).
    pub resampling: Resampling,
    /// Which stored source resolution to read (`-ovr`), automatic by default. A `sum` that reads
    /// an overview counts each of its pixels for the source pixels it stands for (see
    /// [`SUM_AUTO_OVERVIEW`]).
    pub overview: OverviewSelection,
    /// Source nodata (`-srcnodata`).
    pub src_nodata: Nodata,
    /// Override unified source validity. By default explicit `Values` unify bands;
    /// inherited and per-band nodata use independent masks plus shared validity when all
    /// bands are nodata (`PARTIAL`). `Some(false)` disables that shared mask (`NO`).
    pub unified_src_nodata: Option<bool>,
    /// Output nodata (`-dstnodata`). By default, the source nodata.
    pub dst_nodata: Nodata,
    /// Source alpha band handling (GDAL 3.13.3's `nSrcAlphaBand` / `gdalwarp -srcalpha`,
    /// `-nosrcalpha`). By default ([`AlphaBand::Auto`]), the last band is treated as source
    /// alpha when there are at least two bands and its color interpretation is `"Alpha"`.
    pub src_alpha: AlphaBand,
    /// Destination alpha band handling (GDAL 3.13.3's `nDstAlphaBand` / `gdalwarp -dstalpha`).
    /// By default ([`AlphaBand::Auto`]), mirrors a tagged source alpha band; otherwise no
    /// destination alpha band.
    pub dst_alpha: AlphaBand,
    /// The output data type (`-ot`). By default, the first source's.
    pub output_type: Option<DataType>,
    /// Mask the sources outside these polygons (`-cutline`).
    ///
    /// Reference: GDAL 3.13.3 (`gdalwarp`). When a source has no declared nodata and neither
    /// `dst_nodata` nor `dst_alpha` is set, cells outside the cutline are filled with `0` with
    /// no nodata value or alpha band (matching `gdalwarp`'s default output). Pass `dst_nodata`
    /// or `dst_alpha` to distinguish outside cells from valid data zeros.
    ///
    /// Cross-CRS cutline edges are densified before reprojection (capped per edge and per ring).
    /// Interpolated interior samples outside the source projection's domain are skipped with a
    /// warning (connecting the neighbouring transformed samples with a chord), whereas vertex
    /// failures and strict CRS policy errors (`ONLY_BEST=YES`, `ALLOW_BALLPARK=NO`) return an
    /// error.
    pub cutline: Option<Cutline>,
    /// Set the output extent to the cutline's (`-crop_to_cutline`).
    pub crop_to_cutline: bool,
    /// Keep every pixel the cutline touches, not only those whose centre is inside it (GDAL's
    /// `CUTLINE_ALL_TOUCHED=YES` warp option, as of GDAL 3.13.3).
    ///
    /// With [`WarpOptions::crop_to_cutline`], the output of a source neither reprojected nor rotated grows
    /// to the source's pixel edges. At a set resolution it still starts from them, where GDAL starts from
    /// multiples of the resolution. The other sources, and [`WarpOptions::target_aligned_pixels`], take
    /// those multiples.
    pub cutline_all_touched: bool,
    /// Maximum error, in pixels, of the approximate transformer (`-et`; 0 for exact transforms).
    pub error_threshold: f64,
    /// Working-memory estimate per chunk, in bytes (`-wm`), which decides how output is split.
    /// Unsplittable single-source sum chunks use this estimate per strip (at least one row);
    /// their read/compute pipeline holds two strips at once, plus output and decoder buffers.
    pub memory_limit: f64,
    /// Ground control points georeferencing the (first) source in place of its geotransform,
    /// in the source CRS: warped with a GCP polynomial or thin plate splines, as `gdalwarp` warps
    /// a raster with GCPs.
    pub gcps: Vec<crate::Gcp>,
    /// How the GCPs georeference the source: GDAL's choice (a homography from 4 or 5 GCPs, else
    /// a polynomial), a polynomial (`-order`), thin plate splines (`-tps`) or a homography.
    pub gcp_method: super::gcp::GcpMethod,
    /// The order of the GCP polynomial (`-order`: 1, 2 or 3; 0 picks GDAL's default).
    pub order: u32,
    /// Rational polynomial coefficients georeferencing the (first) source in place of its
    /// geotransform (and of [`WarpOptions::gcps`]): warped with GDAL's RPC transformer, as
    /// `gdalwarp -rpc` warps. The source CRS is then WGS 84 unless [`WarpOptions::src_srs`] says
    /// otherwise.
    pub rpc: Option<super::rpc::Rpc>,
    /// The options of the RPC transformer (`-to RPC_HEIGHT=...`, `-to RPC_DEM=...`).
    pub rpc_options: super::rpc::RpcOptions,
    /// Extra source pixels read around each chunk's source window (GDAL's `SOURCE_EXTRA` warp
    /// option, which `gdalwarp` sets to 5 for RPCs).
    pub source_extra: Option<usize>,
    /// Find each chunk's source window from every point of its edges (GDAL's
    /// `SAMPLE_STEPS=ALL`, which `gdalwarp` sets with an RPC DEM).
    pub sample_steps_all: bool,
    /// Warp only the window of the output that GDAL's suggested output for the (first) source
    /// covers, and 5 pixels around it: what `gdalwarp` does for a source with RPCs written to a
    /// new GeoTIFF (`SKIP_NOSOURCE=YES`, `AdjustOutputExtentForRPC`), so that pixels the RPCs
    /// map back into the image from beyond its footprint stay empty.
    pub rpc_output_window: bool,
    /// The full-resolution pixels each pixel of the sources stands for when they are themselves
    /// an overview, read whole (a dataset opened at an overview level): a `sum` counts each
    /// source value that many times, as it counts the pixels of an overview it reads itself, on
    /// top of which this applies. 1 by default; a positive finite number.
    #[doc(hidden)]
    pub sum_scale: f64,
    /// Copy the sources' dataset and band metadata items, band descriptions and units: the first
    /// source's, with `*` for an item that another source gives another value or that only another
    /// source has; an `AREA_OR_POINT` they disagree on becomes `Area`. Enabled by default; `false`
    /// is `gdalwarp -nomd`, whose output is `Area`. Color information is kept either way.
    pub copy_metadata: bool,
    /// Reports the warp's progress and can cancel it; `None` (the default) reports nothing.
    /// Cancellation takes effect between sources, between output chunks, and periodically within
    /// a chunk's output rows.
    pub progress: Option<ProgressCallback>,
    /// Cooperative cancellation handle (cancel tokens and/or monotonic deadline); `None` by
    /// default. Checked between sources, between chunks, and across output rows inside each chunk.
    pub cancel: Option<Cancellation>,
}

/// A warp progress callback, for [`WarpOptions::progress`]: called with the fraction of the
/// work done, which never decreases and stays within [0, 1]: the output pixels warped for a
/// windowed warp, the sources warped for one read whole into memory. Returning `false` cancels
/// the warp with [`Error::Cancelled`], as
/// [`crate::ops::overview::add_overviews_with_progress`]'s callback does; returning `false` at
/// the final 1.0 report still cancels, before the output is published. On the streamed
/// `warp_to_path`, the 0 report comes before the output file is created, so cancelling at 0
/// leaves a file already at the output path alone; cancelling later removes the partial output.
#[derive(Clone)]
pub struct ProgressCallback(pub std::sync::Arc<dyn Fn(f64) -> bool + Send + Sync>);

impl std::fmt::Debug for ProgressCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProgressCallback(..)")
    }
}

impl<F: Fn(f64) -> bool + Send + Sync + 'static> From<F> for ProgressCallback {
    fn from(f: F) -> Self {
        Self(std::sync::Arc::new(f))
    }
}

/// Minimum wall-clock interval between intra-chunk progress reports, keeping slow chunks
/// responsive without adding callback overhead to fast ones.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const INTRA_CHUNK_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// A [`ProgressCallback`] with the fraction last reported, so reports never decrease.
struct Progress {
    callback: ProgressCallback,
    last: std::sync::Mutex<f64>,
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    last_report: std::sync::Mutex<std::time::Instant>,
}

impl Progress {
    fn new(callback: ProgressCallback) -> Self {
        Self {
            callback,
            last: std::sync::Mutex::new(0.0),
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            last_report: std::sync::Mutex::new(std::time::Instant::now()),
        }
    }

    /// Reports `fraction`, clamped to [0, 1] and never below what was reported before;
    /// `false` from the callback cancels with [`Error::Cancelled`].
    fn report(&self, fraction: f64) -> Result<()> {
        let reported = {
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            *last = last.max(fraction.clamp(0.0, 1.0));
            *last
        };
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        {
            *self.last_report.lock().unwrap_or_else(|e| e.into_inner()) = std::time::Instant::now();
        }
        if (self.callback.0)(reported) { Ok(()) } else { Err(Error::Cancelled) }
    }

    /// Reports an intermediate intra-chunk fraction once [`INTRA_CHUNK_PROGRESS_INTERVAL`] has
    /// elapsed since the previous report on native targets (on bare `wasm*-unknown-unknown`
    /// targets without monotonic timers, reports each batch directly).
    fn report_intermediate(&self, fraction: f64) -> Result<()> {
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        {
            let elapsed = self.last_report.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
            if elapsed < INTRA_CHUNK_PROGRESS_INTERVAL {
                return Ok(());
            }
        }
        self.report(fraction)
    }
}

/// Maps a chunk's row completion `(0, 1)` into an outer [`Progress`] range `[base, base + span]`.
#[derive(Clone, Copy)]
struct ChunkProgress<'a> {
    progress: &'a Progress,
    base: f64,
    span: f64,
}

impl ChunkProgress<'_> {
    fn report_rows(&self, done_rows: usize, total_rows: usize) -> Result<()> {
        if total_rows == 0 || done_rows >= total_rows {
            return Ok(());
        }
        let fraction = self.base + self.span * (done_rows as f64 / total_rows as f64);
        self.progress.report_intermediate(fraction)
    }
}

impl Default for WarpOptions {
    fn default() -> Self {
        Self {
            kernel_version: KernelVersion::default(),
            grid_invariant: grid_invariant_configured(),
            periodic_longitude: true,
            transform_options: Default::default(),
            geoloc: false,
            geolocation: None,
            src_srs: None,
            src_transform: None,
            homography: None,
            dst_srs: None,
            resolution: None,
            extent: None,
            extent_srs: None,
            size: None,
            dst_transform: None,
            target_aligned_pixels: false,
            resampling: Resampling::Nearest,
            overview: OverviewSelection::Auto,
            src_nodata: Nodata::Auto,
            unified_src_nodata: None,
            dst_nodata: Nodata::Auto,
            src_alpha: AlphaBand::Auto,
            dst_alpha: AlphaBand::Auto,
            output_type: None,
            cutline: None,
            crop_to_cutline: false,
            cutline_all_touched: false,
            error_threshold: 0.125,
            memory_limit: 64.0 * 1024.0 * 1024.0,
            gcps: Vec::new(),
            gcp_method: super::gcp::GcpMethod::Auto,
            order: 0,
            rpc: None,
            rpc_options: super::rpc::RpcOptions::default(),
            source_extra: None,
            sample_steps_all: false,
            rpc_output_window: false,
            sum_scale: 1.0,
            copy_metadata: true,
            progress: None,
            cancel: None,
        }
    }
}

// ─── Coordinate transformation between pixel spaces ─────────────────────────────────────────────

/// How a source's pixels are georeferenced in place of its geotransform.
#[derive(Clone)]
enum Georef {
    /// By longitude/latitude coordinate arrays.
    Geolocation(std::sync::Arc<super::geolocation::GeolocationTransformer>),
    /// By GCPs.
    Gcp(super::gcp::GcpTransformer),
    /// By RPCs, to WGS 84 longitudes and latitudes.
    Rpc(std::sync::Arc<super::rpc::RpcTransformer>),
}

/// Where the poles of a source's CRS lie in its coordinates. A pole inside a destination window
/// is on none of its edges, and the source pixels around it are read only if the source window
/// is extended to it ([`WarpContext::source_window`]).
#[derive(Clone)]
enum SourcePoles {
    /// None looked for: a source georeferenced by GCPs, RPCs or geolocation arrays, or one
    /// whose geographic CRS is not known.
    None,
    /// Longitude and latitude, or a rotated pole's: each pole is the line of latitude plus or
    /// minus this, in the CRS's angular unit, at every longitude.
    Angular(f64),
    /// Projected: points on the north and the south pole of the CRS's geographic CRS, every 15°
    /// of longitude, in the CRS's coordinates. Where a pole has no coordinates (as in Mercator),
    /// the points are a hundred-millionth of a quarter turn from it.
    Projected([Vec<(f64, f64)>; 2]),
}

impl SourcePoles {
    fn of(srs: &SpatialRef) -> Self {
        if srs.is_angular() {
            // Only a rotated-pole grid, whose coordinates are degrees, has no longitude period here.
            return Self::Angular(srs.longitude_period().unwrap_or(360.0) / 4.0);
        }
        let Some(geographic) = srs.geographic_wkt().map(|wkt| SpatialRef::from_wkt(&wkt)) else { return Self::None };
        let Ok(t) = Transformer::new(&geographic, srs) else { return Self::None };
        // A geographic CRS has a longitude period unless its angular unit is zero or not finite.
        let quarter = geographic.longitude_period().unwrap_or(360.0) / 4.0;
        let finite = |p: crate::Result<(f64, f64)>| p.ok().filter(|(x, y)| x.is_finite() && y.is_finite());
        let pole = |sign: f64| -> Vec<(f64, f64)> {
            (0..24)
                .map(|k| (k as f64 - 12.0) * quarter / 6.0)
                .filter_map(|lon| {
                    finite(t.transform(lon, sign * quarter)).or_else(|| finite(t.transform(lon, sign * quarter * (1.0 - 1e-8))))
                })
                .collect()
        };
        Self::Projected([pole(1.0), pole(-1.0)])
    }
}

/// Maps source pixel/line coordinates to destination pixel/line coordinates and back, through
/// the CRS transformation: GDAL's `GDALGenImgProjTransform`.
struct GenImgProj {
    src_longitude_period: Option<f64>,
    src_gt: [f64; 6],
    src_inv: [f64; 6],
    /// Source pixels to georeferenced coordinates by GCPs or RPCs, in place of the geotransform.
    src_gcp: Option<Georef>,
    /// Full-resolution source pixels per selected overview pixel, for GCP/RPC transforms.
    src_scale: (f64, f64),
    dst_gt: [f64; 6],
    dst_inv: [f64; 6],
    /// Source CRS to destination CRS, and back; `None` when both are the same.
    ct: Option<Arc<(Transformer, Transformer)>>,
    /// First strict error in this operation, independent of other reads using the transformers.
    policy_error: Option<Mutex<Option<Error>>>,
    /// The CRS whose poles a window may need ([`GenImgProj::src_poles`]): the source's, when it
    /// differs from the destination's and the source is georeferenced by its geotransform.
    src_poles_srs: Option<SpatialRef>,
    /// The poles of `src_poles_srs`, found when a window first needs them.
    src_poles: std::sync::OnceLock<SourcePoles>,
    /// The width of the world in `src_poles_srs` ([`Self::src_world_width`]), likewise.
    src_world_width: std::sync::OnceLock<Option<f64>>,
    /// Exact RPC corner batches shared by neighbouring chunks and regions, bounded to 64 entries.
    sum_batches: std::sync::Mutex<std::collections::VecDeque<(usize, usize, CornerRow)>>,
}

const IDENTITY: [f64; 6] = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

impl GenImgProj {
    /// Whether the source scale is usable: both factors positive and finite.
    fn src_scale_valid(&self) -> bool {
        let (x, y) = self.src_scale;
        x.is_finite() && x > 0.0 && y.is_finite() && y > 0.0
    }

    fn new(src_gt: [f64; 6], src_srs: &SpatialRef, dst_srs: &SpatialRef) -> Result<Self> {
        Self::with_options(src_gt, src_srs, dst_srs, &Default::default())
    }

    fn with_options(src_gt: [f64; 6], src_srs: &SpatialRef, dst_srs: &SpatialRef, options: &TransformOptions) -> Result<Self> {
        let src_inv = invert_gt(&src_gt).ok_or_else(|| Error::InvalidData("the source geotransform is not invertible".into()))?;
        let ct = Self::coordinate_transformers(src_srs, dst_srs, options)?;
        Ok(Self {
            src_longitude_period: src_srs.longitude_period(),
            src_gt,
            src_inv,
            src_gcp: None,
            src_scale: (1.0, 1.0),
            dst_gt: IDENTITY,
            dst_inv: IDENTITY,
            src_poles_srs: ct.is_some().then(|| src_srs.clone()),
            src_poles: std::sync::OnceLock::new(),
            src_world_width: std::sync::OnceLock::new(),
            ct,
            policy_error: None,
            sum_batches: Default::default(),
        })
    }

    /// The transformers between two CRSs, there and back; `None` when both are the same.
    fn coordinate_transformers(
        src_srs: &SpatialRef,
        dst_srs: &SpatialRef,
        options: &TransformOptions,
    ) -> Result<Option<Arc<(Transformer, Transformer)>>> {
        if same_crs(src_srs, dst_srs) {
            return Ok(None);
        }
        Ok(Some(Arc::new((
            Transformer::with_options(src_srs, dst_srs, options)?,
            Transformer::with_options(dst_srs, src_srs, options)?.with_reverse_degree_division(),
        ))))
    }

    /// Whether the datum operation to the source's CRS can change between two output points near
    /// one another, as at the edge of a grid.
    fn position_dependent(&self) -> bool {
        self.ct.as_deref().is_some_and(|(_, inv)| inv.position_dependent_datum_operation())
    }

    /// Shares the projection and source geometry, with fresh error and corner caches for this read.
    fn with_policy_capture(&self) -> Self {
        Self {
            src_longitude_period: self.src_longitude_period,
            src_gt: self.src_gt,
            src_inv: self.src_inv,
            src_gcp: self.src_gcp.clone(),
            src_scale: self.src_scale,
            dst_gt: self.dst_gt,
            dst_inv: self.dst_inv,
            ct: self.ct.clone(),
            policy_error: Some(Mutex::default()),
            src_poles_srs: self.src_poles_srs.clone(),
            src_poles: self.src_poles.clone(),
            src_world_width: self.src_world_width.clone(),
            sum_batches: Default::default(),
        }
    }

    fn take_policy_error(&self) -> Result<()> {
        if let Some(error) = self.policy_error.as_ref().and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take()) {
            return Err(error);
        }
        Ok(())
    }

    /// A transformer whose source is georeferenced by GCPs or RPCs.
    fn with_georef(src_srs: &SpatialRef, dst_srs: &SpatialRef, g: Georef, options: &TransformOptions) -> Result<Self> {
        let mut t = Self::with_options(IDENTITY, src_srs, dst_srs, options)?;
        t.src_gcp = Some(g);
        t.src_poles_srs = None;
        Ok(t)
    }

    /// A transformer whose source is georeferenced by GCPs.
    fn with_gcps(src_srs: &SpatialRef, dst_srs: &SpatialRef, gcps: super::gcp::GcpTransformer) -> Result<Self> {
        Self::with_georef(src_srs, dst_srs, Georef::Gcp(gcps), &Default::default())
    }

    /// The poles of the source's CRS, found on first use: only the chunk-dependent sampling's
    /// windows look for them ([`WarpContext::poles`]).
    fn src_poles(&self) -> &SourcePoles {
        self.src_poles.get_or_init(|| self.src_poles_srs.as_ref().map_or(SourcePoles::None, SourcePoles::of))
    }

    /// The width of the world in a projected source's CRS where x follows longitude alone, evenly
    /// (Web Mercator, plate carrée): x jumps by it where the world is cut, at 180° in Web Mercator.
    fn src_world_width(&self) -> Option<f64> {
        *self.src_world_width.get_or_init(|| {
            let srs = self.src_poles_srs.as_ref().filter(|_| self.src_longitude_period.is_none())?;
            let geographic = SpatialRef::from_wkt(&srs.geographic_wkt()?);
            let turn = geographic.longitude_period()?;
            let t = Transformer::new(&geographic, srs).ok()?;
            // Every 15° of longitude, none of them a round one: a CRS cuts its world at those, and at
            // most one step then holds the jump.
            let row = |latitude: f64| -> Option<Vec<(f64, f64)>> {
                (0..24).map(|k| t.transform(((k as f64 + 0.37) / 24.0 - 0.5) * turn, latitude).ok()).collect()
            };
            let (equator, north) = (row(0.0)?, row(turn / 8.0)?);
            let mut steps: Vec<f64> = equator.windows(2).map(|p| p[1].0 - p[0].0).collect();
            steps.sort_unstable_by(f64::total_cmp);
            let step = steps[steps.len() / 2];
            let same = |a: f64, b: f64| (a - b).abs() <= step.abs() * 1e-9;
            let even = steps.iter().filter(|s| same(**s, step)).count() + 1 >= steps.len();
            let cylindrical = equator.iter().zip(&north).all(|(e, n)| same(e.0, n.0) && same(e.1, equator[0].1) && same(n.1, north[0].1));
            (step.is_finite() && step != 0.0 && even && cylindrical).then(|| step.abs() * 24.0)
        })
    }

    /// Source pixel/line to source georeferenced coordinates.
    fn src_to_geo(&self, c: f64, r: f64) -> Option<(f64, f64)> {
        let (c, r) = if self.src_gcp.is_some() { (c * self.src_scale.0, r * self.src_scale.1) } else { (c, r) };
        match &self.src_gcp {
            Some(Georef::Geolocation(g)) => g.to_geo(c, r),
            Some(Georef::Gcp(g)) => Some(g.to_geo(c, r)),
            Some(Georef::Rpc(t)) => t.to_geo(c, r, 0.0),
            None => Some(apply_gt(&self.src_gt, c, r)),
        }
    }

    /// Source georeferenced coordinates to source pixel/line.
    fn geo_to_src(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        match &self.src_gcp {
            Some(Georef::Geolocation(g)) => g.to_pixel(x, y),
            Some(Georef::Gcp(g)) => Some(g.to_pixel(x, y)),
            Some(Georef::Rpc(t)) => t.to_pixel(x, y, 0.0),
            None => return Some(apply_gt(&self.src_inv, x, y)),
        }
        .map(|(c, r)| (c / self.src_scale.0, r / self.src_scale.1))
    }

    fn set_dst_gt(&mut self, gt: [f64; 6]) {
        self.sum_batches.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
        self.dst_gt = gt;
        self.dst_inv = invert_gt(&gt).unwrap_or(IDENTITY);
    }

    fn check_policy(&self) -> Result<()> {
        if let Some((fwd, inv)) = self.ct.as_deref() {
            fwd.check_policy()?;
            inv.check_policy()?;
        }
        Ok(())
    }

    #[inline]
    fn reproject(&self, dst_to_src: bool, x: f64, y: f64) -> Option<(f64, f64)> {
        let r = match self.ct.as_deref() {
            None => Some((x, y)),
            Some((fwd, inv)) => {
                let transform = if dst_to_src { inv } else { fwd };
                match &self.policy_error {
                    None => transform.transform(x, y).ok(),
                    Some(error) => Self::reproject_recording(transform, error, x, y),
                }
            }
        };
        r.filter(|(a, b)| a.is_finite() && b.is_finite())
    }

    /// A point transformed under strict options, its refusal recorded in `error`. It is a function
    /// of its own to keep [`GenImgProj::reproject`], which every point goes through, inlined.
    #[cold]
    #[inline(never)]
    fn reproject_recording(transform: &Transformer, error: &Mutex<Option<Error>>, x: f64, y: f64) -> Option<(f64, f64)> {
        transform.transform_domain(x, y).unwrap_or_else(|err| {
            error.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(err);
            None
        })
    }

    fn point(&self, dst_to_src: bool, x: f64, y: f64) -> Option<(f64, f64)> {
        if dst_to_src {
            let (gx, gy) = apply_gt(&self.dst_gt, x, y);
            let (sx, sy) = self.reproject(true, gx, gy)?;
            self.geo_to_src(sx, sy)
        } else {
            let (gx, gy) = self.src_to_geo(x, y)?;
            let (dx, dy) = self.reproject(false, gx, gy)?;
            Some(apply_gt(&self.dst_inv, dx, dy))
        }
    }

    fn transform(&self, dst_to_src: bool, x: &mut [f64], y: &mut [f64], ok: &mut [bool]) -> bool {
        if dst_to_src && let Some(Georef::Rpc(rpc)) = &self.src_gcp {
            // All the points to longitude and latitude, then through the RPCs at once, as GDAL
            // transforms them (a row of points at one latitude samples one row of a DEM).
            for i in 0..x.len() {
                let (gx, gy) = apply_gt(&self.dst_gt, x[i], y[i]);
                match self.reproject(true, gx, gy) {
                    Some((a, b)) => {
                        x[i] = a;
                        y[i] = b;
                        ok[i] = true;
                    }
                    None => {
                        x[i] = f64::INFINITY;
                        y[i] = f64::INFINITY;
                        ok[i] = false;
                    }
                }
            }
            rpc.to_pixel_many(x, y, None, ok);
            for i in 0..x.len() {
                x[i] /= self.src_scale.0;
                y[i] /= self.src_scale.1;
            }
            return true;
        }
        for i in 0..x.len() {
            match self.point(dst_to_src, x[i], y[i]) {
                Some((a, b)) => {
                    x[i] = a;
                    y[i] = b;
                    ok[i] = true;
                }
                None => ok[i] = false,
            }
        }
        true
    }

    /// Whether [`GenImgProj::transform`] gives each point what it gives it alone, whichever points
    /// come with it. Points to an RPC source's pixels are not: a long row of them samples a row of
    /// the DEM together.
    fn pointwise(&self, dst_to_src: bool) -> bool {
        !(dst_to_src && matches!(self.src_gcp, Some(Georef::Rpc(_))))
    }
}

fn same_crs(a: &SpatialRef, b: &SpatialRef) -> bool {
    a.is_unknown() || b.is_unknown() || a.same_as(b)
}

/// GDAL's approximate transformer: along a row of points, transforms the ends and the middle
/// exactly and interpolates linearly when the middle's error is below the threshold, else splits
/// the row in two and recurses.
struct Approx<'a> {
    base: &'a GenImgProj,
    max_error: f64,
    /// Stable-grid sampling checks an extra fixed subpixel point before accepting
    /// interpolation, so periodic transforms cannot alias all three primary anchors.
    check_aliasing: bool,
}

impl Approx<'_> {
    fn transform(&self, inv: bool, x: &mut [f64], y: &mut [f64], ok: &mut [bool]) -> bool {
        self.transform_part(inv, x, y, ok, 0..x.len())
    }

    /// [`Approx::transform`] for the points in `need` only. Each of them comes out as `transform`
    /// gives it: a point depends on the row's ends and on the points the interpolation is checked
    /// at, which are transformed whatever `need` is, not on which other points are computed. The
    /// other points are left as they are, or computed too.
    fn transform_part(&self, inv: bool, x: &mut [f64], y: &mut [f64], ok: &mut [bool], need: std::ops::Range<usize>) -> bool {
        let n = x.len();
        if n == 0 {
            return true;
        }
        let mid = (n - 1) / 2;
        if n <= 5 || y[0] != y[n - 1] || y[0] != y[mid] || x[0] == x[n - 1] || x[0] == x[mid] || self.max_error == 0.0 {
            return self.exact(inv, x, y, ok, 0..n, &need);
        }
        let mut xs = [x[0], x[mid], x[n - 1]];
        let mut ys = [y[0], y[mid], y[n - 1]];
        let mut oks = [false; 3];
        if !self.base.transform(inv, &mut xs, &mut ys, &mut oks) || !oks.iter().all(|b| *b) {
            return self.exact(inv, x, y, ok, 0..n, &need);
        }
        self.internal(inv, x, y, ok, (xs, ys), need)
    }

    /// Transforms the points of `range` exactly: those also in `need`, or all of them when the
    /// base transformer does not transform each point alone.
    fn exact(
        &self,
        inv: bool,
        x: &mut [f64],
        y: &mut [f64],
        ok: &mut [bool],
        range: std::ops::Range<usize>,
        need: &std::ops::Range<usize>,
    ) -> bool {
        let range = if self.base.pointwise(inv) { range.start.max(need.start)..range.end.min(need.end) } else { range };
        if range.is_empty() {
            return true;
        }
        self.base.transform(inv, &mut x[range.clone()], &mut y[range.clone()], &mut ok[range])
    }

    fn internal(
        &self,
        inv: bool,
        x: &mut [f64],
        y: &mut [f64],
        ok: &mut [bool],
        (xs, ys): ([f64; 3], [f64; 3]),
        need: std::ops::Range<usize>,
    ) -> bool {
        let n = x.len();
        let mid = (n - 1) / 2;
        let dx = (xs[2] - xs[0]) / (x[n - 1] - x[0]);
        let dy = (ys[2] - ys[0]) / (x[n - 1] - x[0]);
        let error = ((xs[0] + dx * (x[mid] - x[0])) - xs[1]).abs() + ((ys[0] + dy * (x[mid] - x[0])) - ys[1]).abs();
        if error > self.max_error {
            // The ends and the middle, transformed already, where they are needed.
            let anchors = |x: &mut [f64], y: &mut [f64], ok: &mut [bool], at: &[(usize, usize)]| {
                for &(i, k) in at {
                    if need.contains(&i) {
                        x[i] = xs[k];
                        y[i] = ys[k];
                        ok[i] = true;
                    }
                }
            };
            let (a, b, c) = ((mid - 1) / 2, mid - 1, mid + (n - mid - 1) / 2);
            let mut xm = [x[a], x[b], x[c]];
            let mut ym = [y[a], y[b], y[c]];
            let mut om = [false; 3];
            let base1 = mid <= 5 || y[0] != y[b] || y[0] != y[a] || x[0] == x[b] || x[0] == x[a];
            let base2 = n - mid <= 5 || y[mid] != y[n - 1] || y[mid] != y[c] || x[mid] == x[n - 1] || x[mid] == x[c];
            let success = if !base1 && !base2 {
                self.base.transform(inv, &mut xm, &mut ym, &mut om)
            } else if !base1 {
                om[2] = true;
                self.base.transform(inv, &mut xm[..2], &mut ym[..2], &mut om[..2])
            } else if !base2 {
                om[0] = true;
                om[1] = true;
                self.base.transform(inv, &mut xm[2..], &mut ym[2..], &mut om[2..])
            } else {
                false
            };
            if !success || !om.iter().all(|b| *b) {
                let s1 = self.exact(inv, x, y, ok, 1..mid, &need);
                let s2 = self.exact(inv, x, y, ok, mid + 1..n - 1, &need);
                anchors(x, y, ok, &[(0, 0), (mid, 1), (n - 1, 2)]);
                return s1 && s2;
            }
            if !base1 {
                let first = need.start.min(mid)..need.end.min(mid);
                if !first.is_empty() {
                    self.internal(inv, &mut x[..mid], &mut y[..mid], &mut ok[..mid], ([xs[0], xm[0], xm[1]], [ys[0], ym[0], ym[1]]), first);
                }
            } else {
                self.exact(inv, x, y, ok, 1..mid, &need);
                anchors(x, y, ok, &[(0, 0)]);
            }
            if !base2 {
                let second = need.start.max(mid) - mid..need.end.max(mid) - mid;
                if !second.is_empty() {
                    self.internal(
                        inv,
                        &mut x[mid..],
                        &mut y[mid..],
                        &mut ok[mid..],
                        ([xs[1], xm[2], xs[2]], [ys[1], ym[2], ys[2]]),
                        second,
                    );
                }
            } else {
                self.exact(inv, x, y, ok, mid + 1..n - 1, &need);
                anchors(x, y, ok, &[(mid, 1), (n - 1, 2)]);
            }
            return true;
        }
        if self.check_aliasing && self.base.pointwise(inv) {
            let step = (x[n - 1] - x[0]) / (n - 1) as f64 / 2.0;
            let probe = self.base.point(inv, x[0] + step, y[0]);
            let faithful =
                probe.is_some_and(|(px, py)| (px - (xs[0] + dx * step)).abs() + (py - (ys[0] + dy * step)).abs() <= self.max_error);
            if !faithful {
                return self.exact(inv, x, y, ok, 0..n, &need);
            }
        }
        for i in need.rev() {
            let d = x[i] - x[0];
            x[i] = xs[0] + dx * d;
            y[i] = ys[0] + dy * d;
            ok[i] = true;
        }
        true
    }
}

// ─── Output grid ────────────────────────────────────────────────────────────────────────────────

/// The output grid GDAL suggests for a raster reprojected to `dst`: the geotransform, the size
/// and the extent `[min_x, min_y, max_x, max_y]` (for drivers that warp, such as MBTiles).
pub(crate) fn suggested_output(ds: &RasterDataset, dst: &SpatialRef) -> Result<([f64; 6], usize, usize, [f64; 4])> {
    let src = ds.crs();
    let t = GenImgProj::new(ds.geo_transform(), &src, dst)?;
    suggested_warp_output(&t, ds.raster.cols, ds.raster.rows, &src, dst, false)
}

/// The output grid GDAL suggests (`GDALSuggestedWarpOutput2()`) for a raster of `width` x
/// `height` pixels with the geotransform `gt` in the CRS `src`, reprojected to `dst`: the
/// geotransform, the width and the height.
///
/// ```no_run
/// use terrio::crs::SpatialRef;
///
/// let (src, dst) = (SpatialRef::parse("EPSG:32611")?, SpatialRef::parse("EPSG:4326")?);
/// let gt = [699960.0, 30.0, 0.0, 4100040.0, 0.0, -30.0];
/// let (gt, w, h) = terrio::ops::warp::suggested_grid(3660, 3660, gt, &src, &dst)?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn suggested_grid(width: usize, height: usize, gt: [f64; 6], src: &SpatialRef, dst: &SpatialRef) -> Result<([f64; 6], usize, usize)> {
    suggested_grid_with_options(width, height, GridSource::GeoTransform(gt), src, dst, &Default::default())
}

/// What georeferences the source of [`suggested_grid_with_options`].
pub enum GridSource<'a> {
    /// A geotransform.
    GeoTransform([f64; 6]),
    /// GCPs, with a method and a polynomial order (0 for GDAL's default).
    Gcps(&'a [crate::Gcp], super::gcp::GcpMethod, u32),
    /// RPCs, with their transformer's options.
    Rpc(&'a super::rpc::Rpc, &'a super::rpc::RpcOptions),
}

/// The output grid GDAL suggests for a raster of `width` x `height` pixels in `src` reprojected to
/// `dst`, with coordinate operation options.
///
/// # Errors
/// When the source is empty, its transformer cannot be created or `options` leave no coordinate
/// operation between the CRSs.
pub fn suggested_grid_with_options(
    width: usize,
    height: usize,
    source: GridSource<'_>,
    src: &SpatialRef,
    dst: &SpatialRef,
    options: &TransformOptions,
) -> Result<([f64; 6], usize, usize)> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidArgument("the source raster is empty".into()));
    }
    let mut t = match source {
        GridSource::GeoTransform(gt) => GenImgProj::with_options(gt, src, dst, options)?,
        GridSource::Gcps(gcps, method, order) => {
            let g = super::gcp::GcpTransformer::new(gcps, method, order)?;
            GenImgProj::with_georef(src, dst, Georef::Gcp(g), options)?
        }
        GridSource::Rpc(rpc, rpc_options) => {
            let r = super::rpc::RpcTransformer::new(rpc, rpc_options)?;
            GenImgProj::with_georef(src, dst, Georef::Rpc(std::sync::Arc::new(r)), options)?
        }
    };
    if options.only_best || options.allow_ballpark == Some(false) {
        t.policy_error = Some(Mutex::default());
    }
    let grid = suggested_warp_output(&t, width, height, src, dst, false);
    t.take_policy_error()?;
    let (gt, w, h, _) = grid?;
    Ok((gt, w, h))
}

/// The output grid GDAL suggests for a raster of `width` x `height` pixels georeferenced by GCPs
/// (in `src`) reprojected to `dst`, with a GCP method and polynomial `order` (0 for GDAL's
/// default).
pub fn suggested_grid_gcps(
    width: usize,
    height: usize,
    gcps: &[crate::Gcp],
    method: super::gcp::GcpMethod,
    order: u32,
    src: &SpatialRef,
    dst: &SpatialRef,
) -> Result<([f64; 6], usize, usize)> {
    suggested_grid_with_options(width, height, GridSource::Gcps(gcps, method, order), src, dst, &Default::default())
}

/// The output grid GDAL suggests for a raster of `width` x `height` pixels georeferenced by RPCs
/// reprojected to `dst` (its source CRS is WGS 84), with the RPC transformer's options: what
/// `rasterio.warp.calculate_default_transform(..., rpcs=...)` computes.
///
/// # Errors
/// When the RPC transformer cannot be created or too many points fail to transform.
pub fn suggested_grid_rpc(
    width: usize,
    height: usize,
    rpc: &super::rpc::Rpc,
    options: &super::rpc::RpcOptions,
    dst: &SpatialRef,
) -> Result<([f64; 6], usize, usize)> {
    let src = SpatialRef::from_epsg(4326)?;
    suggested_grid_with_options(width, height, GridSource::Rpc(rpc, options), &src, dst, &Default::default())
}

/// [`suggested_output_of_any_size`], refused when it is empty.
fn suggested_warp_output(
    t: &GenImgProj,
    w: usize,
    h: usize,
    src_srs: &SpatialRef,
    dst_srs: &SpatialRef,
    round_up: bool,
) -> Result<([f64; 6], usize, usize, [f64; 4])> {
    let suggested = suggested_output_of_any_size(t, w, h, src_srs, dst_srs, round_up)?;
    if suggested.is_empty() {
        return Err(Error::InvalidData("the computed output size is empty".into()));
    }
    Ok((suggested.transform, suggested.width, suggested.height, suggested.extent))
}

struct SuggestedWarpOutput {
    transform: [f64; 6],
    width: usize,
    height: usize,
    extent: [f64; 4],
    /// The transformed extent before rounding to the suggested pixel size.
    sampled_extent: [f64; 4],
}

impl SuggestedWarpOutput {
    fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// GDAL's `GDALSuggestedWarpOutput2()`: the extent of the transformed source and a square pixel
/// size that keeps the number of pixels along the diagonal.
///
/// `round_up` is GDAL's `GDAL_SWO_ROUND_UP_SIZE`, which `gdalwarp -r sum` passes so that the
/// output covers every source pixel: the size is `ceil(n - 1e-5)` rather than `n` rounded to the
/// nearest (GDAL 3.13.0).
///
/// A small source on both sides of the antimeridian can be as wide as the world and less than a
/// pixel high. An empty grid can still provide a finite resolution and the bounds of its source.
fn suggested_output_of_any_size(
    t: &GenImgProj,
    w: usize,
    h: usize,
    src_srs: &SpatialRef,
    dst_srs: &SpatialRef,
    round_up: bool,
) -> Result<SuggestedWarpOutput> {
    let (wf, hf) = (w as f64, h as f64);
    if t.ct.is_none() && t.src_gt[2] == 0.0 && t.src_gt[4] == 0.0 && t.src_gcp.is_none() && t.dst_gt == IDENTITY {
        let mut gt = t.src_gt;
        let mut ext = [gt[0], gt[3] + hf * gt[5], gt[0] + wf * gt[1], gt[3]];
        // South-up: the output is north-up, over the same extent.
        if gt[5] >= 0.0 {
            gt[3] += hf * gt[5];
            gt[5] = -gt[5];
            ext.swap(1, 3);
        }
        return Ok(SuggestedWarpOutput { transform: gt, width: w, height: h, extent: ext, sampled_extent: ext });
    }
    let steps = ((w.min(h) as f64 / 50.0 + 0.5) as usize).clamp(20, 100);
    let step = 1.0 / steps as f64;
    let ratio = |i: usize| if i == steps { 1.0 } else { i as f64 * step };
    let n1 = steps + 1;
    let mut xs = Vec::with_capacity(4 * n1);
    let mut ys = Vec::with_capacity(4 * n1);
    for edge in 0..4 {
        for i in 0..=steps {
            let r = ratio(i);
            let (x, y) = match edge {
                0 => (r * wf, 0.0),
                1 => (r * wf, hf),
                2 => (0.0, r * hf),
                _ => (wf, r * hf),
            };
            xs.push(x);
            ys.push(y);
        }
    }
    let (in_x, in_y) = (xs.clone(), ys.clone());
    let mut ok = vec![false; xs.len()];
    t.transform(false, &mut xs, &mut ys, &mut ok);
    let mut failed = ok.iter().filter(|b| !**b).count();
    if failed == 0 {
        let (mut rx, mut ry, mut rok) = (xs.clone(), ys.clone(), vec![false; xs.len()]);
        t.transform(true, &mut rx, &mut ry, &mut rok);
        for i in 0..rx.len() {
            if !rok[i] || (rx[i] - in_x[i]).abs() > wf / steps as f64 || (ry[i] - in_y[i]).abs() > hf / steps as f64 {
                failed += 1;
                break;
            }
        }
    }
    let grid = failed > 0;
    if grid {
        xs.clear();
        ys.clear();
        for j in 0..=steps {
            for i in 0..=steps {
                xs.push(ratio(i) * wf);
                ys.push(ratio(j) * hf);
            }
        }
        ok = vec![false; xs.len()];
        t.transform(false, &mut xs, &mut ys, &mut ok);
    }
    let n = xs.len();
    let (mut minx, mut miny, mut maxx, mut maxy) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let mut got = false;
    let mut add = |x: f64, y: f64, got: &mut bool| {
        if *got {
            minx = minx.min(x);
            miny = miny.min(y);
            maxx = maxx.max(x);
            maxy = maxy.max(y);
        } else {
            *got = true;
            (minx, maxx, miny, maxy) = (x, x, y, y);
        }
    };
    failed = 0;
    for i in 0..n {
        let (xi, yi) = if grid {
            (i % n1, i / n1)
        } else if i < 2 * n1 {
            (i % n1, if i < n1 { 0 } else { steps })
        } else {
            (0, 0)
        };
        if xi > 0 && (ok[i - 1] || ok[i]) {
            let (mut xob, mut xoa) = (xs[i - 1], xs[i]);
            let mut xib = (xi - 1) as f64 * wf / steps as f64;
            let mut xia = xi as f64 * wf / steps as f64;
            let (mut inv_b, mut inv_a) = (!ok[i - 1], !ok[i]);
            let mut iter = 0;
            while (inv_b || inv_a || xob * xoa < 0.0) && iter < 16 {
                let xm = (xib + xia) / 2.0;
                let ym = yi as f64 * hf / steps as f64;
                if let Some((x, y)) = t.point(false, xm, ym) {
                    add(x, y, &mut got);
                    if inv_b || xob * x < 0.0 {
                        inv_a = false;
                        xia = xm;
                        xoa = x;
                    } else {
                        inv_b = false;
                        xob = x;
                        xib = xm;
                    }
                } else if inv_b {
                    xib = xm;
                } else if inv_a {
                    xia = xm;
                } else {
                    break;
                }
                iter += 1;
            }
        }
        if !ok[i] {
            failed += 1;
            continue;
        }
        add(xs[i], ys[i], &mut got);
    }
    if !got || failed + 10 > n {
        return Err(Error::Crs(format!("too many points ({failed} out of {n}) failed to transform")));
    }

    // Geographic output: the poles, and GDAL's TransformBounds() of the source extent.
    let dst_geographic = dst_srs.is_geographic() && t.dst_gt == IDENTITY;
    let mut geographic_deg = false;
    if let Some((fwd, inv)) = t.ct.as_deref() {
        if dst_geographic && !src_srs.is_geographic() {
            geographic_deg = true;
            for sign in [-1.0f64, 1.0] {
                let lat = 90.0 * sign;
                // This probe may be outside the source footprint. Apply strict policy to its
                // forward transform only after establishing that it falls within the source.
                if let Ok((px, py)) = inv.transform(0.0, lat)
                    && px.is_finite()
                    && py.is_finite()
                {
                    let (c, r) = t.geo_to_src(px, py).unwrap_or((f64::NAN, f64::NAN));
                    if (-1e-5..=wf + 1e-5).contains(&c)
                        && (-1e-5..=hf + 1e-5).contains(&r)
                        && let Some((_, y2)) = t.reproject(false, px, py)
                        && (y2 - lat).abs() <= 1e-6
                    {
                        minx = -180.0;
                        maxx = 180.0;
                        if sign < 0.0 {
                            miny = lat;
                        } else {
                            maxy = lat;
                        }
                    }
                }
            }
        }
        let gt = &t.src_gt;
        if gt[2] == 0.0 && gt[4] == 0.0 && t.src_gcp.is_none() {
            let (x1, y1) = (gt[0] + gt[1] * wf, gt[3] + gt[5] * hf);
            let source_bounds = (gt[0].min(x1), gt[3].min(y1), gt[0].max(x1), gt[3].max(y1));
            let bounds = if t.policy_error.is_some() {
                fwd.transform_bounds_domain(source_bounds, 2)?
            } else {
                super::transform_bounds(fwd, source_bounds, 2).ok()
            };
            if let Some(b) = bounds {
                minx = minx.min(b.0);
                miny = miny.min(b.1);
                maxx = maxx.max(b.2);
                maxy = maxy.max(b.3);
            }
        }
    }

    let sampled_extent = [minx, miny, maxx, maxy];
    let (mut ddx, mut ddy) = (0.0, 0.0);
    if ok[0] && ok[n - 1] {
        ddx = xs[n - 1] - xs[0];
        ddy = ys[n - 1] - ys[0];
    }
    if ddx == 0.0 || ddy == 0.0 {
        ddx = maxx - minx;
        ddy = maxy - miny;
    }
    let diagonal = (ddx * ddx + ddy * ddy).sqrt();
    let pixel = diagonal / (wf * wf + hf * hf).sqrt();
    let size = |n: f64| if round_up { (n - 1e-5).ceil() as usize } else { (n + 0.5) as usize };
    let pixels = size((maxx - minx) / pixel);
    let lines = size((maxy - miny) / pixel);
    let (mut psx, mut psy) = (pixel, pixel);
    let ratios = [0.0, 0.001, 0.01, 0.1, 1.0];
    let border_is_out = |ext: [f64; 4], right: bool, sx: f64, sy: f64| {
        let mut bad = 0;
        for i in 0..21 {
            let r = if i == 20 { 1.0 } else { i as f64 * 0.05 };
            let (ex, ey) = if right { (ext[2], ext[3] - sy * r * lines as f64) } else { (ext[0] + sx * r * pixels as f64, ext[1]) };
            let back = t.point(true, ex, ey).and_then(|(c, r)| t.point(false, c, r));
            match back {
                Some((x, y)) if (x - ex).abs() <= sx && (y - ey).abs() <= sy => {}
                _ => bad += 1,
            }
        }
        bad == 21
    };
    // An axis without a pixel keeps the extent as it is.
    for r in ratios.into_iter().filter(|_| pixels > 0) {
        let try_x = psx - psx * r / pixels as f64;
        let ext = [minx, maxy - lines as f64 * psy, minx + pixels as f64 * try_x, maxy];
        if !border_is_out(ext, true, try_x, psy) {
            psx = try_x;
            break;
        }
    }
    for r in ratios.into_iter().filter(|_| lines > 0) {
        let try_y = psy - psy * r / lines as f64;
        let ext = [minx, maxy - lines as f64 * try_y, minx + pixels as f64 * psx, maxy];
        if !border_is_out(ext, false, psx, try_y) {
            psy = try_y;
            break;
        }
    }
    let new_maxx = if pixels > 0 { minx + pixels as f64 * psx } else { maxx };
    if pixels > 0 && geographic_deg && ((maxx <= 180.0 && new_maxx > 180.0) || maxx == 180.0) {
        maxx = 180.0;
        psx = (maxx - minx) / pixels as f64;
    } else {
        maxx = new_maxx;
    }
    let new_miny = if lines > 0 { maxy - lines as f64 * psy } else { miny };
    if geographic_deg && miny >= -90.0 && new_miny < -90.0 {
        miny = -90.0;
        psy = (maxy - miny) / lines as f64;
    } else {
        miny = new_miny;
    }
    Ok(SuggestedWarpOutput {
        transform: [minx, psx, 0.0, maxy, 0.0, -psy],
        width: pixels,
        height: lines,
        extent: [minx, miny, maxx, maxy],
        sampled_extent,
    })
}

/// A source prepared for warping.
struct Source<'a> {
    transform_options: crate::crs::TransformOptions,
    ds: &'a RasterDataset,
    grid: Grid,
    srs: SpatialRef,
    /// GCPs or RPCs georeferencing the source in place of its geotransform.
    gcp: Option<Georef>,
    pixel_scale: (f64, f64),
    /// The full-resolution pixels each pixel of the level read stands for, which a `sum` counts it
    /// for: [`WarpOptions::sum_scale`], times `pixel_scale.0 * pixel_scale.1` for an overview.
    sum_scale: f64,
}

impl Source<'_> {
    /// The transformer from this source's pixels to the output CRS.
    fn transformer(&self, dst_srs: &SpatialRef) -> Result<GenImgProj> {
        let mut t = GenImgProj::with_options(
            if self.gcp.is_some() { IDENTITY } else { self.grid.geo_transform },
            &self.srs,
            dst_srs,
            &self.transform_options,
        )?;
        t.src_gcp = self.gcp.clone();
        if t.src_gcp.is_some() {
            t.src_poles_srs = None;
        }
        t.src_scale = self.pixel_scale;
        Ok(t)
    }
}

/// The output resolution, `None` when unset, as a crop to the cutline takes one with a zero.
fn set_resolution(o: &WarpOptions) -> Option<(f64, f64)> {
    o.resolution.filter(|&(x, y)| !o.crop_to_cutline || (x != 0.0 && y != 0.0))
}

/// The output grid `gdalwarp` would create (`GDALWarpCreateOutput()`).
fn output_grid(sources: &[Source], dst_srs: &SpatialRef, o: &WarpOptions, te: Option<(f64, f64, f64, f64)>) -> Result<Grid> {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = te.unwrap_or((0.0, 0.0, 0.0, 0.0));
    let mut have_te = te.is_some();
    let (xres, yres) = o.resolution.unwrap_or((0.0, 0.0));
    let (force_w, force_h) = o.size.unwrap_or((0, 0));
    // An infinite, NaN or negative resolution clamps to a side of one pixel below. Zero is an unset one.
    if !(xres.is_finite() && yres.is_finite() && xres >= 0.0 && yres >= 0.0) {
        return Err(Error::InvalidArgument(format!("invalid output resolution: {xres} x {yres}")));
    }
    let (mut xres, mut yres) = set_resolution(o).unwrap_or((0.0, 0.0));

    // Geographic to Mercator: clamp the latitudes to ±85.0511°.
    if sources.len() == 1 && !have_te && is_mercator(dst_srs) && sources[0].srs.is_geographic() && sources[0].gcp.is_none() {
        const MAX_LAT: f64 = 85.0511287798066;
        let (x0, y0, x1, y1) = sources[0].grid.bounds();
        if x0 >= -180.0 - 1e-3 && x1 <= 180.0 + 1e-3 && ((y1 > MAX_LAT && y0 < MAX_LAT) || (y1 > -MAX_LAT && y0 < -MAX_LAT)) {
            let t = Transformer::new(&sources[0].srs, dst_srs)?;
            if let (Ok(ll), Ok(ur)) = (t.transform(x0.max(-180.0), y0.max(-MAX_LAT)), t.transform(x1.min(180.0), y1.min(MAX_LAT))) {
                (min_x, min_y, max_x, max_y) = (ll.0, ll.1, ur.0, ur.1);
                have_te = true;
            }
        }
    }

    let needs_suggested = !(((force_w != 0 && force_h != 0) || (xres != 0.0 && yres != 0.0)) && have_te);
    let te_without_res = have_te && force_w == 0 && force_h == 0 && xres == 0.0 && yres == 0.0;

    let (mut wmin_x, mut wmax_x, mut wmin_y, mut wmax_y, mut wres_x, mut wres_y) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let mut has_suggested_grid = false;
    let mut sampled_extent: Option<[f64; 4]> = None;
    let mut res_from_te = f64::INFINITY;
    let mut unique: Option<GenImgProj> = None;
    for s in sources {
        let t = s.transformer(dst_srs)?;
        if te_without_res {
            res_from_te = res_from_te.min(resolution_from_target_extent(&t, &s.grid, (min_x, min_y, max_x, max_y)));
        }
        let (mut gt, mut ext) = ([0.0; 6], [0.0; 4]);
        if needs_suggested {
            let round_up = o.resampling == Resampling::Sum;
            if sources.len() == 1 {
                let (g, _, _, e) = suggested_warp_output(&t, s.grid.width, s.grid.height, &s.srs, dst_srs, round_up)?;
                (gt, ext) = (g, e);
            } else {
                let suggested = suggested_output_of_any_size(&t, s.grid.width, s.grid.height, &s.srs, dst_srs, round_up)?;
                (gt, ext) = (suggested.transform, suggested.extent);
                if suggested.is_empty() {
                    let [left, bottom, right, top] = suggested.sampled_extent;
                    sampled_extent = Some(sampled_extent.map_or(suggested.sampled_extent, |old| {
                        [old[0].min(left), old[1].min(bottom), old[2].max(right), old[3].max(top)]
                    }));
                    let valid_resolution = |v: f64| if v.is_finite() && v > 0.0 { v } else { f64::INFINITY };
                    (gt[1], gt[5]) = (valid_resolution(gt[1]), -valid_resolution(gt[5].abs()));
                } else {
                    has_suggested_grid = true;
                }
            }
        }
        let sgt = s.grid.geo_transform;
        if needs_suggested
            && s.gcp.is_none()
            && xres == 0.0
            && yres == 0.0
            && force_w == 0
            && force_h == 0
            && sgt[2] == 0.0
            && sgt[4] == 0.0
            && sgt[5] < 0.0
            && same_crs(&s.srs, dst_srs)
        {
            gt = sgt;
            ext = [sgt[0], sgt[3] + s.grid.height as f64 * sgt[5], sgt[0] + s.grid.width as f64 * sgt[1], sgt[3]];
            res_from_te = f64::INFINITY;
        }
        if needs_suggested {
            if wmax_x == 0.0 && wmin_x == 0.0 {
                (wmin_x, wmax_x, wmax_y, wmin_y, wres_x, wres_y) = (ext[0], ext[2], ext[3], ext[1], gt[1], gt[5].abs());
            } else {
                wmin_x = wmin_x.min(ext[0]);
                wmax_x = wmax_x.max(ext[2]);
                wmax_y = wmax_y.max(ext[3]);
                wmin_y = wmin_y.min(ext[1]);
                wres_x = wres_x.min(gt[1]);
                wres_y = wres_y.min(gt[5].abs());
            }
        }
        if sources.len() == 1 {
            unique = Some(t);
        }
    }
    if !has_suggested_grid && let Some(bounds) = sampled_extent {
        // When all suggestions are empty, explicit sizing uses the source extents before rounding.
        if !have_te {
            [wmin_x, wmin_y, wmax_x, wmax_y] = bounds;
        }
        (wres_x, wres_y) = (f64::INFINITY, f64::INFINITY);
    }
    if res_from_te.is_finite() {
        wres_x = res_from_te;
        wres_y = res_from_te;
    }

    let mut gt = [0.0; 6];
    let (mut pixels, mut lines) = (0usize, 0usize);
    if needs_suggested {
        gt = [wmin_x, wres_x, 0.0, wmax_y, 0.0, -wres_y];
        pixels = ((wmax_x - wmin_x) / wres_x).round() as usize;
        lines = ((wmax_y - wmin_y) / wres_y).round() as usize;
    }
    let px_from = |min_x: f64, max_x: f64, xres: f64| ((max_x - min_x) / xres).round().max(1.0);
    let consistent = force_w != 0
        && force_h != 0
        && xres != 0.0
        && yres != 0.0
        && have_te
        && ((max_x - min_x) / xres - force_w as f64).abs() <= 1e-8
        && ((max_y - min_y) / yres - force_h as f64).abs() <= 1e-8;
    if consistent {
        gt = [min_x, xres, 0.0, max_y, 0.0, -yres];
        pixels = force_w;
        lines = force_h;
    } else if xres != 0.0 && yres != 0.0 {
        let mut detect_blank = false;
        if !have_te {
            detect_blank = needs_suggested;
            min_x = gt[0];
            max_x = gt[0] + gt[1] * pixels as f64;
            max_y = gt[3];
            min_y = gt[3] + gt[5] * lines as f64;
            // No source gave a resolution to round the extent to.
            if pixels == 0 || lines == 0 {
                (max_x, min_y) = (wmax_x, wmin_y);
            }
        }
        // As GDAL, a crop to the touched pixels takes multiples of the resolution too, unless it starts
        // from the source's pixel edges. It keeps blank borders: GDAL 3.13.3 enables the search for them
        // here, but its loop starts from an empty size and never runs.
        if o.target_aligned_pixels || (o.crop_to_cutline && o.cutline_all_touched && !crops_on_source_edges(&sources[0], dst_srs, o)) {
            if needs_suggested {
                detect_blank = true;
            }
            const EPS: f64 = 1e-8;
            min_x = (min_x / xres + EPS).floor() * xres;
            max_x = (max_x / xres - EPS).ceil() * xres;
            min_y = (min_y / yres + EPS).floor() * yres;
            max_y = (max_y / yres - EPS).ceil() * yres;
        }
        let update = |min_x: f64, min_y: f64, max_x: f64, max_y: f64| -> Result<([f64; 6], usize, usize)> {
            // Before the blank-edge search below, which walks whole edges, and as `rasterize` does.
            let (fx, fy) = (((max_x - min_x) / xres).round(), ((max_y - min_y).abs() / yres).round());
            if !(fx < i32::MAX as f64 && fy < i32::MAX as f64) {
                return Err(Error::InvalidArgument(format!("invalid computed output raster size: {fx} x {fy}")));
            }
            let p = px_from(min_x, max_x, xres) as usize;
            let l = ((max_y - min_y).abs() / yres).round().max(1.0) as usize;
            Ok(([min_x, xres, 0.0, max_y, 0.0, if max_y > min_y { -yres } else { yres }], p, l))
        };
        if detect_blank && let Some(t) = unique.as_mut() {
            let (sw, sh) = (sources[0].grid.width as f64, sources[0].grid.height as f64);
            loop {
                let (g, p, l) = update(min_x, min_y, max_x, max_y)?;
                if p <= 1 && l <= 1 {
                    break;
                }
                t.set_dst_gt(g);
                let blank = |mut pts: &mut dyn Iterator<Item = (f64, f64)>, is_ok: &dyn Fn(f64, f64) -> bool| {
                    !Iterator::any(&mut pts, |(x, y)| t.point(true, x, y).is_some_and(|(a, b)| is_ok(a, b)))
                };
                let top = blank(&mut (0..p).map(|i| (i as f64 + 0.5, 0.5)), &|_, y| y >= 0.0);
                let bottom = blank(&mut (0..p).map(|i| (i as f64 + 0.5, l as f64 - 0.5)), &|_, y| y <= sh);
                let left = blank(&mut (0..l).map(|i| (0.5, i as f64 + 0.5)), &|x, _| x >= 0.0);
                let right = blank(&mut (0..l).map(|i| (p as f64 - 0.5, i as f64 + 0.5)), &|x, _| x <= sw);
                if !(top || bottom || left || right) {
                    break;
                }
                if top {
                    if max_y - min_y <= 2.0 * yres {
                        break;
                    }
                    max_y -= yres;
                }
                if bottom {
                    if max_y - min_y <= 2.0 * yres {
                        break;
                    }
                    min_y += yres;
                }
                if left {
                    if max_x - min_x <= 2.0 * xres {
                        break;
                    }
                    min_x += xres;
                }
                if right {
                    if max_x - min_x <= 2.0 * xres {
                        break;
                    }
                    max_x -= xres;
                }
            }
        }
        (gt, pixels, lines) = update(min_x, min_y, max_x, max_y)?;
    } else if force_w != 0 && force_h != 0 {
        if !have_te {
            (min_x, max_x, max_y, min_y) = (wmin_x, wmax_x, wmax_y, wmin_y);
        }
        xres = (max_x - min_x) / force_w as f64;
        yres = (max_y - min_y) / force_h as f64;
        gt = [min_x, xres, 0.0, max_y, 0.0, -yres];
        pixels = force_w;
        lines = force_h;
    } else if force_w != 0 {
        if !have_te {
            (min_x, max_x, max_y, min_y) = (wmin_x, wmax_x, wmax_y, wmin_y);
        }
        xres = (max_x - min_x) / force_w as f64;
        yres = xres;
        gt = [min_x, xres, 0.0, max_y, 0.0, if max_y > min_y { -yres } else { yres }];
        pixels = force_w;
        lines = ((max_y - min_y).abs() / yres).round().max(1.0) as usize;
    } else if force_h != 0 {
        if !have_te {
            (min_x, max_x, max_y, min_y) = (wmin_x, wmax_x, wmax_y, wmin_y);
        }
        yres = (max_y - min_y) / force_h as f64;
        xres = yres.abs();
        gt = [min_x, xres, 0.0, max_y, 0.0, -yres];
        pixels = px_from(min_x, max_x, xres) as usize;
        lines = force_h;
    } else if have_te {
        let (rx, ry) = (gt[1], gt[5].abs());
        pixels = px_from(min_x, max_x, rx) as usize;
        lines = ((max_y - min_y).abs() / ry).round().max(1.0) as usize;
        xres = (max_x - min_x) / pixels as f64;
        yres = (max_y - min_y) / lines as f64;
        gt = [min_x, xres, 0.0, max_y, 0.0, -yres];
    }
    if pixels == 0 || lines == 0 {
        return Err(Error::InvalidArgument("the output would be empty".into()));
    }
    Ok(Grid { width: pixels, height: lines, geo_transform: gt })
}

/// The output grid of [`WarpOptions::dst_transform`] and [`WarpOptions::size`].
fn given_grid(gt: [f64; 6], o: &WarpOptions) -> Result<Grid> {
    let Some((width, height)) = o.size.filter(|(w, h)| *w != 0 && *h != 0) else {
        return Err(Error::InvalidArgument("an output geotransform needs an output size, both non-zero".into()));
    };
    if o.extent.is_some() || o.resolution.is_some() || o.target_aligned_pixels || o.crop_to_cutline {
        return Err(Error::InvalidArgument(
            "an output geotransform excludes an extent, a resolution, -tap and cropping to the cutline".into(),
        ));
    }
    if !gt.iter().all(|v| v.is_finite()) || invert_gt(&gt).is_none() {
        return Err(Error::InvalidArgument("the output geotransform is not invertible".into()));
    }
    Ok(Grid { width, height, geo_transform: gt })
}

/// The resolution of the source, in output units, over the target extent (`gdalwarp` with `-te`
/// and no `-tr` or `-ts`).
fn resolution_from_target_extent(t: &GenImgProj, grid: &Grid, te: (f64, f64, f64, f64)) -> f64 {
    let (nx, ny) = (10, 10);
    let eps = (te.2 - te.0).min((te.3 - te.1).abs()) / 1000.0;
    let mut pts = Vec::with_capacity(3 * nx * ny);
    for iy in 0..ny {
        for ix in 0..nx {
            let x = te.0 + ix as f64 * (te.2 - te.0) / (nx - 1) as f64;
            let y = te.1 + iy as f64 * (te.3 - te.1) / (ny - 1) as f64;
            pts.push((x, y));
            pts.push((if ix == nx - 1 { x - eps } else { x + eps }, y));
            pts.push((x, if iy == ny - 1 { y - eps } else { y + eps }));
        }
    }
    let gt = grid.geo_transform;
    let to_src = |x: f64, y: f64| t.reproject(true, x, y);
    let Some((ox, oy)) = to_src(te.0, te.1) else { return f64::INFINITY };
    let pix: Vec<Option<(f64, f64)>> =
        pts.iter().map(|&(x, y)| to_src(x, y).map(|(a, b)| ((a - ox) / gt[1], ((b - oy) / gt[5]).abs()))).collect();
    let dist = |a: (f64, f64), b: (f64, f64)| ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
    let mut pairs = Vec::new();
    for i in (0..pix.len()).step_by(3) {
        if let (Some(p0), Some(p1), Some(p2)) = (pix[i], pix[i + 1], pix[i + 2])
            && p0.0 >= 0.0
            && p0.1 >= 0.0
        {
            let (r1, r2) = (eps.abs() / dist(p0, p1), eps.abs() / dist(p0, p2));
            if r1.is_finite() && r2.is_finite() {
                pairs.push((r1, r2));
            }
        }
    }
    if pairs.is_empty() {
        return f64::INFINITY;
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let m1 = pairs[pairs.len() / 2].0;
    pairs.retain(|p| p.0 > m1 / 10.0);
    if pairs.is_empty() {
        return f64::INFINITY;
    }
    pairs.sort_by(|a, b| a.1.total_cmp(&b.1));
    let m2 = pairs[pairs.len() / 2].1;
    let mut res: Vec<f64> = pairs.iter().filter(|p| p.1 > m2 / 10.0).map(|p| (p.0 + p.1) / 2.0).collect();
    res.sort_by(f64::total_cmp);
    if res.is_empty() {
        return f64::INFINITY;
    }
    let m = res[res.len() / 2];
    res.into_iter().find(|r| *r > m / 10.0).unwrap_or(f64::INFINITY)
}

fn is_mercator(srs: &SpatialRef) -> bool {
    matches!(srs.epsg, Some(3857 | 900913 | 3395 | 3785))
        || srs.to_wkt().is_some_and(|w| {
            let u = w.to_ascii_uppercase();
            u.contains("\"MERCATOR_1SP\"") || u.contains("POPULAR VISUALISATION PSEUDO MERCATOR")
        })
}

// ─── The warp itself ────────────────────────────────────────────────────────────────────────────

/// Resolved source and destination alpha band positions (0-based) for a warp.
#[derive(Debug, Clone)]
struct AlphaLayout {
    /// 0-based source band holding alpha, when alpha masking/density is active.
    src_alpha: Option<usize>,
    /// 0-based output band receiving alpha, when an output alpha band is written.
    dst_alpha: Option<usize>,
    /// 0-based source band indices of the warped data bands (every source band except `src_alpha`).
    data_src: Vec<usize>,
    /// 0-based output band indices of the warped data bands (every output band except `dst_alpha`).
    data_dst: Vec<usize>,
    /// Total number of output bands (`data_src.len() + dst_alpha.is_some()`).
    out_bands: usize,
}

impl AlphaLayout {
    fn resolve(first: &RasterDataset, o: &WarpOptions) -> Result<Self> {
        let src_bands = first.raster.bands;
        if src_bands == 0 {
            return Err(Error::InvalidArgument("source raster has no bands".into()));
        }
        let last_is_alpha = src_bands > 1 && first.band_color_interp(src_bands).eq_ignore_ascii_case("Alpha");
        let src_alpha = match o.src_alpha {
            AlphaBand::Auto => last_is_alpha.then_some(src_bands - 1),
            AlphaBand::None => None,
            AlphaBand::Last => {
                if src_bands <= 1 {
                    return Err(Error::InvalidArgument("source alpha band requires at least two source bands".into()));
                }
                Some(src_bands - 1)
            }
            AlphaBand::Band(b) => {
                if b == 0 || b > src_bands {
                    return Err(Error::InvalidArgument(format!("src_alpha band {b} is out of range 1..={src_bands}")));
                }
                if src_bands <= 1 {
                    return Err(Error::InvalidArgument("source alpha band requires at least two source bands".into()));
                }
                Some(b - 1)
            }
        };
        let data_src: Vec<usize> = (0..src_bands).filter(|&b| Some(b) != src_alpha).collect();
        let data_count = data_src.len();
        let dst_alpha = match o.dst_alpha {
            AlphaBand::Auto => src_alpha.filter(|&b| first.band_color_interp(b + 1).eq_ignore_ascii_case("Alpha")),
            AlphaBand::None => None,
            AlphaBand::Last => Some(data_count),
            AlphaBand::Band(b) => {
                if b == 0 || b > data_count + 1 {
                    return Err(Error::InvalidArgument(format!("dst_alpha band {b} is out of range 1..={}", data_count + 1)));
                }
                Some(b - 1)
            }
        };
        let out_bands = data_count + usize::from(dst_alpha.is_some());
        let data_dst: Vec<usize> = (0..out_bands).filter(|&b| Some(b) != dst_alpha).collect();
        debug_assert_eq!(data_src.len(), data_dst.len());
        Ok(Self { src_alpha, dst_alpha, data_src, data_dst, out_bands })
    }

    fn data_bands(&self) -> usize {
        self.data_src.len()
    }
}

/// GDAL 3.13.3's default `SRC_ALPHA_MAX` / `DST_ALPHA_MAX` for a band data type and optional
/// packed bit width (`NBITS` in `IMAGE_STRUCTURE`), matching `GDALWarpSrcAlphaMasker` /
/// `GDALWarpDstAlphaMasker` in `alg/gdalwarpoperation.cpp`: `2^bits - 1` when `bits` is narrower
/// than the integer container width, `65535` for `UInt16`, `32767` for `Int16`, `127` for `Int8`,
/// and `255` otherwise (including `Float32` and `Float64`, which GDAL scales on `0..255` by
/// default).
fn alpha_max(dt: DataType, bits: Option<u16>) -> f64 {
    let width = match dt {
        DataType::U8 | DataType::I8 => 8,
        DataType::U16 | DataType::I16 => 16,
        DataType::U32 | DataType::I32 => 32,
        _ => 0,
    };
    match bits {
        Some(bits) if (1..width).contains(&bits) => f64::from((1u32 << bits) - 1),
        _ if dt == DataType::U16 => 65535.0,
        _ if dt == DataType::I16 => 32767.0,
        _ if dt == DataType::I8 => 127.0,
        _ => 255.0,
    }
}

/// Builds GDAL 3.13.3's `pafUnifiedSrcDensity` (dropped when every sample is 0 or 1, as
/// `GDALWarpOperation` optimizes binary alpha into `panUnifiedSrcValid`) and the binary
/// alpha validity plane (`density > 0.0`) from a source alpha band slice.
fn build_src_density<T: crate::pixel::Pixel>(alpha: &[T], max: f64) -> (Option<Vec<f32>>, Vec<bool>) {
    let inv_max = (1.0f64 / max) as f32;
    let mut density = Vec::with_capacity(alpha.len());
    let mut valid = Vec::with_capacity(alpha.len());
    let mut all_binary = true;
    for &raw in alpha {
        let v = raw.to_f64();
        let d = if v.is_nan() { 0.0f32 } else { ((v as f32) * inv_max).clamp(0.0, 1.0) };
        let ok = d > 0.0;
        if d != 0.0 && d != 1.0 {
            all_binary = false;
        }
        density.push(d);
        valid.push(ok);
    }
    (if all_binary { None } else { Some(density) }, valid)
}

/// Extracts `(src_density, alpha_valid)` for band `alpha_band` (0-based) of `data`, using the
/// source band's declared `src_type` and optional `NBITS` (`bits`) to compute `SRC_ALPHA_MAX`.
fn build_src_density_data(
    data: &RasterData,
    alpha_band: usize,
    sn: usize,
    src_type: DataType,
    bits: Option<u16>,
) -> (Option<Vec<f32>>, Vec<bool>) {
    let max = alpha_max(src_type, bits);
    crate::pixel::with_data!(data, v => build_src_density(&v[alpha_band * sn..(alpha_band + 1) * sn], max))
}

/// Converts a destination density in `[0.0, 1.0]` to the output alpha band's value,
/// matching GDAL 3.13.3's `GDALWarpDstAlphaMasker` (`alg/gdalwarpoperation.cpp`).
fn dst_density_to_alpha(density: f32, out_type: DataType, bits: Option<u16>) -> f64 {
    let d = density.clamp(0.0, 1.0) as f64;
    let max = alpha_max(out_type, bits);
    let scale = match out_type {
        DataType::U8 | DataType::U16 | DataType::I16 | DataType::U32 | DataType::I32 => max + 0.1,
        _ => max,
    };
    (d * scale).floor().clamp(0.0, max)
}

/// Intersects two optional validity masks.
fn combine_masks(a: Option<Vec<bool>>, b: Option<Vec<bool>>) -> Option<Vec<bool>> {
    match (a, b) {
        (Some(mut a), Some(b)) => {
            a.iter_mut().zip(b).for_each(|(va, vb)| *va &= vb);
            Some(a)
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// What a warp holds of a source ([`Plan::context`]).
#[derive(Clone, Copy)]
enum Held {
    /// The window that all the chunks take: the whole source, or a part of it that is known to hold
    /// it when the source is still to be `read`.
    Whole { read: bool },
    /// The window that the chunks take, with these bytes per pixel.
    Window(usize),
}

/// A warp set up from the sources' metadata: the output grid, type and nodata.
struct Plan<'a> {
    srcs: Vec<Source<'a>>,
    dst_srs: SpatialRef,
    grid: Grid,
    alpha: AlphaLayout,
    /// Number of warped data bands (excluding any source/destination alpha band).
    bands: usize,
    out_type: DataType,
    dst_nodata: Option<f64>,
    /// Output nodata for each warped data band (`bands` entries).
    dst_nodata_data: Vec<Option<f64>>,
    /// Output nodata for each output band (`alpha.out_bands` entries, `None` for an alpha band).
    dst_nodata_all: Vec<Option<f64>>,
}

impl<'a> Plan<'a> {
    /// The source datasets, in input order.
    fn datasets(&self) -> Vec<&'a RasterDataset> {
        self.srcs.iter().map(|s| s.ds).collect()
    }
}

impl<'a> Plan<'a> {
    /// Reads only the sources' metadata.
    fn new(sources: &[&'a RasterDataset], o: &WarpOptions) -> Result<Self> {
        Self::with_rpc_transformer(sources, o, None)
    }

    fn with_rpc_transformer(
        sources: &[&'a RasterDataset],
        o: &WarpOptions,
        supplied_rpc: Option<std::sync::Arc<super::rpc::RpcTransformer>>,
    ) -> Result<Self> {
        let first = sources.first().ok_or_else(|| Error::InvalidArgument("no source rasters".into()))?;
        if !(o.sum_scale.is_finite() && o.sum_scale > 0.0) {
            return Err(Error::InvalidArgument(format!("the sum scale must be a positive number, not {}", o.sum_scale)));
        }
        let mut srcs: Vec<Source> = sources
            .iter()
            .map(|ds| Source {
                ds,
                transform_options: o.transform_options.clone(),
                grid: Grid {
                    width: ds.raster.cols,
                    height: ds.raster.rows,
                    geo_transform: o.src_transform.unwrap_or_else(|| ds.geo_transform()),
                },
                srs: o.src_srs.clone().unwrap_or_else(|| ds.crs()),
                gcp: None,
                pixel_scale: (1.0, 1.0),
                sum_scale: o.sum_scale,
            })
            .collect();
        if (o.geoloc || o.geolocation.is_some())
            && (!o.gcps.is_empty() || o.rpc.is_some() || o.homography.is_some() || o.src_transform.is_some())
        {
            return Err(Error::InvalidArgument("geolocation arrays exclude GCP and RPC georeferencing".into()));
        }
        if o.gcps.is_empty() && o.rpc.is_none() && o.homography.is_none() && o.src_transform.is_none() {
            for (index, source) in srcs.iter_mut().enumerate() {
                if index == 0
                    && let Some(g) = &o.geolocation
                {
                    if o.cutline.is_some() {
                        return Err(Error::Unsupported("cutlines are not supported with geolocation arrays".into()));
                    }
                    source.gcp = Some(Georef::Geolocation(std::sync::Arc::new(g.clone())));
                    if o.src_srs.is_none() {
                        source.srs = SpatialRef::parse_literal(if g.srs().is_empty() { "EPSG:4326" } else { g.srs() })?;
                    }
                    continue;
                }
                if let Some(g) = &source.ds.geolocation {
                    // Preserve affine cutline workflows on datasets that also happen to
                    // carry array metadata. A plain swath has no usable affine fallback.
                    let default_gt = [0.0, 1.0, 0.0, source.grid.height as f64, 0.0, -1.0];
                    if !o.geoloc && o.cutline.is_some() && (source.ds.affine.is_some() || source.ds.geo_transform() != default_gt) {
                        continue;
                    }
                    if o.cutline.is_some() {
                        return Err(Error::Unsupported("cutlines are not supported with geolocation arrays".into()));
                    }
                    source.gcp = Some(Georef::Geolocation(std::sync::Arc::new(super::geolocation::GeolocationTransformer::open(
                        g,
                        source.grid.width,
                        source.grid.height,
                    )?)));
                    if o.src_srs.is_none() {
                        source.srs = SpatialRef::parse_literal(if g.srs.is_empty() { "EPSG:4326" } else { &g.srs })?;
                    }
                } else if o.geoloc {
                    return Err(Error::InvalidArgument("source has no geolocation arrays".into()));
                }
            }
        }
        if !o.gcps.is_empty() {
            if o.cutline.is_some() {
                return Err(Error::Unsupported("cutlines are not supported with GCPs".into()));
            }
            srcs[0].gcp = Some(Georef::Gcp(super::gcp::GcpTransformer::new(&o.gcps, o.gcp_method, o.order)?));
        }
        if let Some(homography) = o.homography {
            if o.cutline.is_some() {
                return Err(Error::Unsupported("cutlines are not supported with homographies".into()));
            }
            srcs[0].gcp = Some(Georef::Gcp(super::gcp::GcpTransformer::from_homography(homography)?));
        }
        if let Some(rpc) = &o.rpc {
            if o.cutline.is_some() {
                return Err(Error::Unsupported("cutlines are not supported with RPCs".into()));
            }
            let transformer = match supplied_rpc {
                Some(transformer) => transformer,
                None => std::sync::Arc::new(super::rpc::RpcTransformer::new(rpc, &o.rpc_options)?),
            };
            srcs[0].gcp = Some(Georef::Rpc(transformer));
            // RPCs give WGS 84 longitudes and latitudes.
            if o.src_srs.is_none() {
                srcs[0].srs = SpatialRef::from_epsg(4326)?;
            }
        }
        let dst_srs = o.dst_srs.clone().unwrap_or_else(|| srcs[0].srs.clone());
        let src_bands = first.raster.bands;
        let layouts: Vec<AlphaLayout> = srcs.iter().map(|s| AlphaLayout::resolve(s.ds, o)).collect::<Result<_>>()?;
        if srcs.iter().any(|s| s.ds.raster.bands != src_bands) {
            return Err(Error::InvalidArgument("all sources must have the same number of bands".into()));
        }
        let alpha = layouts[0].clone();
        if layouts[1..].iter().any(|l| l.data_src != alpha.data_src || l.src_alpha != alpha.src_alpha) {
            return Err(Error::InvalidArgument("all sources must have compatible data and alpha bands".into()));
        }
        let bands = alpha.data_bands();

        // The target extent, in the output CRS.
        let mut te = o.extent;
        if let (Some(b), Some(srs)) = (te, &o.extent_srs)
            && !same_crs(srs, &dst_srs)
        {
            let t = Transformer::with_options(srs, &dst_srs, &o.transform_options)?;
            let bounds = super::transform_bounds(&t, b, 21);
            t.check_policy()?;
            te = Some(bounds?);
        }
        if o.cutline_all_touched && o.cutline.is_none() {
            crate::warnings::warn("cutline_all_touched does nothing without a cutline".into());
        }
        // The cutline, in each source's pixel space, and its extent.
        if o.crop_to_cutline {
            let c = o.cutline.as_ref().ok_or_else(|| Error::InvalidArgument("cropping to the cutline needs a cutline".into()))?;
            te = Some(cutline_extent(c, &srcs[0], &dst_srs, o)?);
        }

        let grid = match o.dst_transform {
            Some(gt) => given_grid(gt, o)?,
            None => output_grid(&srcs, &dst_srs, o, te)?,
        };
        // The same limit as `rasterize`; the grids computed above and the sizes given with `size` both end here.
        if grid.width >= i32::MAX as usize || grid.height >= i32::MAX as usize {
            return Err(Error::InvalidArgument(format!("invalid computed output raster size: {} x {}", grid.width, grid.height)));
        }
        let out_type = o.output_type.unwrap_or(first.raster.data_type);
        // The output's nodata defaults to the source's, unless a destination alpha band is
        // present: GDAL 3.13.3 (`gdalwarp_lib.cpp`) does not inherit source nodata onto the
        // output when destination alpha represents validity instead.
        let dst_nodata_data: Vec<_> = (0..bands)
            .map(|d| match &o.dst_nodata {
                Nodata::Auto if alpha.dst_alpha.is_some() => None,
                Nodata::Auto => src_nodata(&srcs[0], o, alpha.data_src[d]),
                Nodata::None => None,
                v => v.value(d),
            })
            .collect();
        let mut dst_nodata_all = vec![None; alpha.out_bands];
        for (&db, &nd) in alpha.data_dst.iter().zip(&dst_nodata_data) {
            dst_nodata_all[db] = nd;
        }
        let dst_nodata = dst_nodata_data[0];
        Ok(Self { srcs, dst_srs, grid, alpha, bands, out_type, dst_nodata, dst_nodata_data, dst_nodata_all })
    }

    /// Select the input resolution after computing the target grid at full resolution. A `sum`
    /// takes part in the automatic choice (`AUTO`, `AUTO-n`) when [`SUM_AUTO_OVERVIEW`] says so,
    /// and reads a level when given one; the pixels of an overview it reads count for the source
    /// pixels they stand for (see `Source::sum_scale`).
    fn select_overview(&mut self, k: usize, levels: &[(usize, usize)], o: &WarpOptions) -> Result<Option<usize>> {
        let full = self.srcs[k].grid;
        let explicit = matches!(o.overview, OverviewSelection::Level(_));
        // Without stored levels there is nothing to choose; an explicit level still goes to
        // `select`, which warns that it is missing.
        if levels.is_empty() && !explicit {
            return Ok(None);
        }
        if o.resampling == Resampling::Sum && !explicit && !SUM_AUTO_OVERVIEW {
            return Ok(None);
        }
        let ratio = if matches!(o.overview, OverviewSelection::Auto | OverviewSelection::AutoOffset(_)) {
            let t = self.transformer(k)?;
            let explicit_grid = o.dst_transform.is_some()
                || (o.extent.is_some() && (set_resolution(o).is_some() || o.size.is_some_and(|(w, h)| w != 0 && h != 0)));
            if explicit_grid {
                let (mut minx, mut miny, mut maxx, mut maxy) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
                for x in 0..10 {
                    for y in 0..10 {
                        if let Some((c, r)) =
                            t.point(true, self.grid.width as f64 * x as f64 / 9.0, self.grid.height as f64 * y as f64 / 9.0)
                        {
                            minx = minx.min(c);
                            maxx = maxx.max(c);
                            miny = miny.min(r);
                            maxy = maxy.max(r);
                        }
                    }
                }
                ((maxx - minx) / self.grid.width as f64).min((maxy - miny) / self.grid.height as f64)
            } else {
                let source = &self.srcs[k];
                let natural = suggested_output_of_any_size(&t, source.grid.width, source.grid.height, &source.srs, &self.dst_srs, false)?;
                // The mosaic can place a thin sheet even when it has no useful overview ratio.
                if natural.is_empty() { 0.0 } else { 1.0 / natural.transform[1].abs() }
            }
        } else {
            1.0
        };
        let level = o.overview.select(full.width, levels, ratio);
        if let Some(index) = level {
            let (width, height) = levels[index];
            let source = &mut self.srcs[k];
            source.pixel_scale = (full.width as f64 / width as f64, full.height as f64 / height as f64);
            let (sx, sy) = source.pixel_scale;
            // Each pixel of the overview stands for `sx` by `sy` source pixels: exact ratios, also
            // where the factor does not divide the source's size.
            source.sum_scale = o.sum_scale * sx * sy;
            let gt = full.geo_transform;
            source.grid = Grid { width, height, geo_transform: [gt[0], gt[1] * sx, gt[2] * sy, gt[3], gt[4] * sx, gt[5] * sy] };
        }
        Ok(level)
    }

    /// Places source `k`'s level read, `level` (from [`Self::select_overview`]), at the
    /// geotransform its source gives it, `placed`, when the source places it apart from the
    /// scaled transform (see [`WarpSource::overview_geo_transform`]). A source georeferenced by
    /// GCPs or RPCs keeps the scaled level, whose pixels its transformer scales back, and so does
    /// a source given a transform of its own (`src_transform`), which places its levels scaled.
    fn place_overview(&mut self, k: usize, level: Option<usize>, placed: Option<[f64; 6]>, o: &WarpOptions) {
        let source = &mut self.srcs[k];
        if let (Some(_), Some(gt)) = (level, placed)
            && source.gcp.is_none()
            && o.src_transform.is_none()
        {
            source.grid.geo_transform = gt;
        }
    }

    /// The output's initial values for the warped data bands, rounded to its type.
    fn fill_data(&self) -> Vec<f64> {
        self.dst_nodata_data.iter().map(|v| warp_round(v.unwrap_or(0.), self.out_type)).collect()
    }

    /// The output's initial values for every output band (data bands + 0 for any alpha band).
    fn fill_out(&self) -> Vec<f64> {
        let mut fill = vec![0.0; self.alpha.out_bands];
        for (&db, nd) in self.alpha.data_dst.iter().zip(&self.dst_nodata_data) {
            fill[db] = warp_round(nd.unwrap_or(0.), self.out_type);
        }
        fill
    }

    /// The transformer from source `k`'s pixels to the output's.
    fn transformer(&self, k: usize) -> Result<GenImgProj> {
        let mut t = self.srcs[k].transformer(&self.dst_srs)?;
        t.set_dst_gt(self.grid.geo_transform);
        Ok(t)
    }

    /// Source `k`'s nodata values for the warped data bands, band by band.
    fn src_nodata(&self, k: usize, o: &WarpOptions) -> Vec<Option<f64>> {
        let nodata: Vec<Option<f64>> = self.alpha.data_src.iter().map(|&sb| src_nodata(&self.srcs[k], o, sb)).collect();
        usable_src_nodata(nodata, self.srcs[k].ds.raster.data_type)
    }

    /// The window of the output source `k` is warped into: the whole output, or with
    /// [`WarpOptions::rpc_output_window`], the window GDAL's suggested output for the first source
    /// covers and 5 pixels around it, as `gdalwarp` restricts it (`AdjustOutputExtentForRPC`);
    /// `None` when they don't intersect.
    fn rpc_window(&self, k: usize, t: &GenImgProj, o: &WarpOptions) -> Option<(usize, usize, usize, usize)> {
        let (w, h) = (self.grid.width as i64, self.grid.height as i64);
        let s = &self.srcs[k];
        if !o.rpc_output_window || k != 0 {
            return Some((0, 0, w as usize, h as usize));
        }
        let Ok((_, _, _, e)) = suggested_warp_output(t, s.grid.width, s.grid.height, &s.srs, &self.dst_srs, false) else {
            return Some((0, 0, w as usize, h as usize));
        };
        let limit = i32::MAX as f64 / 2.0;
        if e.iter().any(|v| v.abs() >= limit) {
            return Some((0, 0, w as usize, h as usize));
        }
        let pad = 5;
        let x = (e[0].floor() as i64 - pad).max(0);
        let y = (e[1].floor() as i64 - pad).max(0);
        let xs = (w - x).min(e[2].ceil() as i64 + pad - x);
        let ys = (h - y).min(e[3].ceil() as i64 + pad - y);
        (xs > 0 && ys > 0).then_some((x as usize, y as usize, xs as usize, ys as usize))
    }

    /// The warp of source `k`, through `t` ([`Plan::transformer`]), and the chunks of the output
    /// it is warped in, in order. `lattices` holds those found for other sources (see
    /// [`Plan::reach`]).
    fn context<'t>(
        &self,
        k: usize,
        t: &'t GenImgProj,
        o: &WarpOptions,
        held: Held,
        lattices: &mut Vec<(usize, reach::Lattice)>,
    ) -> (WarpContext<'t>, Vec<Chunk>, Storage) {
        let s = &self.srcs[k];
        let nodata = self.src_nodata(k, o);
        let unified = o.unified_src_nodata.unwrap_or(matches!(o.src_nodata, Nodata::Values(_))) && self.bands > 1;
        let translation = t.ct.is_none() && s.gcp.is_none() && is_pixel_translation(&s.grid.geo_transform, &self.grid.geo_transform);
        let mut ctx = WarpContext {
            kernel_version: o.kernel_version,
            grid_invariant: o.grid_invariant,
            periodic_longitude: o.periodic_longitude,
            t,
            approx: Approx { base: t, max_error: o.error_threshold, check_aliasing: o.grid_invariant },
            src_w: s.grid.width,
            src_h: s.grid.height,
            resampling: o.resampling,
            translation,
            memory_limit: o.memory_limit,
            resident: matches!(held, Held::Whole { .. }),
            guessed: false,
            missed: std::sync::atomic::AtomicBool::new(false),
            bands: self.bands,
            out_bits: self.out_type.size_bytes() * 8,
            source_bits: match held {
                Held::Whole { .. } => self.out_type.size_bytes() * self.bands * 8,
                Held::Window(bytes) => bytes * 8,
            },
            src_has_nodata: nodata.iter().any(Option::is_some),
            src_has_alpha: self.alpha.src_alpha.is_some(),
            dst_has_alpha: self.alpha.dst_alpha.is_some(),
            // GDAL takes a single band's validity as the unified one, whatever UNIFIED_SRC_NODATA
            // says ("If there's just a single band, then transfer papanBandSrcValid[0] as
            // panUnifiedSrcValid"); several bands are unified unless it is NO. Shared validity
            // (cutline, dataset mask, and source-alpha transparency) is checked independently at
            // the center via `SrcData::shared_valid` (falling back to `SrcData::alpha_valid`).
            global_validity: self.bands == 1 || o.unified_src_nodata != Some(false),
            dst_has_nodata: self.dst_nodata_data.iter().any(Option::is_some),
            cutline: o.cutline.is_some(),
            // GWKGeneralCaseThread(): with a unified source mask (one band with nodata, or
            // UNIFIED_SRC_NODATA over all bands), a pixel whose source pixel is invalid is skipped.
            unified_center: nodata.iter().all(Option::is_some) && (self.bands == 1 || unified),
            source_extra: o.source_extra,
            sample_all: o.sample_steps_all,
            src_grid: std::sync::OnceLock::new(),
            poles: std::sync::OnceLock::new(),
            sum_scale: s.sum_scale,
            seq_accum: false,
            shared_window: None,
            whole_window_valid: std::sync::OnceLock::new(),
            area_tolerance: std::sync::OnceLock::new(),
        };
        ctx.guessed = !ctx.resident
            && ctx.grid_invariant
            && ctx.resampling != Resampling::Sum
            && !ctx.resampling.is_area_based()
            && ctx.source_extra.is_none()
            && ctx.global_longitude_turn().is_none();
        // As GDAL's warp kernels: warped values equal to the output nodata are moved off it, by
        // the kernels GDAL picks for each chunk (see `Storage::sink`). Pixels are masked by nodata
        // values, alpha bands and cutlines (see `validity`).
        let masked =
            nodata.iter().any(Option::is_some) || o.cutline.is_some() || self.alpha.src_alpha.is_some() || self.alpha.dst_alpha.is_some();
        // GDAL 3.12.2 / 3.13.3: with UNIFIED_SRC_NODATA over several bands (and without a
        // destination alpha band, where `GWKGeneralCaseThread` avoids nodata per band), only a
        // pixel whose every band holds its nodata value is moved off them (`GWKAvoidNoDataMultiBand`).
        let unified_multiband = self.bands > 1 && o.unified_src_nodata != Some(false) && self.alpha.dst_alpha.is_none();
        let storage = Storage {
            work_type: working_type(o.kernel_version, self.out_type, s.ds.raster.data_type, &nodata, &self.dst_nodata_data),
            out_type: self.out_type,
            dst_nodata: self.dst_nodata_data.clone(),
            resampling: o.resampling,
            bands: self.bands,
            src_masked: masked,
            // GDAL 3.12.2: with UNIFIED_SRC_NODATA over several bands, only a pixel whose every
            // band holds its nodata value is moved off them (`GWKAvoidNoDataMultiBand`).
            avoid_nodata: unified_multiband.then_some(false),
            avoid_all_nodata: unified_multiband,
        };
        let mut chunks = Vec::new();
        let read = matches!(held, Held::Whole { read: true });
        let reach = self.reach(k, &ctx, read, lattices);
        match (self.rpc_window(k, t, o), reach) {
            (None, _) | (_, Some(None)) => {}
            (Some((x, y, w, h)), None) => ctx.collect_chunks(x, y, w, h, &mut chunks),
            (Some((x, y, w, h)), Some(Some(reach))) => {
                // Whether warped values are moved off the nodata value can depend on the values a
                // chunk finds in the output: they are those of the chunk GDAL warps, though only
                // the source's part of it is warped.
                let framed =
                    self.bands == 1 && !masked && storage.first_nodata().is_some() && has_no_mask_kernel(storage.work_type, o.resampling);
                if framed {
                    ctx.collect_chunks(x, y, w, h, &mut chunks);
                    chunks.retain_mut(|c| c.cut(reach.output));
                } else {
                    let (rx, ry, rw, rh) = reach.output;
                    let (left, top) = (x.max(rx), y.max(ry));
                    let (right, bottom) = ((x + w).min(rx + rw), (y + h).min(ry + rh));
                    if left < right && top < bottom {
                        ctx.collect_chunks(left, top, right - left, bottom - top, &mut chunks);
                    }
                }
                if ctx.resident && ctx.takes_whole_source() && !t.position_dependent() {
                    ctx.share_window(&mut chunks, reach.source);
                }
            }
        }
        // For a position-dependent datum operation, the lattice can miss samples or span the whole
        // source even when the warp samples only a small window. Read from the exact window.
        if read && t.position_dependent() && ctx.takes_whole_source() {
            ctx.share_exact_window(&mut chunks);
        }
        chunks.sort_by_key(|c| (c.dy, c.dx));
        // A chunk given the whole of a source in memory looks at all of it for invalid pixels (see
        // `warp_chunk`): for an output of few pixels, that costs more than the validity planes do.
        let (_, _, window_w, window_h) = ctx.shared_window.unwrap_or((0, 0, ctx.src_w, ctx.src_h));
        if ctx.resident && window_w * window_h / SCANNED_PER_OUTPUT_PIXEL > chunks.iter().map(|c| c.dw * c.dh).sum() {
            ctx.whole_window_valid = false.into();
        }
        (ctx, chunks, storage)
    }

    /// The output that source `k` reaches, and what it reads there ([`WarpContext::reach`]): for a
    /// mosaic, and for one source in a large output. `None` when it is not known, when a missing
    /// grid anywhere in the output refuses the warp ([`crate::crs::TransformOptions::only_best`]),
    /// and when one source reaches most of the output. `lattices` holds those of other sources of
    /// this plan, with the source each was made for: sources in the same CRS share one. A source
    /// that is still to be `read` is looked at more closely ([`WarpContext::checked_reach`]).
    fn reach(&self, k: usize, ctx: &WarpContext, read: bool, lattices: &mut Vec<(usize, reach::Lattice)>) -> Option<Option<reach::Reach>> {
        #[cfg(test)]
        if WHOLE_OUTPUT.with(std::cell::Cell::get) {
            return None;
        }
        /// The pixels of an output in which finding the part of its only source costs nothing beside
        /// the warp.
        const LARGE_OUTPUT: usize = 1 << 20;
        let pixels = self.grid.width * self.grid.height;
        let s = &self.srcs[k];
        let alone = self.srcs.len() == 1;
        if pixels == 0 || (alone && pixels < LARGE_OUTPUT) || s.transform_options.only_best || !ctx.grid_invariant || s.gcp.is_some() {
            return None;
        }
        let shares = |j: usize| {
            let other = &self.srcs[j];
            // Sources in the output's CRS all take its coordinates. Others are compared whole: one
            // with the code of another can declare its own datum shift.
            match (same_crs(&s.srs, &self.dst_srs), same_crs(&other.srs, &self.dst_srs)) {
                (false, false) => s.srs == other.srs && s.transform_options == other.transform_options,
                (a, b) => a == b,
            }
        };
        let at = lattices.iter().position(|(j, _)| shares(*j)).unwrap_or_else(|| {
            lattices.push((k, reach::Lattice::new(ctx.t, self.grid.width, self.grid.height)));
            lattices.len() - 1
        });
        let lattice = &mut lattices[at].1;
        let reach = if !ctx.t.position_dependent() {
            ctx.reach(lattice)?
        } else if alone {
            return None;
        } else {
            let sheets = || {
                let grids = (0..self.srcs.len()).filter(|&j| shares(j)).map(|j| &self.srcs[j].grid);
                grids.filter_map(|g| Some((invert_gt(&g.geo_transform)?, (g.width, g.height)))).collect()
            };
            ctx.checked_reach(lattice, (self.grid.width, self.grid.height), self.srcs.len() - 1 - k, read, sheets)?
        };
        (!alone || reach.is_none_or(|r| r.output.2 * r.output.3 < pixels / 4 * 3)).then_some(reach)
    }
}

/// A source's nodata value for a band: explicit, else declared by the source.
fn src_nodata(s: &Source, o: &WarpOptions, band: usize) -> Option<f64> {
    match &o.src_nodata {
        Nodata::Auto => s.ds.band_nodata(band + 1),
        Nodata::None => None,
        v => v.value(band),
    }
}

/// Whether a `sum` takes part in the automatic overview choice (`AUTO`, `AUTO-n`) as the other
/// resamplings do. An overview has one pixel per block of the source's pixels, which a `sum`
/// counts for the source pixels it stands for, so that it estimates the source's total at the
/// overview's cost: exactly, up to rounding, when the footprint covers complete overview cells
/// holding floating-point means without nodata. Cropping through overview cells can make even
/// the total approximate. With `false`, a `sum` reads the full resolution unless it is given a
/// level. Either way, `NONE` reads the full resolution, and a given level is read and counted the
/// same way. `terrio.rio`'s `WarpedVRT` follows it for a reduced read of the whole VRT.
pub const SUM_AUTO_OVERVIEW: bool = true;

/// The default of `TERRIO_WARP_SUM_MAX_BYTES`: 4 GiB.
const SUM_MAX_BYTES: u64 = 4 << 30;

/// The memory a `sum` holds for a source window of `pixels` pixels of `bytes` bytes (all its
/// bands, and the copies a conversion to another working type holds at once) that it holds whole:
/// the window itself. The shares of an output pixel's footprint take a few of its rows at a time
/// ([`SUM_SHARE_BYTES`]), whatever the window.
#[doc(hidden)]
pub fn sum_estimate(pixels: u64, bytes: usize) -> u64 {
    pixels.saturating_mul(bytes as u64)
}

/// Refuses a `sum` whose estimated memory `need` exceeds `TERRIO_WARP_SUM_MAX_BYTES` (a positive
/// number of bytes, 4 GiB by default), before its source is read.
#[doc(hidden)]
pub fn check_sum_budget(need: u64) -> Result<()> {
    let limit = match std::env::var("TERRIO_WARP_SUM_MAX_BYTES") {
        Ok(v) => v.trim().parse::<u64>().ok().filter(|n| *n > 0),
        Err(std::env::VarError::NotPresent) => Some(SUM_MAX_BYTES),
        Err(_) => None,
    }
    .ok_or_else(|| Error::InvalidArgument("TERRIO_WARP_SUM_MAX_BYTES must be a positive integer".into()))?;
    if need > limit {
        return Err(Error::ResourceLimit(format!(
            "a `sum` would hold about {need} bytes of source pixels at once, more than \
             TERRIO_WARP_SUM_MAX_BYTES={limit}: sum an overview level instead, with `--overview n` \
             (`overview=n` for `terrio.warp`, or a source opened with `overview_level=n` in `terrio.rio`), \
             or raise TERRIO_WARP_SUM_MAX_BYTES"
        )));
    }
    Ok(())
}

/// [`check_sum_budget`] for the most source pixels a `sum`'s chunks hold at once, `bytes` per
/// pixel: a chunk's window, or, when it is read a strip at a time
/// ([`WarpContext::sum_strip_rows`]), two strips of it, one summed while the next is read.
fn check_sum_chunks(ctx: &WarpContext, chunks: &[Chunk], bytes: usize) -> Result<()> {
    if ctx.resampling != Resampling::Sum {
        return Ok(());
    }
    let held = |c: &Chunk| c.sw as u64 * (2 * ctx.sum_strip_rows(c)).min(c.sh) as u64;
    check_sum_budget(sum_estimate(chunks.iter().map(held).max().unwrap_or(0), bytes))
}

/// Reprojects and resamples one or more rasters into one output, as `gdalwarp` does. Later
/// sources are drawn over earlier ones where they have valid pixels.
///
/// Input and output pixels are band-major, each band row-major from the top:
/// `data[band * (rows * cols) + row * cols + col]` (zero-based indices). A
/// [`crate::LazyRaster::read_window`] result needs no pixel reordering before use as a source.
/// A window read does not retain the dataset mask, so masked-out sample values may be treated
/// as valid; [`crate::LazyRaster::read_mask`] reads that mask separately.
pub fn warp(sources: &[&RasterDataset], o: &WarpOptions) -> Result<RasterDataset> {
    warp_with(sources, o, None)
}

/// Warps as [`warp`] does onto an output that already holds values, as GDAL warps without
/// `INIT_DEST` (rasterio's `reproject(init_dest_nodata=False)`). `initial` holds them, band after
/// band: `bands * height * width` values of the output grid, in any type, stored in the output
/// type. Pixels no valid source pixel reaches keep them. GDAL makes each chunk's output validity
/// mask from them, so with one band a chunk without a nodata pixel can run a kernel without masks,
/// which leaves warped values on the nodata value (see `runs_without_masks`).
pub fn warp_onto(sources: &[&RasterDataset], o: &WarpOptions, initial: &RasterData) -> Result<RasterDataset> {
    warp_with(sources, o, Some(initial))
}

fn warp_with(sources: &[&RasterDataset], o: &WarpOptions, initial: Option<&RasterData>) -> Result<RasterDataset> {
    let p = Plan::new(sources, o)?;
    warp_data(&p, sources, o, initial)
}

/// Render pixels from `sources` with a plan already built from their metadata.
fn warp_data(p: &Plan<'_>, sources: &[&RasterDataset], o: &WarpOptions, initial: Option<&RasterData>) -> Result<RasterDataset> {
    warp_data_with_storage(p, sources, o, initial, p.out_type)
}

// Keep storage separate from the logical output type so its representation can
// be checked without changing resampling, quantization or chunk planning.
fn warp_data_with_storage(
    p: &Plan<'_>,
    sources: &[&RasterDataset],
    o: &WarpOptions,
    initial: Option<&RasterData>,
    storage: DataType,
) -> Result<RasterDataset> {
    warp_data_masked(p, Pixels::Memory(sources), o, initial, storage, None)
}

/// The pixels of a band of an output held in memory, whose `bands` together must fit the largest
/// allocation, `isize::MAX` bytes: two sides below `i32::MAX` can exceed it.
fn band_len(width: usize, height: usize, bands: usize, storage: DataType) -> Result<usize> {
    width
        .checked_mul(height)
        .filter(|n| n.checked_mul(bands).and_then(|n| n.checked_mul(storage.size_bytes())).is_some_and(|b| b <= isize::MAX as usize))
        .ok_or_else(|| Error::InvalidArgument(format!("output raster too large for memory: {width} x {height}, {bands} band(s)")))
}

/// Where the pixels of a warp's sources are: in memory, or behind readers with the overview read of
/// each. A reader gives the window its source is warped from, when it is warped, so that one
/// window is held at a time.
enum Pixels<'a, 'r, 's> {
    Memory(&'a [&'a RasterDataset]),
    Readers(&'r mut [&'s mut dyn WarpSource], Vec<Option<usize>>),
}

/// The window of the source that holds those of all `chunks`, which are some.
fn window_of(chunks: &[Chunk]) -> crate::Window {
    let (x, y) = (chunks.iter().map(|c| c.sx).min().unwrap_or(0), chunks.iter().map(|c| c.sy).min().unwrap_or(0));
    let (right, bottom) = (chunks.iter().map(|c| c.sx + c.sw).max().unwrap_or(0), chunks.iter().map(|c| c.sy + c.sh).max().unwrap_or(0));
    crate::Window::new(x, y, right - x, bottom - y)
}

fn warp_data_masked(
    p: &Plan<'_>,
    mut sources: Pixels<'_, '_, '_>,
    o: &WarpOptions,
    initial: Option<&RasterData>,
    storage: DataType,
    dst_alpha_bits: Option<u16>,
) -> Result<RasterDataset> {
    let (grid, bands, out_bands, out_type) = (p.grid, p.bands, p.alpha.out_bands, p.out_type);
    let n = band_len(grid.width, grid.height, out_bands, storage)?;
    // The output, in its type: chunks are warped into `f64` rows, then stored (the values are
    // already rounded to the type, see `Sink::value`).
    let fill_data = p.fill_data();
    let fill_out = p.fill_out();
    let mut out = RasterData::new_filled(storage, n * out_bands, 0.0);
    match initial {
        Some(init) => {
            if init.len() != n * out_bands {
                return Err(Error::InvalidArgument(format!(
                    "the initial output has {} values, not {} ({out_bands} bands of {} x {})",
                    init.len(),
                    n * out_bands,
                    grid.width,
                    grid.height
                )));
            }
            let values = init.to_f64_vec();
            crate::pixel::with_data!(&mut out, v => v.iter_mut().zip(&values).for_each(|(x, i)| *x = warp_round(*i, out_type) as _));
        }
        // Each band at its own initial value.
        None if n != 0 => {
            crate::pixel::with_data!(&mut out, v => v.chunks_mut(n).zip(&fill_out).for_each(|(band, fill)| band.iter_mut().for_each(|x| *x = *fill as _)))
        }
        None => {}
    }

    let cancel = o.cancel.as_ref().filter(|c| !c.is_empty());
    if let Some(c) = cancel {
        c.check()?;
    }
    let progress = o.progress.as_ref().map(|c| Progress::new(c.clone()));
    if let Some(prog) = &progress {
        prog.report(0.0)?;
    }
    let n_srcs = p.srcs.len().max(1) as f64;
    let transformers = (0..p.srcs.len()).map(|k| p.transformer(k)).collect::<Result<Vec<_>>>()?;
    let mut lattices = Vec::new();
    let mut warps = Vec::with_capacity(transformers.len());
    for (k, t) in transformers.iter().enumerate() {
        if let Some(c) = cancel {
            c.check()?;
        }
        let read = matches!(sources, Pixels::Readers(..));
        let (ctx, chunks, storage) = p.context(k, t, o, Held::Whole { read }, &mut lattices);
        t.check_policy()?;
        if o.resampling == Resampling::Sum && !chunks.is_empty() && matches!(sources, Pixels::Readers(..)) {
            let (window, raster) = (window_of(&chunks), &p.srcs[k].ds.raster);
            check_sum_budget(sum_estimate(window.width as u64 * window.height as u64, raster.data_type.size_bytes() * raster.bands))?;
        }
        warps.push((ctx, chunks, storage));
    }
    for (k, (mut ctx, chunks, mut storage)) in warps.into_iter().enumerate() {
        if let Some(c) = cancel {
            c.check()?;
        }
        let (s, t) = (&p.srcs[k], &transformers[k]);
        let report = || progress.as_ref().map_or(Ok(()), |prog| prog.report((k + 1) as f64 / p.srcs.len() as f64));
        if chunks.is_empty() {
            report()?;
            continue;
        }
        let read;
        let (source, mask, window) = match &mut sources {
            Pixels::Memory(sources) => (sources[k], None, crate::Window::full(s.grid.width, s.grid.height)),
            Pixels::Readers(sources, overviews) => {
                let (window, overview) = (window_of(&chunks), overviews[k]);
                let options = crate::WindowOptions { overview, bands: Vec::new() };
                read = sources[k].read_window_with_cancel(window, &options, cancel)?;
                (&read, source_mask(sources[k], window, overview)?, window)
            }
        };
        let nodata = p.src_nodata(k, o);
        let unified = o.unified_src_nodata.unwrap_or(matches!(o.src_nodata, Nodata::Values(_))) && bands > 1;
        let src_bands: Vec<super::BandView> = p.alpha.data_src.iter().map(|&sb| super::BandView::of(&source.raster, sb)).collect();
        let sn = window.width * window.height;
        let (src_density, alpha_valid) = match p.alpha.src_alpha {
            Some(sa) => {
                let (d, av) = build_src_density_data(&source.raster.data, sa, sn, source.raster.data_type, source.band_sample_bits(sa));
                (d, Some(av))
            }
            None => (None, None),
        };
        let mut cut_mask = match &o.cutline {
            Some(c) => Some(rasterize_cutline_window(&cutline_pixel_polygons(c, s)?, window, o.cutline_all_touched)),
            None => None,
        };
        if mask.is_some() {
            cut_mask = combine_masks(cut_mask, mask);
            ctx.global_validity = true;
            storage.src_masked = true;
        }
        let combined = combine_masks(cut_mask, alpha_valid.clone());
        let valid = validity(&src_bands, &nodata, unified, combined.as_deref());
        // The source's bands in their type: the kernels are compiled for each (no conversion of
        // the bands, and no dispatch on the type per pixel).
        // With initial values, every source is warped onto values (as later sources are).
        let target = Target {
            out: &mut out,
            width: grid.width,
            n,
            fill: &fill_data,
            data_dst: &p.alpha.data_dst,
            dst_alpha: p.alpha.dst_alpha,
            dst_alpha_bits,
            out_type,
            first: k == 0 && initial.is_none(),
        };
        let src_progress = progress.as_ref().map(|prog| ChunkProgress { progress: prog, base: k as f64 / n_srcs, span: 1.0 / n_srcs });
        crate::pixel::with_data!(&source.raster.data, v => {
            let typed: Vec<&[_]> = p.alpha.data_src.iter().map(|&sb| &v[sb * sn..(sb + 1) * sn]).collect();
            let data = SrcData {
                bands: &typed,
                valid: &valid,
                density: src_density.as_deref(),
                alpha_valid: alpha_valid.as_deref(),
                shared_valid: combined.as_deref(),
                width: window.width,
                origin: (window.x, window.y),
            };
            warp_source(&ctx, &chunks, &data, &storage, target, cancel, src_progress)
        })?;
        t.check_policy()?;
        // A source warped whole reports the fraction of the sources warped.
        report()?;
    }
    if let Some(c) = cancel {
        c.check()?;
    }
    if let Some(prog) = &progress {
        prog.report(1.0)?;
    }
    if let Some(c) = cancel {
        c.check()?;
    }
    let mut ds = super::build_affine_raster_data(grid, out, out_bands, p.dst_nodata, &p.dst_srs)?;
    ds.band_nodata = p.dst_nodata_all.clone();
    inherit_metadata(&mut ds, &p.datasets(), &p.alpha, o, initial.is_none());
    Ok(ds)
}

/// Copies the first source's color metadata, optional band scales and offsets (omitted when
/// warping onto caller-supplied destination pixels), and with [`WarpOptions::copy_metadata`],
/// the sources' dataset items and band information.
fn inherit_metadata(out: &mut RasterDataset, srcs: &[&RasterDataset], alpha: &AlphaLayout, o: &WarpOptions, copy_scales: bool) {
    inherit_color_metadata(out, srcs[0], alpha, o);
    if copy_scales {
        inherit_scales(out, srcs, alpha, None);
    }
    if o.copy_metadata {
        inherit_dataset_items(out, srcs, alpha);
        inherit_band_info(out, srcs);
    }
}

/// Copies the scale and offset of the source band each output band comes from, when there is one
/// source, as `gdalwarp` does, also with `-nomd` (reference: GDAL 3.13.4). `selection`: the 1-based
/// source band (or complex component plane) indices read, when a subset or reordering is requested.
fn inherit_scales(out: &mut RasterDataset, srcs: &[&RasterDataset], alpha: &AlphaLayout, selection: Option<&[usize]>) {
    let &[src] = srcs else { return };
    if out.complex != src.complex {
        return;
    }
    let out_bands = out.band_count();
    let mut assign = |src_band: Option<usize>, dst_band: usize| {
        let Some(m) = src_band.and_then(|b| src.band_metadata.get(b)).filter(|m| m.scale.is_some() || m.offset.is_some()) else {
            return;
        };
        if out.band_metadata.len() <= dst_band {
            out.band_metadata.resize_with(out_bands.max(dst_band + 1), Default::default);
        }
        if let Some(to) = out.band_metadata.get_mut(dst_band) {
            (to.scale, to.offset) = (m.scale, m.offset);
        }
    };
    if out.complex {
        for (sb_pair, db_pair) in alpha.data_src.as_chunks::<2>().0.iter().zip(alpha.data_dst.as_chunks::<2>().0) {
            let sb = sb_pair[0];
            let db = db_pair[0] / 2;
            let band = selection.map_or(Some(sb / 2), |bands| bands.get(sb).and_then(|b| b.checked_sub(1)).map(|p| p / 2));
            assign(band, db);
        }
        return;
    }
    for (&sb, &db) in alpha.data_src.iter().zip(&alpha.data_dst) {
        let band = selection.map_or(Some(sb), |bands| bands.get(sb).and_then(|b| b.checked_sub(1)));
        assign(band, db);
    }
}

/// Merges a later source's metadata items into the output's, as `gdalwarp` does (GDAL 3.13.3,
/// `RemoveConflictingMetadata` in `apps/gdalwarp_lib.cpp`; no code translated): an item the
/// output lacks or holds with another value becomes `*`. Names and values are compared without
/// regard to case.
fn merge_items(out: &mut Vec<(String, String)>, items: Vec<(String, String)>) {
    let mut index: std::collections::HashMap<_, _> = out.iter().enumerate().map(|(i, (k, _))| (k.to_ascii_lowercase(), i)).collect();
    for (k, v) in items {
        match index.get(&k.to_ascii_lowercase()) {
            Some(&i) if out[i].1.eq_ignore_ascii_case(&v) => {}
            Some(&i) => out[i].1 = "*".into(),
            None => {
                index.insert(k.to_ascii_lowercase(), out.len());
                out.push((k, "*".into()));
            }
        }
    }
}

/// Whether a driver writes a file by this item, not only stores it: PCRaster's value scale and cell
/// type, the `.prj` text of the text grids, GRIB's identification, product and unit, and netCDF's
/// global attributes. A new CRS, data type or values, or the `*` of [`merge_items`], make them
/// wrong, and a netCDF-4 file cannot hold every attribute, so a warp copies none of them, unlike GDAL.
fn encodes_a_file(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("pcraster_")
        || key.starts_with("nc_global#")
        || matches!(
            &*key,
            "esri_ascii_prj_text"
                | "grass_ascii_prj_text"
                | "surfer_prj_text"
                | "grib_discipline"
                | "grib_ids"
                | "grib_pds_pdtn"
                | "grib_pds_template_numbers"
                | "grib_unit"
        )
}

/// Whether a warp or a clip copies a metadata item: not `STATISTICS_*`, which describe the source's
/// pixels, nor one that [`encodes_a_file`], nor the `BAND_<n>#<key>` that the netCDF and GRIB readers
/// list among the dataset's, as `n` is another band's after a selection of bands.
pub(super) fn copies_item(key: &str) -> bool {
    !key.starts_with("STATISTICS_") && !encodes_a_file(key) && super::compare::band_item(key).is_none()
}

/// Copies the sources' dataset metadata items, as `gdalwarp` does without `-nomd` (reference:
/// GDAL 3.13.3, `ProcessMetadata`): the first source's, then [`merge_items`] of each other
/// source's. `CACHE_PATH` is left out, and `NODATA_VALUES` with a destination alpha band; GDAL
/// leaves them out of the first source only, so one of a later source gives it a `*`. An
/// `AREA_OR_POINT` the sources disagree on is `Area`, as GDAL's GeoTIFF writer takes `*`.
///
/// Unlike GDAL, only those that [`copies_item`] accepts are copied.
fn inherit_dataset_items(out: &mut RasterDataset, srcs: &[&RasterDataset], alpha: &AlphaLayout) {
    let items = |ds: &RasterDataset| {
        crate::drivers::common::pam_dataset_items(&ds.raster.metadata)
            .filter(|(k, _)| {
                copies_item(k)
                    && !k.eq_ignore_ascii_case("CACHE_PATH")
                    && !(alpha.dst_alpha.is_some() && k.eq_ignore_ascii_case("NODATA_VALUES"))
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut merged = items(srcs[0]);
    for src in &srcs[1..] {
        merge_items(&mut merged, items(src));
    }
    if let Some((_, v)) = merged.iter_mut().find(|(k, v)| k.eq_ignore_ascii_case("AREA_OR_POINT") && v == "*") {
        *v = "Area".into();
    }
    out.raster.metadata = merged;
}

/// Drops the metadata items a warp copied, but the raster type, for an operation that warps its
/// sources and does not keep their items.
pub(super) fn drop_items(out: &mut RasterDataset) {
    out.raster.metadata.retain(|(k, _)| k.eq_ignore_ascii_case("AREA_OR_POINT"));
    for band in &mut out.band_metadata {
        band.items.clear();
    }
}

/// Copies color interpretations for warped data bands and tags the destination alpha band
/// as `"Alpha"`, then applies [`inherit_color_table`].
fn inherit_color_metadata(out: &mut RasterDataset, src: &RasterDataset, alpha: &AlphaLayout, o: &WarpOptions) {
    let has_ci = alpha.dst_alpha.is_some()
        || alpha.data_src.iter().any(|&sb| src.band_metadata.get(sb).and_then(|m| m.color_interp.as_ref()).is_some());
    if has_ci {
        out.band_metadata.resize_with(alpha.out_bands, Default::default);
        for (&sb, &db) in alpha.data_src.iter().zip(&alpha.data_dst) {
            if let Some(ci) = src.band_metadata.get(sb).and_then(|m| m.color_interp.as_ref()) {
                out.band_metadata[db].color_interp = Some(ci.clone());
            } else {
                let ci = src.band_color_interp(sb + 1);
                if ci != "Undefined" {
                    out.band_metadata[db].color_interp = Some(ci.to_string());
                }
            }
        }
        if let Some(da) = alpha.dst_alpha {
            out.band_metadata[da].color_interp = Some("Alpha".into());
        }
    }
    inherit_color_table(out, src, alpha, o);
}

/// Copies band descriptions, units and the metadata items that [`copies_item`] accepts, as `gdalwarp`
/// does without `-nomd` (reference: GDAL 3.13.3, `ProcessMetadata`): from the first source when it has
/// as many bands as the output. A later source with as many bands clears a description or unit
/// it does not share, and its items go through [`merge_items`]. The comparison is
/// case-insensitive, as GDAL's `EQUAL(pszSrcInfo, pszDstInfo)` in `apps/gdalwarp_lib.cpp`.
fn inherit_band_info(out: &mut RasterDataset, srcs: &[&RasterDataset]) {
    let n = out.band_count();
    let mut srcs = srcs.iter().copied();
    let Some(first) = srcs.next().filter(|s| s.band_count() == n) else { return };
    let info = |ds: &RasterDataset| {
        let keep = |v: Option<&String>| v.filter(|v| !v.is_empty()).cloned();
        let of_band = |b: usize| {
            let m = ds.band_metadata.get(b);
            let items = m.map_or(&[][..], |m| &m.items).iter().filter(|(k, _)| copies_item(k)).cloned().collect::<Vec<_>>();
            (keep(m.and_then(|m| m.description.as_ref())), keep(m.and_then(|m| m.unit.as_ref())), items)
        };
        (0..n).map(of_band).collect::<Vec<_>>()
    };
    let mut bands = info(first);
    for src in srcs.filter(|s| s.band_count() == n) {
        for ((desc, unit, items), (d, u, i)) in bands.iter_mut().zip(info(src)) {
            let same = |a: &Option<String>, b: &Option<String>| matches!((a, b), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b));
            if !same(desc, &d) {
                *desc = None;
            }
            if !same(unit, &u) {
                *unit = None;
            }
            merge_items(items, i);
        }
    }
    if bands.iter().all(|(d, u, i)| d.is_none() && u.is_none() && i.is_empty()) {
        return;
    }
    if out.band_metadata.len() < n {
        out.band_metadata.resize_with(n, Default::default);
    }
    for (m, (desc, unit, items)) in out.band_metadata.iter_mut().zip(bands) {
        m.description = desc;
        m.unit = unit;
        m.items = items;
    }
}

/// Gives `out` the first source's color table and its palette band the `Palette` interpretation,
/// as `gdalwarp` copies the table to the surviving palette-index band even when adding a
/// destination alpha band (GDAL 3.13.3 `apps/gdalwarp_lib.cpp`). A GeoTIFF palette requires a
/// single Byte or UInt16 index band (source band 1). With a resampling other than nearest or mode,
/// the palette's indices are mixed: GDAL's warning for that is given.
fn inherit_color_table(out: &mut RasterDataset, src: &RasterDataset, alpha: &AlphaLayout, o: &WarpOptions) {
    if src.color_table.is_empty() || alpha.data_src != [0] || !matches!(out.raster.data_type, DataType::U8 | DataType::U16) {
        return;
    }
    if !matches!(o.resampling, Resampling::Nearest | Resampling::Mode) {
        crate::warnings::warn(
            "the source has a color table, which will likely lead to bad results with a resampling other than nearest or mode".into(),
        );
    }
    let palette_dst = alpha.data_dst[0];
    out.color_table = src.color_table.clone();
    if out.band_metadata.len() <= palette_dst {
        out.band_metadata.resize_with(palette_dst + 1, Default::default);
    }
    out.band_metadata[palette_dst].color_interp = Some("Palette".into());
}

/// Metadata for a window-readable warp source. Pixels may remain unloaded.
#[derive(Clone)]
pub struct WarpSourceInfo {
    /// Full-resolution raster metadata, including its georeferencing and shared nodata.
    pub raster: RasterDataset,
    /// Overview dimensions, in the reader's level order (level 0 is the first entry).
    pub overviews: Vec<(usize, usize)>,
}

/// A source whose metadata and selected-resolution windows can be read independently.
/// Readers are called on the caller's thread; rendering their returned pixels may
/// run in parallel. This permits bindings to borrow a shared dataset only during
/// each read, including when it occurs more than once in a mosaic. A source may also share
/// its already-loaded pixels (for example, an `Arc` the binding keeps), so that
/// [`WarpSource::with_dataset`] can visit them after the binding's object is released.
pub trait WarpSource {
    /// Visits already-loaded pixels without copying them. Returns false for lazy sources.
    /// The callback runs while the source keeps the visited pixels alive (a borrow, or an
    /// `Arc` it hands out). Implementations must invoke it exactly once when returning true
    /// and must not load pixels here.
    fn with_dataset(&self, _visit: &mut dyn FnMut(&RasterDataset)) -> Result<bool> {
        Ok(false)
    }
    /// Returns full-resolution metadata and the available overview dimensions.
    fn info(&mut self) -> Result<WarpSourceInfo>;
    /// Whether a per-dataset mask is available. The default probes one pixel;
    /// readers with mask metadata can override this without reading pixels.
    fn has_mask(&mut self) -> Result<bool> {
        Ok(self.read_mask(crate::Window::new(0, 0, 1, 1), None)?.is_some())
    }
    /// Optional per-dataset validity mask for a window (zero means invalid).
    fn read_mask(&mut self, _window: crate::Window, _overview: Option<usize>) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    /// The geotransform of an overview the source places apart from the full resolution's
    /// transform scaled to the overview's size (a GeoZarr multiscales level's own
    /// `spatial:transform`, offset from the full resolution's): a warp reading the overview maps
    /// it through this transform. `None`, the default, warps it at the scaled transform.
    fn overview_geo_transform(&mut self, _overview: usize) -> Option<[f64; 6]> {
        None
    }
    /// Reads valid raster data for this window and overview, with the requested bands.
    fn read_window(&mut self, window: crate::Window, options: &crate::WindowOptions) -> Result<RasterDataset>;
    /// Reads valid raster data with cooperative cancellation checked between blocks/chunks.
    fn read_window_with_cancel(
        &mut self,
        window: crate::Window,
        options: &crate::WindowOptions,
        cancel: Option<&Cancellation>,
    ) -> Result<RasterDataset> {
        if let Some(c) = cancel {
            c.check()?;
        }
        self.read_window(window, options)
    }
}

impl WarpSource for crate::LazyRaster {
    fn has_mask(&mut self) -> Result<bool> {
        Ok(crate::LazyRaster::has_mask(self))
    }
    fn read_mask(&mut self, window: crate::Window, overview: Option<usize>) -> Result<Option<Vec<u8>>> {
        crate::LazyRaster::read_mask(self, window, overview)
    }
    fn with_dataset(&self, visit: &mut dyn FnMut(&RasterDataset)) -> Result<bool> {
        if let Some(dataset) = self.dataset()
            && !self.has_sidecar_ovr()
        {
            visit(dataset);
            Ok(true)
        } else {
            Ok(false)
        }
    }
    fn info(&mut self) -> Result<WarpSourceInfo> {
        Ok(WarpSourceInfo { raster: self.header(), overviews: self.overviews() })
    }
    fn overview_geo_transform(&mut self, overview: usize) -> Option<[f64; 6]> {
        self.placed_overview_geo_transform(overview)
    }
    fn read_window(&mut self, window: crate::Window, options: &crate::WindowOptions) -> Result<RasterDataset> {
        crate::LazyRaster::read_window(self, window, options)
    }
    fn read_window_with_cancel(
        &mut self,
        window: crate::Window,
        options: &crate::WindowOptions,
        cancel: Option<&Cancellation>,
    ) -> Result<RasterDataset> {
        crate::LazyRaster::read_window_with_cancel(self, window, options, cancel)
    }
}

/// Warps one raster as [`warp`] does, reading from it only the source window each chunk of the
/// output needs: for a lazy raster (a GeoTIFF or COG read on demand), a small output costs the
/// pixels it reads, not the whole source. The result is [`warp`]'s, bit for bit, including when a
/// cutline is set.
pub fn warp_lazy(src: &mut crate::LazyRaster, o: &WarpOptions) -> Result<RasterDataset> {
    warp_sources(&mut [src], o)
}

/// Windowed renderer for one source; reads its dataset mask when it carries one.
pub(crate) fn warp_reader(src: &mut dyn WarpSource, o: &WarpOptions) -> Result<RasterDataset> {
    warp_reader_selected(src, o, None, None, false, None, None, None)
}

/// Serialized VRT working type: source conversion happens before validity and resampling.
pub(crate) fn warp_lazy_bands_working(
    src: &mut crate::LazyRaster,
    bands: &[usize],
    o: &WarpOptions,
    working: Option<DataType>,
    unified_sink: bool,
    source_overview: Option<usize>,
    supplied_rpc: Option<std::sync::Arc<super::rpc::RpcTransformer>>,
) -> Result<RasterDataset> {
    if bands.is_empty() || bands.iter().any(|b| *b == 0 || *b > src.band_count()) {
        return Err(Error::InvalidArgument("invalid source band selection".into()));
    }
    warp_reader_selected(src, o, Some(bands), working, unified_sink, source_overview, supplied_rpc, None)
}

#[allow(clippy::too_many_arguments)]
fn warp_reader_selected(
    src: &mut dyn WarpSource,
    o: &WarpOptions,
    selection: Option<&[usize]>,
    working: Option<DataType>,
    unified_sink: bool,
    source_overview: Option<usize>,
    supplied_rpc: Option<std::sync::Arc<super::rpc::RpcTransformer>>,
    dst_alpha_bits: Option<u16>,
) -> Result<RasterDataset> {
    if o.cutline.is_some() && (selection.is_some() || working.is_some()) {
        return Err(Error::Unsupported("a serialized working warp cannot use a cutline".into()));
    }
    let info = src.info()?;
    let mut header = info.raster;
    // The source pixels a pixel of a serialized source's overview stands for.
    let mut level_scale = 1.0;
    if let Some(level) = source_overview {
        let &(width, height) = info
            .overviews
            .get(level)
            .ok_or_else(|| Error::InvalidArgument(format!("serialized source overview {level} is unavailable")))?;
        let (sx, sy) = (header.raster.cols as f64 / width as f64, header.raster.rows as f64 / height as f64);
        level_scale = sx * sy;
        let gt = header.geo_transform();
        header.raster.cols = width;
        header.raster.rows = height;
        header.set_geo_transform([gt[0], gt[1] * sx, gt[2] * sy, gt[3], gt[4] * sx, gt[5] * sy]);
    }
    let src_planes = header.raster.bands;
    let src_complex = header.complex;
    let is_complex_component = |dt| matches!(dt, DataType::I16 | DataType::I32 | DataType::F32 | DataType::F64);
    let effective_type = o.output_type.or(working).unwrap_or(header.raster.data_type);
    let valid_complex_type = is_complex_component(effective_type) && working.is_none_or(is_complex_component);
    if let Some(bands) = selection {
        let orig_band_metadata = header.band_metadata.clone();
        let mut profile = if header.complex {
            let mut p = header.profile().derive_for_complex_subset(bands, effective_type);
            p.complex = p.complex && working.is_none_or(is_complex_component);
            p
        } else {
            header.profile().derive_for_band_subset(bands)
        };
        let band_nodata: Vec<Option<f64>> = bands.iter().map(|b| header.band_nodata(*b)).collect();
        profile.set_band_nodata(band_nodata, -9999.);
        header.raster.bands = bands.len();
        header.raster.data = RasterData::new_filled(header.raster.data_type, 0, 0.);
        profile.apply_to(&mut header);
        // `warp_reader_selected` retains the full source's `band_metadata` on the header so the
        // post-warp `inherit_scales` / `inherit_band_info` helpers can match GDAL's `-srcband`
        // semantics (scales by selected band, descriptions/units by output index when counts match).
        header.band_metadata = orig_band_metadata;
    } else if header.complex && !valid_complex_type {
        header.complex = false;
    }
    // A window converted to another working type is held at once in its source type, as f64
    // values and, unless that type is Float64 (whose values those are), in it.
    let src_type = header.raster.data_type;
    let converted = working.filter(|w| *w != src_type).map_or(0, |w| 8 + if w == DataType::F64 { 0 } else { w.size_bytes() });
    let src_bytes = (src_type.size_bytes() + converted) * header.raster.bands;
    if let Some(dtype) = working {
        header.raster.data_type = dtype;
        header.raster.data = RasterData::new_filled(dtype, 0, 0.);
    }
    let mut p = Plan::with_rpc_transformer(&[&header], o, supplied_rpc)?;
    p.srcs[0].sum_scale *= level_scale;
    // A serialized VRT's source view is already selected in OpenOptions and its
    // transformer. Selecting again would double-scale its source coordinates.
    let overview = if working.is_some() { source_overview } else { p.select_overview(0, &info.overviews, o)? };
    if working.is_none() {
        p.place_overview(0, overview, overview.and_then(|i| src.overview_geo_transform(i)), o);
    }
    let cutline_polys = o.cutline.as_ref().map(|c| cutline_pixel_polygons(c, &p.srcs[0])).transpose()?;
    let read_options = crate::WindowOptions { bands: selection.map_or_else(Vec::new, |v| v.to_vec()), overview };
    let (grid, bands, out_bands, out_type) = (p.grid, p.bands, p.alpha.out_bands, p.out_type);
    let n = band_len(grid.width, grid.height, out_bands, out_type)?;
    let t = p.transformer(0)?;
    let (mut ctx, chunks, mut storage) = p.context(0, &t, o, Held::Window(src_bytes), &mut Vec::new());
    // Preserve exact sequential tap accumulation when writing directly to typed outputs without
    // f64 staging so integer pixels match the previous f64-staged `warp_chunks` path bit-for-bit.
    ctx.seq_accum = true;
    check_sum_chunks(&ctx, &chunks, src_bytes)?;
    let nodata = p.src_nodata(0, o);
    if working.is_some() && nodata.iter().any(Option::is_some) {
        storage.avoid_nodata = Some(bands == 1 || !unified_sink);
        storage.avoid_all_nodata = bands > 1 && unified_sink;
    }
    let unified = o.unified_src_nodata.unwrap_or(matches!(o.src_nodata, Nodata::Values(_))) && bands > 1;
    let fill_data = p.fill_data();
    let fill_out = p.fill_out();
    let mut out = RasterData::new_filled(out_type, n * out_bands, 0.0);
    if n != 0 {
        crate::pixel::with_data!(&mut out, v => v.chunks_mut(n).zip(&fill_out).for_each(|(band,fill)|band.iter_mut().for_each(|x|*x=*fill as _)));
    }
    let alpha_layout = &p.alpha;
    // Only fall back to the base header's NBITS on full-resolution reads; an overview's
    // `read_window` explicitly clears NBITS when that level is full-width.
    let src_header_bits =
        read_options.overview.is_none().then(|| alpha_layout.src_alpha.and_then(|sa| p.srcs[0].ds.band_sample_bits(sa))).flatten();
    let cancel = o.cancel.as_ref().filter(|c| !c.is_empty());
    // A window of the source in the working type, the validity of its pixels, optional alpha
    // density/validity, shared (cutline/mask/alpha) validity, and whether the source has a dataset mask.
    let mut read = |window: crate::Window| {
        let mut data = src.read_window_with_cancel(window, &read_options, cancel)?;
        let src_type = data.raster.data_type;
        let src_bits = alpha_layout.src_alpha.and_then(|sa| data.band_sample_bits(sa)).or(src_header_bits);
        if let Some(dtype) = working
            && data.raster.data_type != dtype
        {
            let values = data.raster.data.to_f64_vec().into_iter().map(|v| super::convert_value(v, dtype)).collect();
            data.raster.data = RasterData::from_f64_vec(dtype, values);
            data.raster.data_type = dtype;
        }
        let sn = window.width * window.height;
        let (src_density, alpha_valid) = match alpha_layout.src_alpha {
            Some(sa) => {
                let (d, av) = build_src_density_data(&data.raster.data, sa, sn, src_type, src_bits);
                (d, Some(av))
            }
            None => (None, None),
        };
        let src_bands: Vec<super::BandView> = alpha_layout.data_src.iter().map(|&sb| super::BandView::of(&data.raster, sb)).collect();
        let mask = source_mask(src, window, read_options.overview)?;
        let masked = mask.is_some();
        let cut_mask = cutline_polys.as_ref().map(|polys| rasterize_cutline_window(polys, window, o.cutline_all_touched));
        let cut_and_mask = combine_masks(cut_mask, mask);
        let combined = combine_masks(cut_and_mask, alpha_valid.clone());
        let valid = validity(&src_bands, &nodata, unified, combined.as_deref());
        Ok::<_, Error>((data, valid, src_density, alpha_valid, combined, masked))
    };
    if let Some(c) = cancel {
        c.check()?;
    }
    let progress = o.progress.as_ref().map(|c| Progress::new(c.clone()));
    if let Some(p) = &progress {
        p.report(0.0)?;
    }
    // Chunks partition both columns and rows, so progress counts their complete pixel areas.
    let total_pixels = grid.width.max(1) as f64 * grid.height.max(1) as f64;
    let mut done_pixels = 0usize;
    for c in &chunks {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        let chunk_progress = progress.as_ref().map(|p| ChunkProgress {
            progress: p,
            base: done_pixels as f64 / total_pixels,
            span: (c.dw * c.dh) as f64 / total_pixels,
        });
        let strip = ctx.sum_strip_rows(c);
        if strip < c.sh {
            // A `sum` chunk whose source window's working memory exceeds the limit: the window is
            // read and summed a strip of rows at a time.
            let mut masked = false;
            let sums = ctx.sum_in_strips(c, strip, &alpha_layout.data_src, cancel, chunk_progress, |window| {
                let (data, valid, src_density, alpha_valid, shared_valid, strip_masked) = read(window)?;
                masked |= strip_masked;
                Ok(Strip { data, valid, density: src_density, alpha_valid, shared_valid })
            })?;
            if masked {
                ctx.global_validity = true;
                storage.src_masked = true;
            }
            let target = Target {
                out: &mut out,
                width: grid.width,
                n,
                fill: &fill_data,
                data_dst: &alpha_layout.data_dst,
                dst_alpha: alpha_layout.dst_alpha,
                dst_alpha_bits,
                out_type,
                first: true,
            };
            warp_chunks(std::slice::from_ref(c), bands, &storage, target, cancel, |c, sink, rows| {
                ctx.store_sum_strips(c, &sums, sink, rows);
                Ok(())
            })?;
            done_pixels += c.dw * c.dh;
            if let Some(p) = &progress {
                p.report(done_pixels as f64 / total_pixels)?;
            }
            continue;
        }
        let mut c = *c;
        loop {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            ctx.missed.store(false, std::sync::atomic::Ordering::Relaxed);
            let (window, valid, src_density, alpha_valid, shared_valid, masked) = read(crate::Window::new(c.sx, c.sy, c.sw, c.sh))?;
            if masked {
                ctx.global_validity = true;
                storage.src_masked = true;
            }
            let sn = c.sw * c.sh;
            let direct_same_type = alpha_layout.dst_alpha.is_none()
                && storage.work_type == out_type
                && window.raster.data.data_type() == out_type
                && alpha_layout.data_dst.iter().copied().eq(0..bands);
            if direct_same_type {
                let holds_nodata = storage.first_nodata().is_some_and(|nd| is_nodata(warp_round(nd, storage.work_type), nd));
                let sink = storage.sink(holds_nodata);
                macro_rules! warp_reader_same_type {
                    ($($variant:ident),*) => {
                        match (&window.raster.data, &mut out) {
                            $(
                                (RasterData::$variant(v), RasterData::$variant(dst)) => {
                                    let typed: Vec<&[_]> = alpha_layout.data_src.iter().map(|&sb| &v[sb * sn..(sb + 1) * sn]).collect();
                                    let data = SrcData {
                                        bands: &typed,
                                        valid: &valid,
                                        density: src_density.as_deref(),
                                        alpha_valid: alpha_valid.as_deref(),
                                        shared_valid: shared_valid.as_deref(),
                                        width: c.sw,
                                        origin: (c.sx, c.sy),
                                    };
                                    let rows = target_chunk_rows(dst, grid.width, n, bands, &c);
                                    ctx.warp_chunk(&c, &data, &sink, rows, cancel, chunk_progress)?;
                                    if ctx.missed.load(std::sync::atomic::Ordering::Relaxed) {
                                        sink.nudged.store(false, std::sync::atomic::Ordering::Relaxed);
                                        sink.moved_all.store(false, std::sync::atomic::Ordering::Relaxed);
                                        for (d, band_dst) in dst.chunks_mut(n).take(bands).enumerate() {
                                            let fill = fill_out[d] as _;
                                            for r in c.dy..c.dy + c.dh {
                                                band_dst[r * grid.width + c.dx..r * grid.width + c.dx + c.dw].fill(fill);
                                            }
                                        }
                                    }
                                }
                            )*
                            _ => unreachable!("source and output data types matched"),
                        }
                    };
                }
                warp_reader_same_type!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
                sink.finish();
            } else {
                // The chunks partition the output: each finds it at its initial value, so a chunk
                // warped again overwrites what it wrote.
                let target = Target {
                    out: &mut out,
                    width: grid.width,
                    n,
                    fill: &fill_data,
                    data_dst: &alpha_layout.data_dst,
                    dst_alpha: alpha_layout.dst_alpha,
                    dst_alpha_bits,
                    out_type,
                    first: true,
                };
                crate::pixel::with_data!(&window.raster.data, v => {
                    let typed: Vec<&[_]> = alpha_layout.data_src.iter().map(|&sb| &v[sb * sn..(sb + 1) * sn]).collect();
                    let data = SrcData {
                        bands: &typed,
                        valid: &valid,
                        density: src_density.as_deref(),
                        alpha_valid: alpha_valid.as_deref(),
                        shared_valid: shared_valid.as_deref(),
                        width: c.sw,
                        origin: (c.sx, c.sy),
                    };
                    warp_source(&ctx, std::slice::from_ref(&c), &data, &storage, target, cancel, chunk_progress)
                })?;
            }
            match ctx.exact_chunk(&c) {
                Some(exact) => c = exact,
                None => break,
            }
        }
        done_pixels += c.dw * c.dh;
        if let Some(p) = &progress {
            p.report(done_pixels as f64 / total_pixels)?;
        }
    }
    if let Some(c) = cancel {
        c.check()?;
    }
    if let Some(p) = &progress {
        p.report(1.0)?;
    }
    if let Some(c) = cancel {
        c.check()?;
    }
    t.check_policy()?;
    let mut ds = super::build_affine_raster_data(grid, out, out_bands, p.dst_nodata, &p.dst_srs)?;
    ds.complex = header.complex && p.alpha.src_alpha.is_none() && p.alpha.dst_alpha.is_none();
    ds.band_nodata = p.dst_nodata_all.clone();
    // The table belongs to the source's first band: another selected band keeps none.
    if selection.is_none_or(|bands| bands[0] == 1) {
        inherit_color_metadata(&mut ds, p.srcs[0].ds, &p.alpha, o);
    }
    if ds.complex == src_complex {
        inherit_scales(&mut ds, &p.datasets(), &p.alpha, selection);
    }
    // Unlike the whole-source warps, a subset of bands copies no band information: GDAL copies
    // them by index only when the source and output band counts are equal. That index is the
    // output band's, not the selected source band's: like `gdalwarp -srcband 2 -srcband 1`
    // (GDAL 3.13.3 `apps/gdalwarp_lib.cpp`, "copy band-level metadata and other info"), a
    // reordered or repeated selection labels output band i with source band i's description.
    // The selected sources keep the whole source's band_metadata while their band_count is the
    // selection's, so the inner count check always passes here: the outer check, comparing the
    // selection with the source's own band count, is what excludes a subset.
    if o.copy_metadata {
        inherit_dataset_items(&mut ds, &p.datasets(), &p.alpha);
        if ds.complex == src_complex && selection.is_none_or(|bands| bands.len() == src_planes) {
            inherit_band_info(&mut ds, &p.datasets());
        }
    }
    Ok(ds)
}

/// Warps multiple lazy rasters, selecting a stored source resolution for each one.
/// The target grid is computed from full-resolution headers before selection.
/// Only the windows of the sources that the output takes are read: of a mosaic, one source's at
/// a time, and nothing of a source that does not reach the output.
///
/// ```no_run
/// let mut a = terrio::open_raster_lazy("a.tif")?;
/// let mut b = terrio::open_raster_lazy("b.tif")?;
/// let out = terrio::ops::warp::warp_lazy_many(&mut [&mut a, &mut b], &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn warp_lazy_many(sources: &mut [&mut crate::LazyRaster], o: &WarpOptions) -> Result<RasterDataset> {
    let mut readers: Vec<&mut dyn WarpSource> = sources.iter_mut().map(|s| &mut **s as &mut dyn WarpSource).collect();
    warp_sources(&mut readers, o)
}

/// Warps window-readable sources, retaining stored overviews across language bindings.
/// A single source (including with a cutline) is read by chunk. Of each of several, the window
/// the output takes is read when it is drawn, after the sources before it; the target grid is
/// always computed from full-resolution metadata.
///
/// ```no_run
/// use terrio::ops::warp::{warp_sources, WarpSource};
/// let mut dem = terrio::open_raster_lazy("dem.tif")?;
/// let sources: &mut [&mut dyn WarpSource] = &mut [&mut dem];
/// let out = warp_sources(sources, &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn warp_sources(sources: &mut [&mut dyn WarpSource], o: &WarpOptions) -> Result<RasterDataset> {
    warp_sources_with_alpha_bits(sources, o, None)
}

fn warp_sources_with_alpha_bits(
    sources: &mut [&mut dyn WarpSource],
    o: &WarpOptions,
    dst_alpha_bits: Option<u16>,
) -> Result<RasterDataset> {
    // Scoped visits retain binding borrow guards until rendering has finished, including
    // repeated references to one shared raster. No full or per-chunk pixel copies. A mosaic with
    // a masked source skips this path, which cannot see a `LazyRaster` mask, and pays for those copies.
    fn memory(
        sources: &[&mut dyn WarpSource],
        datasets: &[&RasterDataset],
        o: &WarpOptions,
        dst_alpha_bits: Option<u16>,
    ) -> Result<Option<RasterDataset>> {
        let Some((first, rest)) = sources.split_first() else {
            if let Some(first) = datasets.first() {
                o.overview.select(first.raster.cols, &[], 1.0);
            }
            let p = Plan::new(datasets, o)?;
            return warp_data_masked(&p, Pixels::Memory(datasets), o, None, p.out_type, dst_alpha_bits).map(Some);
        };
        let mut result = Ok(None);
        first.with_dataset(&mut |dataset| {
            let mut datasets = datasets.to_vec();
            datasets.push(dataset);
            result = memory(rest, &datasets, o, dst_alpha_bits);
        })?;
        result
    }
    // Bound nested shared-reader guards for very large in-memory mosaics.
    let masked = sources.iter_mut().map(|s| s.has_mask()).collect::<Result<Vec<_>>>()?;
    if sources.len() <= 128
        && !masked.iter().any(|m| *m)
        && let Some(output) = memory(sources, &[], o, dst_alpha_bits)?
    {
        return Ok(output);
    }
    if sources.len() == 1 {
        return warp_reader_selected(sources[0], o, None, None, false, None, None, dst_alpha_bits);
    }
    let info = sources.iter_mut().map(|s| s.info()).collect::<Result<Vec<_>>>()?;
    let refs: Vec<_> = info.iter().map(|s| &s.raster).collect();
    let mut p = Plan::new(&refs, o)?;
    let overviews = (0..sources.len()).map(|k| p.select_overview(k, &info[k].overviews, o)).collect::<Result<Vec<_>>>()?;
    for (k, source) in sources.iter_mut().enumerate() {
        p.place_overview(k, overviews[k], overviews[k].and_then(|i| source.overview_geo_transform(i)), o);
    }
    if let Some(c) = &o.cancel {
        c.check()?;
    }
    warp_data_masked(&p, Pixels::Readers(sources, overviews), o, None, p.out_type, dst_alpha_bits)
}

fn source_mask(source: &mut dyn WarpSource, window: crate::Window, overview: Option<usize>) -> Result<Option<Vec<bool>>> {
    source
        .read_mask(window, overview)?
        .map(|mask| {
            if mask.len() != window.width * window.height {
                return Err(Error::InvalidData("source mask dimensions do not match the window".into()));
            }
            Ok(mask.into_iter().map(|v| v != 0).collect())
        })
        .transpose()
}

/// Opens and warps paths with lazy source reads and stored overview selection.
/// The first source's file GCPs or RPCs are used when needed, as in [`warp_to_path`].
///
/// ```no_run
/// let out = terrio::ops::warp::warp_paths(&["dem.tif".into()], &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn warp_paths(paths: &[String], o: &WarpOptions) -> Result<RasterDataset> {
    warp_paths_with_alpha_bits(paths, o, None)
}

fn warp_paths_with_alpha_bits(paths: &[String], o: &WarpOptions, dst_alpha_bits: Option<u16>) -> Result<RasterDataset> {
    let mut sources = paths.iter().map(|path| crate::open_raster_lazy(path)).collect::<Result<Vec<_>>>()?;
    let first = sources.first().ok_or_else(|| Error::InvalidArgument("no source rasters".into()))?;
    let header = first.header();
    let o = with_file_gcps(o, &paths[0], &header)?;
    let mut readers: Vec<&mut dyn WarpSource> = sources.iter_mut().map(|s| s as &mut dyn WarpSource).collect();
    warp_sources_with_alpha_bits(&mut readers, &o, dst_alpha_bits)
}

/// Warps rasters as [`warp`] does and writes the output to `path`. A single source without a
/// cutline is read a chunk at a time (the source window each chunk of the output needs), and a
/// GeoTIFF output written as its rows are done: neither is held whole. Otherwise (and when
/// `path` is the source) the output is held whole, and the sources are read as by [`warp_sources`].
/// Without `o.gcps` and `o.rpc`, a first source with no geotransform is georeferenced by its GCPs (else its RPCs), as `gdalwarp` does.
///
/// ```no_run
/// use terrio::ops::warp::{WarpOptions, warp_to_path};
///
/// let o = WarpOptions { dst_srs: Some(terrio::crs::SpatialRef::parse("EPSG:3857")?), ..Default::default() };
/// warp_to_path(&["dem.tif".to_string()], &o, "dem_3857.tif", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn warp_to_path(paths: &[String], o: &WarpOptions, path: &str, options: &crate::RasterWriteOptions) -> Result<()> {
    let is_vrt = options.driver == Some(crate::formats::RasterDriver::VRT)
        || (options.driver.is_none() && crate::formats::extension(path).as_deref() == Some("vrt"));
    if is_vrt {
        crate::dataset::ensure_local_output(path)?;
    } else if options.driver.is_none() {
        crate::__private::ensure_vrt_local_output(path, None)?;
    }
    if is_vrt {
        if paths.len() != 1 {
            return Err(Error::Unsupported("a warped VRT requires one source; mosaic it first".into()));
        }
        if options.compression.is_some()
            || options.tile_size.is_some()
            || options.bigtiff
            || !options.creation_options.is_empty()
            || !options.band_metadata.is_empty()
            || !options.color_table.is_empty()
            || !options.overviews.is_empty()
            || !options.overview_data.is_empty()
            || !options.metadata.is_empty()
            || options.overview_resampling.is_some()
            || options.geo_transform.is_some()
            || !options.gcps.is_empty()
            || options.mask.is_some()
            || !options.rpc.is_empty()
        {
            return Err(Error::Unsupported("raster creation options are not supported for a serialized warped VRT".into()));
        }

        if super::strips::overwrites(path, paths) {
            return Err(Error::InvalidArgument("a VRT cannot replace its source".into()));
        }
        if let Some(c) = &o.cancel {
            c.check()?;
        }
        let progress = o.progress.as_ref().map(|c| Progress::new(c.clone()));
        if let Some(p) = &progress {
            p.report(0.0)?;
        }
        let document = super::vrt::VirtualRaster::warped(&paths[0], o)?;
        if let Some(c) = &o.cancel {
            c.check()?;
        }
        if let Some(p) = &progress {
            p.report(1.0)?;
        }
        if let Some(c) = &o.cancel {
            c.check()?;
        }
        return Ok(crate::memfs::write(std::path::Path::new(path), document.to_xml())?);
    }
    if let Some(c) = &o.cancel {
        c.check()?;
    }
    if paths.is_empty() {
        return Err(Error::InvalidArgument("no source rasters".into()));
    }
    let mut options = options.clone();
    options.keep_source_mask(path, paths);
    let options = &options;
    let driver = options.driver.or_else(|| crate::formats::RasterDriver::for_extension(path));
    let dst_alpha_bits = if matches!(driver, Some(crate::formats::RasterDriver::GTiff | crate::formats::RasterDriver::Cog)) {
        crate::drivers::gtiff_write::parse_nbits(options)?
    } else {
        None
    };
    if paths.len() != 1 || o.cutline.is_some() || super::strips::overwrites(path, paths) {
        return crate::write_raster_dataset(&warp_paths_with_alpha_bits(paths, o, dst_alpha_bits)?, path, options);
    }
    let src = crate::open_raster_lazy(&paths[0])?;
    let header = src.header();
    let o = &*with_file_gcps(o, &paths[0], &header)?;
    let mut p = Plan::new(&[&header], o)?;
    let overview = p.select_overview(0, &src.overviews(), o)?;
    p.place_overview(0, overview, overview.and_then(|i| src.placed_overview_geo_transform(i)), o);
    let (grid, bands, out_bands, out_type) = (p.grid, p.bands, p.alpha.out_bands, p.out_type);
    let w = grid.width;
    let t = p.transformer(0)?;
    let src_bytes = header.raster.data_type.size_bytes() * header.raster.bands;
    let (mut ctx, chunks, mut storage) = p.context(0, &t, o, Held::Window(src_bytes), &mut Vec::new());
    // As in `warp_reader_selected`: the values are those of a chunk warped as `f64`.
    ctx.seq_accum = true;
    check_sum_chunks(&ctx, &chunks, src_bytes)?;
    if src.has_mask() {
        ctx.global_validity = true;
        storage.src_masked = true;
    }
    t.check_policy()?;
    let nodata = p.src_nodata(0, o);
    let unified = o.unified_src_nodata.unwrap_or(matches!(o.src_nodata, Nodata::Values(_))) && bands > 1;
    let fill_data = p.fill_data();
    let fill_out = p.fill_out();
    let (stored, gt) = super::stored_grid(grid);
    let mut header = super::raster_header(stored, out_type, out_bands, p.dst_nodata, &p.dst_srs)?;
    header.band_nodata = p.dst_nodata_all.clone();
    inherit_metadata(&mut header, &p.datasets(), &p.alpha, o, true);
    if let Some(gt) = gt {
        header.set_geo_transform(gt);
    }
    // Reported before the output file is created, so a callback that cancels at 0 leaves any
    // file already at `path` alone.
    let cancel = o.cancel.as_ref().filter(|c| !c.is_empty());
    if let Some(c) = cancel {
        c.check()?;
    }
    let progress = o.progress.as_ref().map(|c| Progress::new(c.clone()));
    if let Some(p) = &progress {
        p.report(0.0)?;
    }
    let mut out = super::strips::StripWriter::create(&header, path, options)?;

    // The last chunk (in order) writing each row: rows are written once it is warped.
    let mut last: Vec<Option<usize>> = vec![None; grid.height];
    for (i, c) in chunks.iter().enumerate() {
        last[c.dy..c.dy + c.dh].iter_mut().for_each(|l| *l = Some(i));
    }
    // The rows warped but not yet written, from row `base`, band after band, in the output type.
    let mut rows = RasterData::new_filled(out_type, 0, 0.0);
    let mut base = 0;
    // Adds rows of the initial value up to row `upto`.
    let grow = |rows: &mut RasterData, base: usize, upto: usize| {
        let (old, new) = (rows.len() / out_bands / w, upto.saturating_sub(base));
        if new > old {
            crate::pixel::with_data!(rows, v => {
                let mut grown = Vec::with_capacity(new * w * out_bands);
                for b in 0..out_bands {
                    grown.extend_from_slice(&v[b * old * w..(b + 1) * old * w]);
                    grown.resize((b + 1) * new * w, fill_out[b] as _);
                }
                *v = grown;
            });
        }
    };
    let mut write_done = |rows: &mut RasterData, base: &mut usize, upto: usize| -> Result<()> {
        if upto <= *base {
            return Ok(());
        }
        grow(rows, *base, upto);
        let (n, total) = ((upto - *base) * w, rows.len() / out_bands);
        // The rows `from..to` of each band, one band after another.
        fn taken<T: Copy>(v: &[T], (bands, total): (usize, usize), from: usize, to: usize) -> Vec<T> {
            let mut out = Vec::with_capacity(bands * (to - from));
            for b in 0..bands {
                out.extend_from_slice(&v[b * total + from..b * total + to]);
            }
            out
        }
        let data = if n == total {
            // All of them, as most chunks have it: without a copy.
            std::mem::replace(rows, RasterData::new_filled(out_type, 0, 0.0))
        } else {
            let data = crate::pixel::map_data!(&*rows, v => taken(v, (out_bands, total), 0, n));
            crate::pixel::with_data!(rows, v => *v = taken(v, (out_bands, total), n, total));
            data
        };
        *base = upto;
        out.write(data, n / w)
    };
    // Rows no chunk writes, at the top.
    let first_row = |from: usize, done: usize| (from..grid.height).find(|r| last[*r].is_some_and(|l| l > done)).unwrap_or(grid.height);
    if chunks.is_empty() {
        write_done(&mut rows, &mut base, grid.height)?;
    }
    // What is read for a chunk: its source window and the window's mask, or, for a `sum` whose
    // window's working memory exceeds the limit, the chunk summed from its window a strip of rows
    // at a time.
    enum ChunkRead {
        Window(Box<RasterDataset>, Option<Vec<bool>>),
        Summed(SumStrips),
        /// Deferred to the calling thread when `progress` is set so strip reports obey the
        /// callback's calling-thread contract.
        SumByStrips(usize),
    }
    // Shared by the reading thread and, to read a chunk again from its exact window (see
    // `WarpContext::guessed`), the warping one.
    let src = std::sync::Mutex::new(src);
    let read_window = |c: &Chunk| -> Result<(RasterDataset, Option<Vec<bool>>)> {
        let options = crate::WindowOptions { overview, bands: Vec::new() };
        let window = crate::Window::new(c.sx, c.sy, c.sw, c.sh);
        let mut src = src.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok((src.read_window_with_cancel(window, &options, cancel)?, source_mask(&mut *src, window, overview)?))
    };
    let alpha_layout = &p.alpha;
    // Only fall back to the base header's NBITS on full-resolution reads; an overview's
    // `read_window` explicitly clears NBITS when that level is full-width.
    let src_header_bits = overview.is_none().then(|| alpha_layout.src_alpha.and_then(|sa| p.srcs[0].ds.band_sample_bits(sa))).flatten();
    let read_strip = |window: crate::Window| -> Result<Strip> {
        let options = crate::WindowOptions { overview, bands: Vec::new() };
        let (data, mask) = {
            let mut src = src.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let data = src.read_window_with_cancel(window, &options, cancel)?;
            let mask = source_mask(&mut *src, window, overview)?;
            (data, mask)
        };
        let sn = window.width * window.height;
        let (src_density, alpha_valid) = match alpha_layout.src_alpha {
            Some(sa) => {
                let bits = data.band_sample_bits(sa).or(src_header_bits);
                let (d, av) = build_src_density_data(&data.raster.data, sa, sn, data.raster.data_type, bits);
                (d, Some(av))
            }
            None => (None, None),
        };
        let src_bands: Vec<super::BandView> = alpha_layout.data_src.iter().map(|&sb| super::BandView::of(&data.raster, sb)).collect();
        let shared_valid = combine_masks(mask, alpha_valid.clone());
        let valid = validity(&src_bands, &nodata, unified, shared_valid.as_deref());
        Ok(Strip { data, valid, density: src_density, alpha_valid, shared_valid })
    };
    // The output rows warped so far, across the pipelined chunks.
    let done_pixels = std::sync::atomic::AtomicU64::new(0);
    let total_pixels = grid.width.max(1) as f64 * grid.height.max(1) as f64;
    let has_progress = progress.is_some();
    super::strips::pipelined(
        chunks.len(),
        |i| {
            if let Some(c) = cancel {
                c.check()?;
            }
            let c = &chunks[i];
            let strip = ctx.sum_strip_rows(c);
            if strip < c.sh {
                if has_progress {
                    return Ok(ChunkRead::SumByStrips(strip));
                }
                let sums = ctx.sum_in_strips(c, strip, &alpha_layout.data_src, cancel, None, &read_strip)?;
                return Ok(ChunkRead::Summed(sums));
            }
            let (window, mask) = read_window(c)?;
            Ok(ChunkRead::Window(Box::new(window), mask))
        },
        |i, read| {
            if let Some(c) = cancel {
                c.check()?;
            }
            let mut c = chunks[i];
            let done_before = done_pixels.load(std::sync::atomic::Ordering::Relaxed);
            let chunk_progress = progress.as_ref().map(|p| ChunkProgress {
                progress: p,
                base: done_before as f64 / total_pixels,
                span: (c.dw * c.dh) as f64 / total_pixels,
            });
            use crate::pixel::with_data;
            // Warps the window of a chunk into `$staged`, again from its exact window when it turns
            // out to read pixels outside the guessed one.
            macro_rules! warp_window {
                ($window:ident, $mask:ident, $sink:ident, $staged:ident, $density:ident, $fill:expr, $with:ident) => {{
                    let (mut window, mut mask) = (*$window, $mask);
                    loop {
                        if let Some(c) = cancel {
                            c.check()?;
                        }
                        ctx.missed.store(false, std::sync::atomic::Ordering::Relaxed);
                        let part = chunk_rows(&mut $staged, $density.as_deref_mut(), None, c.dw, &Chunk { dx: 0, dy: 0, ..c });
                        let sn = c.sw * c.sh;
                        let (src_density, alpha_valid) = match alpha_layout.src_alpha {
                            Some(sa) => {
                                let bits = window.band_sample_bits(sa).or(src_header_bits);
                                let (d, av) = build_src_density_data(&window.raster.data, sa, sn, window.raster.data_type, bits);
                                (d, Some(av))
                            }
                            None => (None, None),
                        };
                        let src_bands: Vec<super::BandView> =
                            alpha_layout.data_src.iter().map(|&sb| super::BandView::of(&window.raster, sb)).collect();
                        let combined = combine_masks(mask, alpha_valid.clone());
                        let valid = validity(&src_bands, &nodata, unified, combined.as_deref());
                        $with!(&window.raster.data, v => {
                            let typed: Vec<&[_]> = alpha_layout.data_src.iter().map(|&sb| &v[sb * sn..(sb + 1) * sn]).collect();
                            let data = SrcData {
                                bands: &typed,
                                valid: &valid,
                                density: src_density.as_deref(),
                                alpha_valid: alpha_valid.as_deref(),
                                shared_valid: combined.as_deref(),
                                width: c.sw,
                                origin: (c.sx, c.sy),
                            };
                            ctx.warp_chunk(&c, &data, &$sink, part, cancel, chunk_progress)
                        })?;
                        let Some(exact) = ctx.exact_chunk(&c) else { break };
                        // Warped again from the initial value, without the first attempt's warnings.
                        c = exact;
                        $staged.iter_mut().zip($fill).for_each(|(band, fill)| band.fill(*fill as _));
                        if let Some(dd) = &mut $density {
                            dd.fill(0.0);
                        }
                        $sink.nudged.store(false, Ordering::Relaxed);
                        $sink.moved_all.store(false, Ordering::Relaxed);
                        (window, mask) = read_window(&c)?;
                    }
                }};
            }
            let holds_nodata = storage.first_nodata().is_some_and(|nd| is_nodata(warp_round(nd, storage.work_type), nd));
            let sink = storage.sink(holds_nodata);
            let read = match read {
                // Without another type to compute in, each value is stored once, as it is written.
                ChunkRead::Window(window, mask)
                    if alpha_layout.dst_alpha.is_none() && storage.work_type == out_type && window.raster.data.data_type() == out_type =>
                {
                    grow(&mut rows, base, c.dy + c.dh);
                    let total = rows.len() / out_bands;
                    macro_rules! warp_same_type {
                        ($($variant:ident),*) => {
                            match &mut rows {
                                $(RasterData::$variant(rows) => {
                                    macro_rules! of_type {
                                        ($data:expr, $v:ident => $body:block) => {
                                            match $data {
                                                RasterData::$variant($v) => $body,
                                                _ => return Err(Error::InvalidData("the source's windows have different types".into())),
                                            }
                                        };
                                    }
                                    let mut staged: Vec<Vec<_>> = fill_data.iter().map(|fill| vec![*fill as _; c.dw * c.dh]).collect();
                                    let mut density: Option<Vec<f32>> = None;
                                    warp_window!(window, mask, sink, staged, density, &fill_data, of_type);
                                    for (&db, part) in alpha_layout.data_dst.iter().zip(&staged) {
                                        for (r, line) in part.chunks(c.dw).enumerate() {
                                            let at = db * total + (c.dy + r - base) * w + c.dx;
                                            rows[at..at + c.dw].copy_from_slice(line);
                                        }
                                    }
                                })*
                            }
                        };
                    }
                    warp_same_type!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
                    sink.finish();
                    None
                }
                read => Some(read),
            };
            if let Some(read) = read {
                // The chunk's part of the output, as `f64`: the output's initial value (the chunks of
                // a source don't overlap), warped.
                let mut staged: Vec<Vec<f64>> = fill_data.iter().map(|fill| vec![*fill; c.dw * c.dh]).collect();
                let mut staged_density: Option<Vec<f32>> = alpha_layout.dst_alpha.map(|_| vec![0.0f32; c.dw * c.dh]);
                match read {
                    ChunkRead::Summed(sums) => ctx.store_sum_strips(
                        &c,
                        &sums,
                        &sink,
                        chunk_rows(&mut staged, staged_density.as_deref_mut(), None, c.dw, &Chunk { dx: 0, dy: 0, ..c }),
                    ),
                    ChunkRead::SumByStrips(strip) => {
                        let sums = ctx.sum_in_strips(&c, strip, &alpha_layout.data_src, cancel, chunk_progress, &read_strip)?;
                        ctx.store_sum_strips(
                            &c,
                            &sums,
                            &sink,
                            chunk_rows(&mut staged, staged_density.as_deref_mut(), None, c.dw, &Chunk { dx: 0, dy: 0, ..c }),
                        );
                    }
                    ChunkRead::Window(window, mask) => {
                        warp_window!(window, mask, sink, staged, staged_density, &fill_data, with_data);
                    }
                }
                sink.finish();
                // Stored in the pending rows, rounded to the output type.
                grow(&mut rows, base, c.dy + c.dh);
                let total = rows.len() / out_bands;
                crate::pixel::with_data!(&mut rows, v => {
                    for (&db, part) in alpha_layout.data_dst.iter().zip(&staged) {
                        for (r, line) in part.chunks(c.dw).enumerate() {
                            let at = db * total + (c.dy + r - base) * w + c.dx;
                            for (o, x) in v[at..at + c.dw].iter_mut().zip(line) {
                                *o = warp_round(*x, out_type) as _;
                            }
                        }
                    }
                    if let (Some(da), Some(dd)) = (alpha_layout.dst_alpha, &staged_density) {
                        for (r, line) in dd.chunks(c.dw).enumerate() {
                            let at = da * total + (c.dy + r - base) * w + c.dx;
                            for (o, &d) in v[at..at + c.dw].iter_mut().zip(line) {
                                *o = dst_density_to_alpha(d, out_type, dst_alpha_bits) as _;
                            }
                        }
                    }
                });
            }
            let pixels = c.dw as u64 * c.dh as u64;
            let done = done_pixels.fetch_add(pixels, std::sync::atomic::Ordering::Relaxed) + pixels;
            if let Some(p) = &progress {
                p.report(done as f64 / total_pixels)?;
            }
            let upto = first_row(base, i);
            write_done(&mut rows, &mut base, upto)
        },
    )?;
    if let Some(c) = cancel {
        c.check()?;
    }
    if let Some(p) = &progress {
        p.report(1.0)?;
    }
    if let Some(c) = cancel {
        c.check()?;
    }
    write_done(&mut rows, &mut base, grid.height)?;
    drop(write_done);
    t.check_policy()?;
    out.finish()
}

/// Plan a virtual warp without reading source pixels.
pub(crate) fn virtual_header(source: &RasterDataset, o: &WarpOptions) -> Result<RasterDataset> {
    let p = Plan::new(&[source], o)?;
    // As GDAL's VRT authoring path: explicit destination nodata is adjusted to
    // the band type, while inherited nodata and parsed XML retain raw values.
    let nodata: Vec<_> = p
        .dst_nodata_all
        .iter()
        .map(|value| value.map(|value| if matches!(o.dst_nodata, Nodata::Auto) { value } else { super::convert_value(value, p.out_type) }))
        .collect();
    let mut header = super::raster_header(p.grid, p.out_type, p.alpha.out_bands, nodata[0], &p.dst_srs)?;
    header.band_nodata = nodata;
    inherit_metadata(&mut header, &[source], &p.alpha, o, true);
    Ok(header)
}

/// Estimate the uncompressed byte size (`width * height * out_bands * dtype_bytes`) of a
/// single-source warp without reading or computing image pixels. For swath datasets backed by
/// geolocation arrays, planning still opens the coordinate arrays to derive the output grid.
pub fn planned_output_bytes(source: &RasterDataset, o: &WarpOptions) -> Result<u128> {
    let p = Plan::new(&[source], o)?;
    Ok((p.grid.width as u128) * (p.grid.height as u128) * (p.alpha.out_bands as u128) * (p.out_type.size_bytes() as u128))
}

/// Returns whether alpha-band warping is active for `source` under `o`.
pub(crate) fn has_active_alpha(source: &RasterDataset, o: &WarpOptions) -> Result<bool> {
    let alpha = AlphaLayout::resolve(source, o)?;
    Ok(alpha.src_alpha.is_some() || alpha.dst_alpha.is_some())
}

/// Selects the source view for a serialized warp after computing its full-resolution target grid.
pub(crate) fn virtual_source_overview(source: &RasterDataset, levels: &[(usize, usize)], o: &WarpOptions) -> Result<Option<usize>> {
    let mut plan = Plan::new(&[source], o)?;
    plan.select_overview(0, levels, o)
}

/// RPC coefficients stored in a dataset's `RPC` metadata domain, such as VRT `<Metadata domain="RPC">`
/// (Reference: GDAL 3.13.3 `GDALExtractRPCInfoV2`).
fn dataset_rpc(ds: &RasterDataset) -> Result<Option<super::rpc::Rpc>> {
    for (band, domain, items) in &ds.metadata_domains {
        if band.is_none() && domain.eq_ignore_ascii_case("RPC") && !items.is_empty() {
            return super::rpc::Rpc::from_domain_metadata(items).map(Some);
        }
    }
    Ok(None)
}

/// `o`, with the GCPs of the raster at `path` (opened as `ds`) when `o` has neither GCPs nor RPCs
/// and the raster has no geotransform; else with its RPCs, as GDAL 3.13.3 picks a geotransform,
/// then GCPs, then RPCs. An empty `path` consults only `ds` (embedded GCPs and `RPC` metadata
/// domain); an incomplete or malformed `RPC` metadata domain is ignored on this automatic path (as
/// incomplete `_RPC.TXT` sidecars are), whereas [`resolve_source_warp_options`] with
/// `force_rpc = true` surfaces the validation error.
pub fn with_file_gcps<'a>(o: &'a WarpOptions, path: &str, ds: &RasterDataset) -> Result<std::borrow::Cow<'a, WarpOptions>> {
    if o.geoloc
        || o.geolocation.is_some()
        || ds.geolocation.is_some()
        || !o.gcps.is_empty()
        || o.rpc.is_some()
        || o.homography.is_some()
        || o.src_transform.is_some()
        || has_geotransform(ds)
    {
        return Ok(std::borrow::Cow::Borrowed(o));
    }
    let gcps = if !ds.gcps.is_empty() {
        ds.gcps.clone()
    } else if !path.is_empty() {
        crate::read_gcps(path)?
    } else {
        Vec::new()
    };
    if gcps.is_empty() {
        let rpc = match (!path.is_empty()).then(|| super::rpc::read_rpc(path)).transpose()?.flatten() {
            Some(rpc) => Some(rpc),
            None => dataset_rpc(ds).ok().flatten(),
        };
        if let Some(rpc) = rpc {
            return Ok(std::borrow::Cow::Owned(WarpOptions { rpc: Some(rpc), ..o.clone() }));
        }
        return Ok(std::borrow::Cow::Borrowed(o));
    }
    Ok(std::borrow::Cow::Owned(WarpOptions { gcps, ..o.clone() }))
}

/// Resolves `o` against a source raster's embedded or sidecar GCPs and RPCs (Reference: GDAL 3.13.3
/// `gdalwarp` source georeferencing selection):
/// - When `force_rpc` is `true` (as `gdalwarp -rpc`) and `o.rpc` is `None`, reads RPCs from `path`
///   (GeoTIFF tag or `_RPC.TXT`/`.RPB` sidecar), else `embedded_rpc`, else `ds`'s `RPC` metadata
///   domain, returning [`Error::InvalidArgument`] when none are present.
/// - Else when `o.gcps` is empty and a non-default GCP method or polynomial `order != 0` was
///   requested (as `gdalwarp -order` / `-tps`), reads GCPs from `ds.gcps` else `path`, returning
///   [`Error::InvalidArgument`] when none are present.
/// - Else delegates to [`with_file_gcps`], falling back to `embedded_rpc` when the source has no
///   geotransform, geolocation arrays, or GCPs.
///
/// # Errors
/// When forced RPCs or GCPs are missing, or reading metadata from `path` or `ds` fails.
pub fn resolve_source_warp_options<'a>(
    o: &'a WarpOptions,
    path: Option<&str>,
    ds: &RasterDataset,
    embedded_rpc: Option<super::rpc::Rpc>,
    force_rpc: bool,
) -> Result<std::borrow::Cow<'a, WarpOptions>> {
    let path_opt = path.filter(|p| !p.is_empty());
    if (force_rpc || o.rpc.is_some()) && (o.gcp_method != super::gcp::GcpMethod::Auto || o.order != 0) {
        return Err(Error::InvalidArgument("`order` and `gcp_method` cannot be combined with `rpc`".into()));
    }
    if force_rpc {
        if o.rpc.is_some() {
            return Ok(std::borrow::Cow::Borrowed(o));
        }
        let rpc = match path_opt.map(super::rpc::read_rpc).transpose()?.flatten() {
            Some(rpc) => Some(rpc),
            None => match embedded_rpc {
                Some(rpc) => Some(rpc),
                None => dataset_rpc(ds)?,
            },
        };
        let rpc = rpc.ok_or_else(|| Error::InvalidArgument("source raster has no RPC metadata".into()))?;
        return Ok(std::borrow::Cow::Owned(WarpOptions { rpc: Some(rpc), ..o.clone() }));
    }
    if o.gcps.is_empty() && (o.gcp_method != super::gcp::GcpMethod::Auto || o.order != 0) {
        let gcps = if !ds.gcps.is_empty() {
            ds.gcps.clone()
        } else if let Some(p) = path_opt {
            crate::read_gcps(p)?
        } else {
            Vec::new()
        };
        if gcps.is_empty() {
            return Err(Error::InvalidArgument("source raster has no GCPs; supply `gcps` or omit `order` and `gcp_method`".into()));
        }
        return Ok(std::borrow::Cow::Owned(WarpOptions { gcps, ..o.clone() }));
    }
    let resolved = with_file_gcps(o, path_opt.unwrap_or(""), ds)?;
    if resolved.gcps.is_empty()
        && resolved.rpc.is_none()
        && !resolved.geoloc
        && resolved.geolocation.is_none()
        && ds.geolocation.is_none()
        && resolved.homography.is_none()
        && resolved.src_transform.is_none()
        && !has_geotransform(ds)
        && let Some(rpc) = embedded_rpc
    {
        let mut owned = resolved.into_owned();
        owned.rpc = Some(rpc);
        return Ok(std::borrow::Cow::Owned(owned));
    }
    Ok(resolved)
}

/// Whether the destination grid is the source grid shifted by whole pixels, as GDAL 3.12's
/// `GDALTransformIsTranslationOnPixelBoundaries()`: identical pixel sizes and rotation/shear
/// terms, with the destination origin within `1e-6` source pixels of an integer pixel corner.
fn is_pixel_translation(src: &[f64; 6], dst: &[f64; 6]) -> bool {
    if src[1] != dst[1] || src[2] != dst[2] || src[4] != dst[4] || src[5] != dst[5] {
        return false;
    }
    let Some(inv) = invert_gt(src) else {
        return false;
    };
    let dx = inv[1] * (dst[0] - src[0]) + inv[2] * (dst[3] - src[3]);
    let dy = inv[4] * (dst[0] - src[0]) + inv[5] * (dst[3] - src[3]);
    let near_int = |v: f64| v.is_finite() && (v - v.round()).abs() <= 1e-6;
    near_int(dx) && near_int(dy)
}

/// Per-band validity masks (`None`: all valid), from nodata values and a cutline mask. With a
/// unified nodata, a pixel is invalid only when every band is nodata.
fn validity(bands: &[super::BandView], nodata: &[Option<f64>], unified: bool, cut: Option<&[bool]>) -> Vec<Option<Vec<bool>>> {
    let combine = |m: Option<Vec<bool>>| -> Option<Vec<bool>> {
        match (m, cut) {
            (Some(mut m), Some(c)) => {
                m.iter_mut().zip(c).for_each(|(a, b)| *a &= *b);
                Some(m)
            }
            (None, Some(c)) => Some(c.to_vec()),
            (m, None) => m,
        }
    };
    if unified && nodata.iter().all(Option::is_some) {
        let n = bands[0].len();
        let m: Vec<bool> = (0..n).map(|i| bands.iter().zip(nodata).any(|(b, nd)| !is_nodata(b.get(i), nd.unwrap()))).collect();
        let m = combine(Some(m));
        return vec![m; bands.len()];
    }
    bands.iter().zip(nodata).map(|(b, nd)| combine(nd.map(|nd| b.valid(nd)))).collect()
}

/// Maximum subdivisions per cutline edge during cross-CRS densification.
const MAX_CUTLINE_EDGE_STEPS: usize = 4096;
/// Maximum total output vertices per cutline ring during cross-CRS densification.
const MAX_CUTLINE_RING_POINTS: usize = 65_536;

/// Subdivides a cutline ring in the cutline CRS and returns the densified vertices transformed
/// into the source CRS, targeting roughly one source pixel per segment (matching GDAL 3.13.3
/// cross-CRS cutline densification behavior). Subdivisions per edge are capped at
/// [`MAX_CUTLINE_EDGE_STEPS`] and total output vertices per ring are capped at
/// [`MAX_CUTLINE_RING_POINTS`], with the remaining budget spread evenly across remaining edges.
/// `min_steps` sets a floor per edge (e.g. `32` for `cutline_extent` when reprojecting to a
/// different destination CRS). Interpolated interior points outside the projection domain are
/// skipped with a warning (leaving a chord between neighbouring points); vertex failures and
/// strict CRS policy errors (`ONLY_BEST=YES`, `ALLOW_BALLPARK=NO`) return an error.
fn densify_ring_to_src(ring: &[(f64, f64)], to_src: &Transformer, inv_gt: &[f64; 6], min_steps: usize) -> Result<Vec<(f64, f64)>> {
    if ring.is_empty() {
        return Ok(Vec::new());
    }
    let closed = ring.len() > 1 && ring.first() == ring.last();
    let edge_count = if closed { ring.len() - 1 } else { ring.len() };
    let mut out = Vec::with_capacity(ring.len());
    let mut budget = MAX_CUTLINE_RING_POINTS.saturating_sub(edge_count + usize::from(closed));
    let mut prev = to_src.transform(ring[0].0, ring[0].1)?;
    let first_src = prev;
    let mut skipped = 0usize;
    for i in 0..edge_count {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        let sa = prev;
        let sb = if i + 1 == edge_count { first_src } else { to_src.transform(b.0, b.1)? };
        let pa = apply_gt(inv_gt, sa.0, sa.1);
        let pb = apply_gt(inv_gt, sb.0, sb.1);
        let px_dist = (pb.0 - pa.0).hypot(pb.1 - pa.1);
        let want = if a == b {
            1
        } else if px_dist.is_finite() && px_dist > 1.0 {
            (px_dist.ceil() as usize).min(MAX_CUTLINE_EDGE_STEPS).max(min_steps.max(1))
        } else {
            min_steps.max(1)
        };
        let remaining_edges = edge_count - i;
        let extra = want.saturating_sub(1).min(budget / remaining_edges);
        let steps = extra + 1;
        budget -= extra;
        out.push(sa);
        for k in 1..steps {
            let f = k as f64 / steps as f64;
            match to_src.transform_domain(a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f)? {
                Some(p) => out.push(p),
                None => skipped += 1,
            }
        }
        prev = sb;
    }
    if skipped > 0 {
        // Interior samples outside the projection domain are skipped rather than aborting a cutline
        // whose vertices transformed successfully.
        crate::warnings::warn(format!("skipped {skipped} densified cutline point(s) outside the source projection domain"));
    }
    if closed {
        out.push(first_src);
    }
    Ok(out)
}

/// Whether a crop to the pixels a cutline touches, at a set resolution, starts from the source's
/// pixel edges. A deliberate difference from GDAL 3.13.3, which starts from multiples of the
/// resolution, as with `-tap`, and can miss touched pixels when the source's edges are not on them:
/// with edges at 0.3, 1.3..., `-tr 1 1` starts at 1.0 in GDAL and at 1.3 here. `-tap`, a reprojection
/// and a rotated source, whose edges the north-up output cannot follow, take the multiples.
fn crops_on_source_edges(s: &Source, dst_srs: &SpatialRef, o: &WarpOptions) -> bool {
    let gt = s.grid.geo_transform;
    o.cutline_all_touched
        && !o.target_aligned_pixels
        && o.resolution.is_some_and(|(x, y)| x.is_finite() && y.is_finite() && x > 0.0 && y > 0.0)
        && gt[2] == 0.0
        && gt[4] == 0.0
        && same_crs(&s.srs, dst_srs)
}

/// The transformed extent of a cutline, as `gdalwarp -crop_to_cutline` computes it, except that
/// cross-CRS cutline rings are densified in the cutline CRS targeting roughly one source pixel
/// per segment so the envelope captures curved projection edges (which can differ by a row on
/// sparse polygons compared with GDAL 3.13.3's `-crop_to_cutline`), and for `crops_on_source_edges`.
fn cutline_extent(c: &Cutline, s: &Source, dst_srs: &SpatialRef, o: &WarpOptions) -> Result<(f64, f64, f64, f64)> {
    let to_src: Option<Transformer> = match &c.srs {
        Some(cs) if !same_crs(cs, &s.srs) => Some(Transformer::with_options(cs, &s.srs, &s.transform_options)?),
        _ => None,
    };
    let to_dst = (!same_crs(&s.srs, dst_srs)).then(|| Transformer::with_options(&s.srs, dst_srs, &s.transform_options)).transpose()?;
    let inv = to_src
        .as_ref()
        .map(|_| invert_gt(&s.grid.geo_transform).ok_or_else(|| Error::InvalidData("invalid geotransform".into())))
        .transpose()?;
    let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut push = |mut p: (f64, f64)| -> Result<()> {
        if let Some(td) = &to_dst {
            p = td.transform(p.0, p.1)?;
        }
        x0 = x0.min(p.0);
        y0 = y0.min(p.1);
        x1 = x1.max(p.0);
        y1 = y1.max(p.1);
        Ok(())
    };
    for poly in &c.polygons {
        for ring in poly {
            if ring.is_empty() {
                continue;
            }
            if let (Some(t), Some(inv_gt)) = (&to_src, &inv) {
                let min_steps = if to_dst.is_some() { 32 } else { 1 };
                for p in densify_ring_to_src(ring, t, inv_gt, min_steps)? {
                    push(p)?;
                }
            } else {
                for w in ring.windows(2).chain(std::iter::once(&ring[ring.len().saturating_sub(1)..])) {
                    // Densify each edge in the source CRS before reprojecting it.
                    let a = w[0];
                    let b = *w.get(1).unwrap_or(&w[0]);
                    let steps = if to_dst.is_some() && w.len() == 2 { 32 } else { 1 };
                    for k in 0..steps {
                        let f = k as f64 / steps as f64;
                        push((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f))?;
                    }
                }
            }
        }
    }
    let resolution = set_resolution(o);
    if to_dst.is_none() && (resolution.is_none() || crops_on_source_edges(s, dst_srs, o)) {
        // No reprojection: snap on the source's pixel boundaries.
        let gt = s.grid.geo_transform;
        const REL: f64 = 1e-3;
        if o.cutline_all_touched {
            // Outwards, to keep every touched pixel, whichever way the rows and columns run (GDAL 3.13.3
            // rounds inwards along the flipped axis of a south-up or mirrored source).
            // As GDAL, ignore a contact under `REL` only without a resolution. With one, allow just for rounding.
            let min_contact = if resolution.is_some() { 1e-6 } else { REL };
            let grow = |lo: f64, hi: f64, origin: f64, step: f64| {
                let (a, b) = ((lo - origin) / step, (hi - origin) / step);
                let first = origin + (a.min(b) + min_contact).floor() * step;
                let last = origin + (a.max(b) - min_contact).ceil() * step;
                (first.min(last), first.max(last))
            };
            (x0, x1) = grow(x0, x1, gt[0], gt[1]);
            (y0, y1) = grow(y0, y1, gt[3], gt[5]);
            if let Some((xres, yres)) = resolution {
                // Whole output pixels from the top-left corner, covering the last touched source pixels.
                // `REL` keeps a resolution given with few digits from adding one more.
                x1 = x0 + ((x1 - x0 - REL * gt[1].abs().min(xres)) / xres).ceil().max(1.0) * xres;
                y0 = y1 - ((y1 - y0 - REL * gt[5].abs().min(yres)) / yres).ceil().max(1.0) * yres;
            }
        } else {
            // Inwards.
            x0 = gt[0] + ((x0 - gt[0]) / gt[1] - REL).ceil() * gt[1];
            y0 = gt[3] + ((y0 - gt[3]) / gt[5] + REL).floor() * gt[5];
            x1 = gt[0] + ((x1 - gt[0]) / gt[1] + REL).floor() * gt[1];
            y1 = gt[3] + ((y1 - gt[3]) / gt[5] - REL).ceil() * gt[5];
        }
    }
    for t in [&to_src, &to_dst].into_iter().flatten() {
        t.check_policy()?;
    }
    if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
        return Err(Error::InvalidArgument("the cutline has no points to crop to".into()));
    }
    Ok((x0, y0, x1, y1))
}

/// Transforms and densifies a cutline's polygons into a source's pixel coordinate space.
/// Cross-CRS cutline rings are densified in the cutline CRS targeting roughly one source pixel
/// per segment (matching GDAL 3.13.3 behavior).
fn cutline_pixel_polygons(c: &Cutline, s: &Source) -> Result<Polygons> {
    let to_src: Option<Transformer> = match &c.srs {
        Some(cs) if !same_crs(cs, &s.srs) => Some(Transformer::with_options(cs, &s.srs, &s.transform_options)?),
        _ => None,
    };
    let inv = invert_gt(&s.grid.geo_transform).ok_or_else(|| Error::InvalidData("invalid geotransform".into()))?;
    let polys: Polygons = match &to_src {
        Some(t) => c
            .polygons
            .iter()
            .map(|p| {
                p.iter()
                    .map(|r| Ok(densify_ring_to_src(r, t, &inv, 1)?.into_iter().map(|(sx, sy)| apply_gt(&inv, sx, sy)).collect()))
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()?,
        None => c.map(&|x, y| Some(apply_gt(&inv, x, y)))?,
    };
    if let Some(t) = &to_src {
        t.check_policy()?;
    }
    Ok(polys)
}

/// Rasterizes pre-transformed cutline pixel-space polygons into a boolean mask for `window`.
fn rasterize_cutline_window(polys: &Polygons, window: crate::Window, all_touched: bool) -> Vec<bool> {
    let (w, h) = (window.width, window.height);
    if !all_touched {
        return rasterize_polygons_window(polys, window);
    }
    use crate::vector::{Coord, Geometry, Ring};
    let ring = |r: &Vec<(f64, f64)>| Ring::new(r.iter().map(|&(x, y)| Coord::xy(x, y)).collect());
    let parts = polys.iter().filter(|p| !p.is_empty()).map(|p| (ring(&p[0]), p[1..].iter().map(ring).collect())).collect();
    let g = Geometry::MultiPolygon(parts);
    let burned = super::rasterize::burn_geometries([(&g, 1.0)], [window.x as f64, 1.0, 0.0, window.y as f64, 0.0, 1.0], (w, h), 0.0, true);
    burned.into_iter().map(|v| v != 0.0).collect()
}

/// Rasterizes the cutline in a source's pixel space: pixels whose centre is inside are valid.
/// With `all_touched`, pixels the cutline touches are valid too.
/// Cross-CRS cutline rings are densified in the cutline CRS targeting roughly one source pixel
/// per segment (matching GDAL 3.13.3 behavior).
#[cfg(test)]
fn cutline_mask(c: &Cutline, s: &Source, all_touched: bool) -> Result<Vec<bool>> {
    let polys = cutline_pixel_polygons(c, s)?;
    Ok(rasterize_cutline_window(&polys, crate::Window::full(s.grid.width, s.grid.height), all_touched))
}

/// Test wrapper around [`rasterize_polygons_window`] for a full `(0, 0, w, h)` grid.
#[cfg(test)]
pub(crate) fn rasterize_polygons(polys: &[Vec<Vec<(f64, f64)>>], w: usize, h: usize) -> Vec<bool> {
    rasterize_polygons_window(polys, crate::Window::full(w, h))
}

/// Burns polygons (in global source pixel coordinates) into a mask for `window` without shifting
/// vertices per chunk, avoiding per-window allocations and 1-ULP shift drift.
fn rasterize_polygons_window(polys: &[Vec<Vec<(f64, f64)>>], window: crate::Window) -> Vec<bool> {
    let (ox, oy, w, h) = (window.x, window.y, window.width, window.height);
    let (oxf, oyf) = (ox as f64, oy as f64);
    let mut mask = vec![false; w * h];
    let mut xs = Vec::new();
    for poly in polys {
        let (mut ymin, mut ymax) = (f64::INFINITY, f64::NEG_INFINITY);
        for p in poly.iter().flatten() {
            ymin = ymin.min(p.1);
            ymax = ymax.max(p.1);
        }
        if !ymin.is_finite() {
            continue;
        }
        let r0 = (ymin.floor().max(oyf) as usize).saturating_sub(oy);
        let r1 = (ymax.ceil().max(oyf) as usize).saturating_sub(oy).min(h);
        for row in r0..r1 {
            let y = (oy + row) as f64 + 0.5;
            xs.clear();
            for ring in poly {
                let n = ring.len();
                for i in 0..n {
                    let (a, b) = (ring[i], ring[(i + 1) % n]);
                    if a == b {
                        continue;
                    }
                    let (lo, hi) = if a.1 < b.1 { (a, b) } else { (b, a) };
                    if y < lo.1 || y >= hi.1 {
                        continue;
                    }
                    xs.push(lo.0 + (y - lo.1) * (hi.0 - lo.0) / (hi.1 - lo.1));
                }
            }
            xs.sort_by(f64::total_cmp);
            for pair in xs.chunks(2) {
                if pair.len() < 2 {
                    break;
                }
                let c0 = ((pair[0] + 0.5).floor().max(oxf) as usize).saturating_sub(ox);
                let c1 = ((pair[1] + 0.5).floor().max(oxf) as usize).saturating_sub(ox).min(w);
                for col in c0..c1 {
                    mask[row * w + col] = true;
                }
            }
        }
    }
    mask
}

/// A chunk of the output and the source window it reads.
#[derive(Debug, Clone, Copy)]
struct Chunk {
    dx: usize,
    dy: usize,
    dw: usize,
    dh: usize,
    sx: usize,
    sy: usize,
    sw: usize,
    sh: usize,
    /// The unpadded size of the source window (GDAL's `dfSrcXSizeRaw`, `dfSrcYSizeRaw`).
    raw_w: f64,
    raw_h: f64,
    /// The part of the output, `(x, y, width, height)`, that GDAL 3.13.3 warps at once, when the chunk is
    /// only what a source reaches of it ([`Chunk::cut`]).
    frame: Option<(usize, usize, usize, usize)>,
}

impl Chunk {
    /// Leaves the chunk the part of it in `window` of the output, and returns whether any is left.
    fn cut(&mut self, (x, y, w, h): (usize, usize, usize, usize)) -> bool {
        let frame = (self.dx, self.dy, self.dw, self.dh);
        let (x0, y0) = (self.dx.max(x), self.dy.max(y));
        let (x1, y1) = ((self.dx + self.dw).min(x + w), (self.dy + self.dh).min(y + h));
        if x0 >= x1 || y0 >= y1 {
            return false;
        }
        (self.dx, self.dy, self.dw, self.dh) = (x0, y0, x1 - x0, y1 - y0);
        if (x0, y0, x1 - x0, y1 - y0) != frame {
            self.frame = Some(frame);
        }
        true
    }
}

/// For four transformed unit-square corners in GDAL's 00, 10, 01, 11 order that make a nearly
/// upright rectangle, by GDAL 3.13.3's thresholds: the products of the squared lengths of its
/// opposite edges, along x and y.
#[inline(always)]
fn square_products(p: [(f64, f64); 4]) -> Option<(f64, f64)> {
    let edge = |a: usize, b: usize| (p[b].0 - p[a].0, p[b].1 - p[a].1);
    let length2 = |v: (f64, f64)| v.0 * v.0 + v.1 * v.1;
    let (v01, v23) = (edge(0, 1), edge(2, 3));
    let (a, b, c, d) = (length2(v01), length2(v23), length2(edge(0, 2)), length2(edge(1, 3)));
    (v01.1.abs() < 0.35 * v01.0 && v23.1.abs() < 0.35 * v23.0 && (a - b).abs() < 0.1 * a.abs() && (c - d).abs() < 0.1 * c.abs())
        .then_some((a * b, c * d))
}

/// Twice the area, signed, of the quadrilateral of four corners in GDAL's 00, 10, 01, 11 order.
#[inline(always)]
fn square_area2(p: [(f64, f64); 4]) -> f64 {
    let poly = [p[0], p[1], p[3], p[2]];
    let mut area = 0.0;
    for i in 0..4 {
        area += poly[i].0 * (poly[(i + 1) % 4].1 - poly[(i + 3) % 4].1);
    }
    area
}

/// Scales from four transformed unit-square corners in GDAL's 00, 10, 01, 11 order.
fn square_scales(p: [(f64, f64); 4]) -> Option<(f64, f64)> {
    let (x, y) = if let Some((x, y)) = square_products(p) {
        (x.sqrt().sqrt(), y.sqrt().sqrt())
    } else {
        let side = (0.5 * square_area2(p).abs()).sqrt();
        (side, side)
    };
    (x > 1e-10 && y > 1e-10).then_some((1.0 / x, 1.0 / y))
}

/// GDAL 3.12.1's kernel scale along an axis whose footprint is `width` source pixels wide: its
/// inverse, or that of the nearest whole number of pixels within 0.05 of it, and 1 for an empty
/// or infinite footprint.
#[inline(always)]
fn axis_range_scale(width: f64) -> f64 {
    if !width.is_finite() || width <= 1e-10 {
        return 1.0;
    }
    if width > 1.0 {
        // Positive `width`: truncation of `width + 0.5` matches `round()` without libm.
        let nearest = if width < super::TWO_52 { ((width + 0.5) as i64) as f64 } else { width };
        if (width - nearest).abs() < 0.05 {
            return 1.0 / nearest;
        }
    }
    1.0 / width
}

/// Whether every pixel footprint between corner rows `top` and `bottom` has all four edges under
/// 1.98 pixels, its corners transformed: then [`square_scales_above_half`] holds for it, the
/// products of its squared opposite edges being under 1.98^4 < 15.4, and twice its area under
/// 2 * 1.98^2 < 7.9 (twice the area of each of the two triangles it splits into, 0-1-3 and
/// 0-3-2, is at most the product of two of its edges). It must change with that function.
fn short_edges(top: &CornerRow, bottom: &CornerRow) -> bool {
    const LONGEST2: f64 = 1.98 * 1.98;
    let n = top.x.len();
    let length2 = |dx: f64, dy: f64| dx * dx + dy * dy;
    // Accumulated without an early exit, so that the loop vectorizes; NaN fails `<=`.
    let mut short = top.ok.iter().chain(&bottom.ok).all(|&ok| ok);
    for i in 0..n {
        short &= length2(bottom.x[i] - top.x[i], bottom.y[i] - top.y[i]) <= LONGEST2;
    }
    for row in [top, bottom] {
        for i in 1..n {
            short &= length2(row.x[i] - row.x[i - 1], row.y[i] - row.y[i - 1]) <= LONGEST2;
        }
    }
    short
}

/// Whether both of [`square_scales`]'s scales of `p` are surely above 0.5 (or it has none),
/// without its square roots: a margin below the threshold leaves rounding out of the question.
/// `false` means "compute them". [`short_edges`]' bound must change with it.
fn square_scales_above_half(p: [(f64, f64); 4]) -> bool {
    match square_products(p) {
        // sqrt(sqrt(15.9)) < 1.9969: each scale, its inverse, is above 0.5008.
        Some((x, y)) => x < 15.9 && y < 15.9,
        // sqrt(0.5 * 7.9) < 1.988: the scale is above 0.503.
        None => square_area2(p).abs() < 7.9,
    }
}

/// Source pixels added around GDAL's estimate of a chunk's window when it is guessed (see
/// `WarpContext::guessed`): enough for the estimate's approximation to hold every tap mostly.
const GUESS_PAD: usize = 2;

/// Output rows between the rows of corners that bound a region's window (see
/// `WarpContext::sampled_source_window`).
const SAMPLED_ROWS: usize = 32;

/// The least and greatest columns of the shortest arc that holds every column of `columns` on a
/// circle of `turn` columns, when it is shorter than half a turn: each column is moved by whole
/// turns to the place nearest the first, which lays columns that fit in less than half a turn out
/// along that arc.
fn short_arc(columns: &[f64], turn: f64) -> Option<(f64, f64)> {
    let (&first, rest) = columns.split_first()?;
    let (low, high) = rest.iter().fold((first, first), |(low, high), &x| {
        let x = x - ((x - first) / turn).round() * turn;
        (low.min(x), high.max(x))
    });
    (high - low < turn / 2.0 - 1e-7).then_some((low, high))
}

/// The source pixels that may be looked at for each output pixel to find that none is invalid:
/// about where one thread looking at them costs what four threads save in a nearest warp.
const SCANNED_PER_OUTPUT_PIXEL: usize = 8;

/// In tests, keeps the validity planes of windows without invalid pixels (see
/// `WarpContext::warp_chunk`), to compare the masked kernels with the unmasked ones.
#[cfg(test)]
static KEEP_VALID_PLANES: AtomicBool = AtomicBool::new(false);

// In tests, the chunks of masked sources that this thread warped without their validity planes,
// and with them (see `WarpContext::warp_chunk`).
#[cfg(test)]
thread_local! {
    static CHUNKS_WITHOUT_AND_WITH_PLANES: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// In tests, sends every pixel through `warp_row_with`'s general loop, to compare it with the
/// lean one.
#[cfg(test)]
static GENERAL_ROWS: AtomicBool = AtomicBool::new(false);

/// Held by the tests that set [`GENERAL_ROWS`].
#[cfg(test)]
static GENERAL_ROWS_LOCK: Mutex<()> = Mutex::new(());

/// In tests, the pixels `warp_row_with`'s lean loop sampled.
#[cfg(test)]
static LEAN_PIXELS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// In tests, the pixels of their own kernel scales that `warp_row_with`'s lean loop sampled.
#[cfg(test)]
static LEAN_RESCALED_PIXELS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// In tests, gives every pixel of a grid-invariant row its own kernel even when one kernel at
/// scales (1, 1) serves them all, to compare with that shared kernel.
#[cfg(test)]
static PER_PIXEL_KERNELS: AtomicBool = AtomicBool::new(false);

/// In tests, the grid-invariant rows that shared one kernel at scales (1, 1).
#[cfg(test)]
static UNIT_ROWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    /// Warps every source over the whole output, read whole, in tests that compare it with the part
    /// it reaches ([`Plan::reach`]).
    static WHOLE_OUTPUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Source pixels taken off every side of a guessed window, in tests.
    static GUESS_SHRINK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Chunks warped again from their exact window on this thread, in tests.
    static GUESS_RETRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Source windows computed (not served from [`RegionWarp`]'s cache) on this thread, in tests.
    static WINDOW_COMPUTATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Longitude facts of a warp's source, constant over the warp (see [`WarpContext::source_wrap`]).
#[derive(Clone, Copy)]
struct SourceWrap {
    /// The source covers exactly one turn of longitude: columns wrap around.
    global: bool,
    /// A regional source's columns per turn, to bring points from the next turn back onto it.
    regional_turn: Option<f64>,
}

struct WarpContext<'a> {
    kernel_version: KernelVersion,
    grid_invariant: bool,
    periodic_longitude: bool,
    t: &'a GenImgProj,
    approx: Approx<'a>,
    src_w: usize,
    src_h: usize,
    resampling: Resampling,
    translation: bool,
    memory_limit: f64,
    /// The source is in memory, whole (`warp`, not a reader): with stable sampling, a chunk
    /// takes the whole source as its window instead of bounding its kernels pixel by pixel.
    resident: bool,
    /// Stable sampling of a read source (`resident` false, a point kernel): chunks read a window
    /// estimated from their edges, padded, and [`Self::warp_row_with`] checks that it holds every
    /// tap, setting `missed` otherwise; the chunk is then warped again from its exact window.
    /// [`RegionWarp`], whose caller read the window, refuses the warp instead.
    guessed: bool,
    missed: std::sync::atomic::AtomicBool,
    bands: usize,
    out_bits: usize,
    /// Source data held per pixel during a read, including simultaneous conversion buffers.
    source_bits: usize,
    src_has_nodata: bool,
    /// Whether a source alpha band supplies `pafUnifiedSrcDensity` (GDAL 3.13.3).
    src_has_alpha: bool,
    /// Whether a destination alpha band receives `pafDstDensity` (GDAL 3.13.3).
    dst_has_alpha: bool,
    /// GDAL's unified source validity (`panUnifiedSrcValid`): an output pixel whose source pixel
    /// under the sample point is invalid in every band is left unwritten.
    global_validity: bool,
    dst_has_nodata: bool,
    cutline: bool,
    /// Whether band 0's validity is GDAL's unified source mask (`panUnifiedSrcValid`): an output
    /// pixel whose source pixel is invalid is skipped, whatever the kernel.
    unified_center: bool,
    /// GDAL's `SOURCE_EXTRA` warp option.
    source_extra: Option<usize>,
    /// GDAL's `SAMPLE_STEPS=ALL` warp option.
    sample_all: bool,
    /// A grid of source points and where they land in the output (computed once).
    #[allow(clippy::type_complexity)]
    src_grid: std::sync::OnceLock<(Vec<(f64, f64)>, Vec<(f64, f64)>, Vec<bool>)>,
    /// Points on the north and the south pole of the source's CRS ([`SourcePoles`]): each its
    /// source pixel and where it lands in the output, `[sx, sy, dx, dy]` (computed once).
    poles: std::sync::OnceLock<[Vec<[f64; 4]>; 2]>,
    /// The full-resolution pixels each source pixel stands for, which a `sum` counts it for: more
    /// than 1 when the source is an overview.
    sum_scale: f64,
    /// Keep sequential tap accumulation even when writing directly to non-`f64` output types.
    seq_accum: bool,
    /// The window `(x, y, width, height)` given to every chunk of a source in memory, when it is
    /// not the whole source ([`Plan::reach`]).
    shared_window: Option<(usize, usize, usize, usize)>,
    /// Whether a window of the whole source holds no invalid pixel (see `WarpContext::warp_chunk`),
    /// found once per context, which warps one source: a source in memory on a grid-invariant grid
    /// gives every chunk all of it.
    whole_window_valid: std::sync::OnceLock<bool>,
    /// [`Self::area_tolerance`], found once.
    area_tolerance: std::sync::OnceLock<f64>,
}

/// A source's pixels, or a window of them: `width` columns from the source's pixel `origin`.
struct SrcData<'a, T> {
    bands: &'a [&'a [T]],
    valid: &'a [Option<Vec<bool>>],
    /// Unified source density from the source alpha band in `[0.0, 1.0]`, when any pixel in the
    /// window has partial transparency (`0 < d < 1`); `None` when no alpha band or binary 0/1.
    density: Option<&'a [f32]>,
    /// Binary alpha validity (`alpha > 0`), when a source alpha band is active.
    alpha_valid: Option<&'a [bool]>,
    /// Shared validity mask (cutline and/or dataset mask, intersected with `alpha_valid`),
    /// independent of per-band nodata masks.
    shared_valid: Option<&'a [bool]>,
    width: usize,
    origin: (usize, usize),
}

/// The output warped into: all its bands (`n` values each, rows of `width`), in its type.
struct Target<'a> {
    out: &'a mut RasterData,
    width: usize,
    n: usize,
    /// The initial value for each warped data band, rounded to the output type.
    fill: &'a [f64],
    /// 0-based output band index for each warped data band.
    data_dst: &'a [usize],
    /// 0-based output band index of the destination alpha band, when present.
    dst_alpha: Option<usize>,
    /// Destination sample width (`NBITS`) when writing packed TIFF alpha, else `None` (full width).
    dst_alpha_bits: Option<u16>,
    out_type: DataType,
    /// Whether this is the first source (whose chunks find the output at its initial value).
    first: bool,
}

/// Warps a source's chunks into the output: each chunk's part of the output as `f64` (the first
/// source's chunks don't overlap: the output there is still its initial value), warped, then
/// stored back. The chunks of a source partition the output (`collect_chunks`), and the values
/// stored are already rounded to the output type (`Sink::value`), so storing them back is exact.
fn warp_source<T: crate::pixel::Pixel>(
    ctx: &WarpContext,
    chunks: &[Chunk],
    data: &SrcData<T>,
    storage: &Storage,
    t: Target,
    cancel: Option<&Cancellation>,
    progress: Option<ChunkProgress<'_>>,
) -> Result<()> {
    let total_pixels: f64 = chunks.iter().map(|c| (c.dw * c.dh) as f64).sum::<f64>().max(1.0);
    let done_pixels = std::cell::Cell::new(0usize);
    warp_chunks(chunks, data.bands.len(), storage, t, cancel, |c, sink, rows| {
        let done = done_pixels.get();
        let cp = progress.map(|p| ChunkProgress {
            progress: p.progress,
            base: p.base + p.span * (done as f64 / total_pixels),
            span: p.span * ((c.dw * c.dh) as f64 / total_pixels),
        });
        ctx.warp_chunk(c, data, sink, rows, cancel, cp)?;
        done_pixels.set(done + c.dw * c.dh);
        if ctx.missed.load(Ordering::Relaxed) {
            // The chunk is warped again from its exact window (see `exact_chunk`): this attempt's
            // nodata warnings are not published.
            sink.nudged.store(false, Ordering::Relaxed);
            sink.moved_all.store(false, Ordering::Relaxed);
        }
        Ok(())
    })
}

/// Iterates over `stride`-sized row slices of `data`, dispatching to `par::chunks_mut` only when
/// `parallel` is true so small chunks avoid waking worker threads for microsecond copy loops.
fn for_each_chunk_row<T: Send>(data: &mut [T], stride: usize, parallel: bool, f: impl Fn(usize, &mut [T]) + Sync + Send) {
    if parallel {
        crate::par::chunks_mut(data, stride, f);
    } else {
        for (r, row) in data.chunks_mut(stride).enumerate() {
            f(r, row);
        }
    }
}

/// [`warp_source`], each chunk's part of the output (its rows, `bands` data bands and optional
/// destination alpha density) warped by `warp`.
fn warp_chunks(
    chunks: &[Chunk],
    bands: usize,
    storage: &Storage,
    t: Target,
    cancel: Option<&Cancellation>,
    warp: impl Fn(&Chunk, &Sink, Vec<RowOut>) -> Result<()>,
) -> Result<()> {
    let (w, n) = (t.width, t.n);
    let mut staged: Vec<Vec<f64>> = vec![Vec::new(); bands];
    let mut staged_density: Option<Vec<f32>> = t.dst_alpha.map(|_| Vec::new());
    let mut initial_density: Option<Vec<f32>> = (t.dst_alpha.is_some() && !t.first).then(Vec::new);
    let inv_alpha_max = (1.0f64 / alpha_max(t.out_type, t.dst_alpha_bits)) as f32;
    /// Minimum chunk pixel count before `warp_chunks` dispatches staging/unstage copies to the
    /// parallel pool: smaller chunks (such as 512x128 warped VRT blocks) finish in tens of
    /// microseconds serially, where waking worker threads only adds contention.
    const PAR_COPY_MIN_PIXELS: usize = 262_144;
    for c in chunks {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        let rows = c.dy..c.dy + c.dh;
        let par_copy = c.dw.saturating_mul(c.dh) >= PAR_COPY_MIN_PIXELS;
        for (d, part) in staged.iter_mut().enumerate() {
            let db = t.data_dst[d];
            part.clear();
            part.resize(c.dw * c.dh, t.fill[d]);
            if !t.first {
                crate::pixel::with_data!(&*t.out, v => {
                    let src = &v[db * n + rows.start * w..db * n + rows.end * w];
                    for_each_chunk_row(part, c.dw, par_copy, |r, o| {
                        for (o, x) in o.iter_mut().zip(&src[r * w + c.dx..r * w + c.dx + c.dw]) {
                            *o = crate::pixel::Pixel::to_f64(*x);
                        }
                    });
                });
            }
        }
        if let (Some(da), Some(dd)) = (t.dst_alpha, &mut staged_density) {
            dd.clear();
            dd.resize(c.dw * c.dh, 0.0f32);
            if !t.first {
                crate::pixel::with_data!(&*t.out, v => {
                    let src = &v[da * n + rows.start * w..da * n + rows.end * w];
                    for_each_chunk_row(dd, c.dw, par_copy, |r, o| {
                        for (o, x) in o.iter_mut().zip(&src[r * w + c.dx..r * w + c.dx + c.dw]) {
                            let val = crate::pixel::Pixel::to_f64(*x);
                            *o = if val.is_nan() { 0.0 } else { ((val as f32) * inv_alpha_max).clamp(0.0, 1.0) };
                        }
                    });
                });
            }
            if let Some(init) = &mut initial_density {
                init.clear();
                init.extend_from_slice(dd);
            }
        }
        // WarpRegionToBuffer() makes a chunk's output validity mask from the values the chunk
        // starts with: the initial value for the first source, else the values already there.
        let holds_nodata = match storage.first_nodata() {
            Some(nd) if t.first => is_nodata(warp_round(nd, storage.work_type), nd),
            Some(nd) => {
                staged.iter().take(1).any(|band| band.iter().any(|v| is_nodata(*v, nd)))
                    || c.frame.is_some_and(|(x, y, fw, fh)| {
                        let band = t.data_dst[0] * n;
                        crate::pixel::with_data!(&*t.out, v => (y..y + fh)
                            .any(|r| v[band + r * w + x..][..fw].iter().any(|v| is_nodata(crate::pixel::Pixel::to_f64(*v), nd))))
                    })
            }
            None => false,
        };
        let sink = storage.sink(holds_nodata);
        warp(c, &sink, chunk_rows(&mut staged, staged_density.as_deref_mut(), None, c.dw, &Chunk { dx: 0, dy: 0, ..*c }))?;
        sink.finish();
        for (d, part) in staged.iter().enumerate() {
            let db = t.data_dst[d];
            crate::pixel::with_data!(&mut *t.out, v => {
                let dst = &mut v[db * n + rows.start * w..db * n + rows.end * w];
                for_each_chunk_row(dst, w, par_copy, |r, o| {
                    for (o, x) in o[c.dx..c.dx + c.dw].iter_mut().zip(&part[r * c.dw..(r + 1) * c.dw]) {
                        *o = warp_round(*x, t.out_type) as _;
                    }
                });
            });
        }
        if let (Some(da), Some(dd)) = (t.dst_alpha, &staged_density) {
            crate::pixel::with_data!(&mut *t.out, v => {
                let dst = &mut v[da * n + rows.start * w..da * n + rows.end * w];
                if let Some(init) = &initial_density {
                    for_each_chunk_row(dst, w, par_copy, |r, o| {
                        let base = r * c.dw;
                        for ((o, &d), &init_d) in
                            o[c.dx..c.dx + c.dw].iter_mut().zip(&dd[base..base + c.dw]).zip(&init[base..base + c.dw])
                        {
                            if d != init_d {
                                *o = dst_density_to_alpha(d, t.out_type, t.dst_alpha_bits) as _;
                            }
                        }
                    });
                } else {
                    for_each_chunk_row(dst, w, par_copy, |r, o| {
                        for (o, &d) in o[c.dx..c.dx + c.dw].iter_mut().zip(&dd[r * c.dw..(r + 1) * c.dw]) {
                            *o = dst_density_to_alpha(d, t.out_type, t.dst_alpha_bits) as _;
                        }
                    });
                }
            });
        }
    }
    Ok(())
}

/// What decides how a source's warped values are stored, chunk by chunk (see [`Storage::sink`]).
struct Storage {
    /// The type GDAL's kernels compute and store in ([`working_type`]).
    work_type: DataType,
    out_type: DataType,
    /// The output nodata value of each band.
    dst_nodata: Vec<Option<f64>>,
    resampling: Resampling,
    bands: usize,
    /// Whether the source is masked (nodata values, a cutline).
    src_masked: bool,
    /// Whether warped values are moved off the nodata values whatever the kernel: set for a
    /// serialized warped VRT's working warp, `None` otherwise (GDAL's kernel choice decides).
    avoid_nodata: Option<bool>,
    /// See [`Sink::avoid_all_nodata`].
    avoid_all_nodata: bool,
}

impl Storage {
    /// The sink of one kernel run (a chunk), whose part of the output starts with a nodata pixel
    /// or not (`holds_nodata`, see [`runs_without_masks`]).
    fn sink(&self, holds_nodata: bool) -> Sink {
        let dst_nodata = self.first_nodata();
        let no_masks = runs_without_masks(self.work_type, self.resampling, dst_nodata, self.bands, holds_nodata, self.src_masked);
        Sink {
            work_type: self.work_type,
            out_type: self.out_type,
            dst_nodata: self.dst_nodata.clone(),
            avoid_nodata: self.avoid_nodata.unwrap_or(dst_nodata.is_some() && !no_masks),
            keeps_source_values: self.work_type == self.out_type && !matches!(self.out_type, DataType::I64 | DataType::U64),
            avoid_all_nodata: self.avoid_all_nodata,
            bands: self.bands,
            nudged: AtomicBool::new(false),
            moved_all: AtomicBool::new(false),
        }
    }

    /// The first band's output nodata value, which GDAL's output validity mask is made from.
    fn first_nodata(&self) -> Option<f64> {
        self.dst_nodata.first().copied().flatten()
    }
}

/// How the warped values of one kernel run (a chunk, or a region) are stored: in the working type,
/// moved off the nodata value there, then converted to the output type.
struct Sink {
    work_type: DataType,
    out_type: DataType,
    /// The output nodata value of each band (see [`Sink::nodata`]).
    dst_nodata: Vec<Option<f64>>,
    /// Whether warped values equal to their band's nodata value are moved off it (see
    /// [`off_nodata`]): in every kernel but those without masks ([`runs_without_masks`]).
    avoid_nodata: bool,
    /// Whether a pixel whose every band holds its nodata value is moved off them (a serialized
    /// warped VRT with a unified output mask, see [`Sink::avoid_all`]).
    avoid_all_nodata: bool,
    /// Whether a source value can be stored as it is: the working type is the output type and
    /// holds every source value (the union of their types, [`working_type`]; a [`RegionWarp`],
    /// whose working type is its output type, also needs source data of that type). Then
    /// [`Sink::value`] keeps a source value unless it is moved off a nodata value: rounding to the
    /// working type and converting it to the output type change nothing. Not for 64-bit integers,
    /// whose odd values from 2^52 [`warp_round`] moves to the even value above, as gdalwarp 3.8.4
    /// does.
    keeps_source_values: bool,
    /// Whether a warped value was moved off a nodata value (see [`Sink::finish`]).
    nudged: AtomicBool,
    /// The number of bands, whose values a multi-band warning names (see [`Sink::finish`]).
    bands: usize,
    /// Whether a pixel was moved off its bands' nodata values (see [`Sink::finish`]).
    moved_all: AtomicBool,
}

/// Output sample type written directly by a warp row kernel: either the output's own pixel type
/// (avoiding `f64` staging and a second conversion pass) or `f64` when staging across differing
/// source and output types.
trait WarpOut: crate::pixel::Pixel {
    const DATA_TYPE: DataType;

    /// Rounds and clamps `v` as `warp_round(v, Self::DATA_TYPE) as Self` when `work_type` and
    /// `out_type` are `Self::DATA_TYPE` and nodata avoidance is off.
    fn warp_round_from(v: f64) -> Self;

    /// Converts a value already rounded by [`Sink::value`] to `Self`.
    fn from_sink(v: f64) -> Self;

    /// Moves a stored value equal to the output nodata off it (see [`off_nodata`]).
    fn off_nodata_val(self, out_type: DataType) -> Self;
}

impl WarpOut for u8 {
    const DATA_TYPE: DataType = DataType::U8;
    #[inline(always)]
    fn warp_round_from(v: f64) -> Self {
        // Delegates to `ops::warp_round_unsigned` (same logic as `warp_round`) without the
        // `i64 -> f64 -> u8` round-trip.
        super::warp_round_unsigned(v, 255.0) as u8
    }
    #[inline(always)]
    fn from_sink(v: f64) -> Self {
        v as u8
    }
    #[inline(always)]
    fn off_nodata_val(self, _: DataType) -> Self {
        if self == 0 { 1 } else { self - 1 }
    }
}

impl WarpOut for u16 {
    const DATA_TYPE: DataType = DataType::U16;
    #[inline(always)]
    fn warp_round_from(v: f64) -> Self {
        super::warp_round_unsigned(v, 65535.0) as u16
    }
    #[inline(always)]
    fn from_sink(v: f64) -> Self {
        v as u16
    }
    #[inline(always)]
    fn off_nodata_val(self, _: DataType) -> Self {
        if self == 0 { 1 } else { self - 1 }
    }
}

impl WarpOut for u32 {
    const DATA_TYPE: DataType = DataType::U32;
    #[inline(always)]
    fn warp_round_from(v: f64) -> Self {
        super::warp_round_unsigned(v, 4294967295.0) as u32
    }
    #[inline(always)]
    fn from_sink(v: f64) -> Self {
        v as u32
    }
    #[inline(always)]
    fn off_nodata_val(self, _: DataType) -> Self {
        if self == 0 { 1 } else { self - 1 }
    }
}

macro_rules! signed_int_warp_out {
    ($($t:ty => $dt:ident),*) => {$(
        impl WarpOut for $t {
            const DATA_TYPE: DataType = DataType::$dt;
            #[inline(always)]
            fn warp_round_from(v: f64) -> Self {
                super::warp_round_signed(v, Self::MIN as f64, Self::MAX as f64) as Self
            }
            #[inline(always)]
            fn from_sink(v: f64) -> Self {
                v as Self
            }
            #[inline(always)]
            fn off_nodata_val(self, _: DataType) -> Self {
                if self == Self::MIN { Self::MIN + 1 } else { self - 1 }
            }
        }
    )*};
}
signed_int_warp_out!(i8 => I8, i16 => I16, i32 => I32);

impl WarpOut for u64 {
    const DATA_TYPE: DataType = DataType::U64;
    #[inline(always)]
    fn warp_round_from(v: f64) -> Self {
        warp_round(v, DataType::U64) as u64
    }
    #[inline(always)]
    fn from_sink(v: f64) -> Self {
        v as u64
    }
    #[inline(always)]
    fn off_nodata_val(self, out_type: DataType) -> Self {
        off_nodata(self as f64, out_type) as u64
    }
}

impl WarpOut for i64 {
    const DATA_TYPE: DataType = DataType::I64;
    #[inline(always)]
    fn warp_round_from(v: f64) -> Self {
        warp_round(v, DataType::I64) as i64
    }
    #[inline(always)]
    fn from_sink(v: f64) -> Self {
        v as i64
    }
    #[inline(always)]
    fn off_nodata_val(self, out_type: DataType) -> Self {
        off_nodata(self as f64, out_type) as i64
    }
}

impl WarpOut for f32 {
    const DATA_TYPE: DataType = DataType::F32;
    #[inline(always)]
    fn warp_round_from(v: f64) -> Self {
        v as f32
    }
    #[inline(always)]
    fn from_sink(v: f64) -> Self {
        v as f32
    }
    #[inline(always)]
    fn off_nodata_val(self, out_type: DataType) -> Self {
        off_nodata(self as f64, out_type) as f32
    }
}

impl WarpOut for f64 {
    const DATA_TYPE: DataType = DataType::F64;
    #[inline(always)]
    fn warp_round_from(v: f64) -> Self {
        v
    }
    #[inline(always)]
    fn from_sink(v: f64) -> Self {
        v
    }
    #[inline(always)]
    fn off_nodata_val(self, out_type: DataType) -> Self {
        off_nodata(self, out_type)
    }
}

/// One output row of a chunk: the chunk's part of the row in each data band, plus optional
/// destination alpha density and written-pixel mask.
struct RowOut<'a, O = f64> {
    bands: Vec<&'a mut [O]>,
    dst_density: Option<&'a mut [f32]>,
    written: Option<&'a mut [bool]>,
}

/// Splits the part of the output a chunk covers into rows, each with its slice of every data band,
/// optional destination alpha density, and optional written-pixel mask.
fn chunk_rows<'a, O>(
    out: &'a mut [Vec<O>],
    dst_density: Option<&'a mut [f32]>,
    written: Option<&'a mut [bool]>,
    width: usize,
    c: &Chunk,
) -> Vec<RowOut<'a, O>> {
    let mut rows: Vec<RowOut<'a, O>> =
        (0..c.dh).map(|_| RowOut { bands: Vec::with_capacity(out.len()), dst_density: None, written: None }).collect();
    for band in out.iter_mut() {
        for (row, line) in rows.iter_mut().zip(band.chunks_mut(width).skip(c.dy)) {
            row.bands.push(&mut line[c.dx..c.dx + c.dw]);
        }
    }
    if let Some(dd) = dst_density {
        for (row, line) in rows.iter_mut().zip(dd.chunks_mut(width).skip(c.dy)) {
            row.dst_density = Some(&mut line[c.dx..c.dx + c.dw]);
        }
    }
    if let Some(w) = written {
        for (row, line) in rows.iter_mut().zip(w.chunks_mut(width).skip(c.dy)) {
            row.written = Some(&mut line[c.dx..c.dx + c.dw]);
        }
    }
    rows
}

/// Splits a flat band-sequential buffer (`bands * width * height` values) and its written-pixel
/// mask (`width * height` values) into rows for direct typed output without `f64` staging.
fn flat_chunk_rows<'a, O>(out: &'a mut [O], written: &'a mut [bool], width: usize, height: usize, bands: usize) -> Vec<RowOut<'a, O>> {
    let n = width * height;
    let mut rows: Vec<RowOut<'a, O>> =
        (0..height).map(|_| RowOut { bands: Vec::with_capacity(bands), dst_density: None, written: None }).collect();
    for band in out.chunks_mut(n) {
        for (row, line) in rows.iter_mut().zip(band.chunks_mut(width)) {
            row.bands.push(line);
        }
    }
    for (row, line) in rows.iter_mut().zip(written.chunks_mut(width)) {
        row.written = Some(line);
    }
    rows
}

/// Splits the chunk rectangle `(c.dx..c.dx + c.dw, c.dy..c.dy + c.dh)` of a flat band-sequential
/// target buffer (`bands * n` values, stride `width`) into rows for direct typed output.
fn target_chunk_rows<'a, O>(out: &'a mut [O], width: usize, n: usize, bands: usize, c: &Chunk) -> Vec<RowOut<'a, O>> {
    let mut rows: Vec<RowOut<'a, O>> =
        (0..c.dh).map(|_| RowOut { bands: Vec::with_capacity(bands), dst_density: None, written: None }).collect();
    for band in out.chunks_mut(n).take(bands) {
        for (row, line) in rows.iter_mut().zip(band.chunks_mut(width).skip(c.dy)) {
            row.bands.push(&mut line[c.dx..c.dx + c.dw]);
        }
    }
    rows
}

impl Sink {
    /// The output nodata value of band `band` (from 0), the last band's beyond them.
    fn nodata(&self, band: usize) -> Option<f64> {
        self.dst_nodata.get(band).or(self.dst_nodata.last()).copied().flatten()
    }

    /// Whether warped values can be rounded straight into `O` without nodata avoidance or type
    /// conversion.
    #[inline(always)]
    fn direct_out<O: WarpOut>(&self) -> bool {
        !self.avoid_nodata && self.work_type == O::DATA_TYPE && self.out_type == O::DATA_TYPE
    }

    /// Stores a warped value `v` of band `band` as `O`, skipping `f64` round-trips when writing
    /// directly to the output type without nodata avoidance.
    #[inline(always)]
    fn store<O: WarpOut>(&self, v: f64, band: usize) -> O {
        if self.direct_out::<O>() {
            return O::warp_round_from(v);
        }
        // The same without a nodata value to move off: only a value equal to it takes the rest.
        if self.keeps_source_values && self.out_type == O::DATA_TYPE {
            let rounded = O::warp_round_from(v);
            if self.nodata(band) != Some(rounded.to_f64()) {
                return rounded;
            }
        }
        O::from_sink(self.value(v, band))
    }

    /// The value to store for a warped value `v` of band `band` (from 0): as GDAL's kernel stores
    /// it in its working-type buffer (rounded to that type, moved off the band's nodata value
    /// there), then as `GDALCopyWords` converts the buffer to the output type ([`copy_word`]),
    /// which may bring it back onto the nodata value (Float64 9999.000000000002 is Float32 9999).
    fn value(&self, v: f64, band: usize) -> f64 {
        let mut v = warp_round(v, self.work_type);
        if self.avoid_nodata
            && let Some(nd) = self.nodata(band)
            && v == nd
        {
            // Read first: once set, the rows warped in parallel only read the flag (a store from
            // each would bounce its cache line between them).
            if !self.nudged.load(Ordering::Relaxed) {
                self.nudged.store(true, Ordering::Relaxed);
            }
            v = off_nodata(v, self.work_type);
        }
        copy_word(v, self.work_type, self.out_type)
    }

    /// With a unified output mask over several bands ([`Sink::avoid_all_nodata`]), moves the
    /// stored values of pixel `index` off their bands' nodata values when every band holds its own.
    fn avoid_all<O: WarpOut>(&self, out: &mut [&mut [O]], index: usize) {
        if self.avoid_all_nodata && out.iter().enumerate().all(|(b, v)| self.nodata(b).is_some_and(|nd| v[index].to_f64() == nd)) {
            if !self.moved_all.load(Ordering::Relaxed) {
                self.moved_all.store(true, Ordering::Relaxed);
            }
            for band in out {
                band[index] = band[index].off_nodata_val(self.out_type);
            }
        }
    }

    /// Ends the kernel run: when it moved values off the output nodata, records GDAL's warning,
    /// which `AvoidNoData()` gives once per kernel (`bWarnedAboutDstNoDataReplacement`), so once
    /// per chunk of a warp or region of a warped VRT (see [`record_nodata_warnings`]).
    fn finish(&self) {
        if self.nudged.swap(false, Ordering::Relaxed)
            && let Some(nd) = self.dst_nodata.iter().flatten().next().copied()
        {
            nodata_warning(&printf_g(nd), &printf_g(off_nodata(nd, self.work_type)));
        }
        // `GWKAvoidNoDataMultiBand()` names every band's value, comma-separated.
        if self.moved_all.swap(false, Ordering::Relaxed) {
            let values: Vec<f64> = (0..self.bands).filter_map(|b| self.nodata(b)).collect();
            let join = |f: &dyn Fn(f64) -> f64| values.iter().map(|v| printf_g(f(*v))).collect::<Vec<_>>().join(",");
            nodata_warning(&join(&|v| v), &join(&|v| off_nodata(v, self.work_type)));
        }
    }
}

/// Where `AvoidNoData()` moves a value equal to the output nodata: an integer by one toward the
/// type's lowest value (up from the lowest), a float to the next value toward its largest (down
/// from the largest).
fn off_nodata(v: f64, out_type: DataType) -> f64 {
    if super::is_integer(out_type) {
        let (lo, _) = super::type_range(out_type);
        if v == lo { lo + 1.0 } else { v - 1.0 }
    } else if out_type == DataType::F32 {
        let f = v as f32;
        (if f == f32::MAX { f32::from_bits(f.to_bits() - 1) } else { next_up_f32(f) }) as f64
    } else if v == f64::MAX {
        f64::from_bits(v.to_bits() - 1)
    } else {
        next_up_f64(v)
    }
}

/// Whether the nodata warnings are recorded (see [`record_nodata_warnings`]).
static NODATA_WARNINGS_ON: AtomicBool = AtomicBool::new(false);
/// The nodata warnings recorded and not taken yet, at most [`NODATA_WARNINGS_MAX`].
static NODATA_WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
const NODATA_WARNINGS_MAX: usize = 1000;

/// [`NODATA_WARNINGS`], also after a panic elsewhere poisoned its lock; held across a fork as the
/// other process-wide locks are (see [`hold_for_fork`]).
fn nodata_warnings() -> std::sync::MutexGuard<'static, Vec<String>> {
    crate::par::fork_safe();
    NODATA_WARNINGS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Holds the nodata warnings' lock across a fork, for [`crate::par`]: the forking thread takes it
/// before the process is copied and lets it go after, so that the child never starts with it held
/// by a thread it does not have (a warp's kernel run on another thread recording a warning).
#[cfg(all(unix, not(target_family = "wasm")))]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    held.push(Box::new(nodata_warnings()));
}

/// Starts (`true`) or stops recording, for a binding to pass on as GDAL's warnings are passed on
/// (rasterio logs them), the warning GDAL's warper gives when it moves warped values off the output
/// nodata value: `CPLError(CE_Warning, CPLE_AppDefined, "Value %g in the source dataset has been
/// changed to %g in the destination dataset to avoid being treated as NoData. To avoid this,
/// select a different NoData value for the destination dataset.")`, once per kernel run (a chunk
/// of a warp, a region of a warped VRT) that moved one. Stopping drops those not taken.
pub fn record_nodata_warnings(on: bool) {
    NODATA_WARNINGS_ON.store(on, Ordering::Relaxed);
    if !on {
        nodata_warnings().clear();
    }
}

/// The nodata warnings recorded since the last call, oldest first; none unless recording.
pub fn take_nodata_warnings() -> Vec<String> {
    if !NODATA_WARNINGS_ON.load(Ordering::Relaxed) {
        return Vec::new();
    }
    std::mem::take(&mut *nodata_warnings())
}

/// Records GDAL's warning for a kernel run that moved values equal to `nodata` to `moved`.
fn nodata_warning(nodata: &str, moved: &str) {
    if !NODATA_WARNINGS_ON.load(Ordering::Relaxed) {
        return;
    }
    let message = format!(
        "Value {} in the source dataset has been changed to {} in the destination dataset to avoid being treated as NoData. To avoid \
         this, select a different NoData value for the destination dataset.",
        nodata, moved
    );
    let mut recorded = nodata_warnings();
    if recorded.len() < NODATA_WARNINGS_MAX {
        recorded.push(message);
    }
}

/// `v` as C's `printf("%g")` writes it: 6 significant digits without trailing zeros, in
/// exponent form (`1e+20`, `1.5e-05`) when the exponent is below -4 or at least 6.
fn printf_g(v: f64) -> String {
    if v.is_nan() {
        return if v.is_sign_negative() { "-nan" } else { "nan" }.into();
    }
    if v.is_infinite() {
        return if v < 0.0 { "-inf" } else { "inf" }.into();
    }
    // The exponent after rounding to 6 significant digits decides the form (C11 7.21.6.1).
    let e = format!("{v:.5e}");
    let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() };
    if (-4..6).contains(&exp) {
        trim(&format!("{v:.*}", (5 - exp) as usize))
    } else {
        format!("{}e{}{:02}", trim(mantissa), if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

fn next_up_f32(f: f32) -> f32 {
    if f == 0.0 {
        return f32::from_bits(1);
    }
    let b = f.to_bits();
    f32::from_bits(if f > 0.0 { b + 1 } else { b - 1 })
}

fn next_up_f64(f: f64) -> f64 {
    if f == 0.0 {
        return f64::from_bits(1);
    }
    let b = f.to_bits();
    f64::from_bits(if f > 0.0 { b + 1 } else { b - 1 })
}

impl WarpContext<'_> {
    /// Whether this warp copies whole source pixels as nearest neighbour, as GDAL 3.12's
    /// `GDALWarpOperation::WarpRegionToBuffer()` does when
    /// `GDALTransformIsTranslationOnPixelBoundaries()` is true. A `sum` warp whose source is an
    /// overview (`sum_scale != 1.0`) keeps its polygon path so each pixel is scaled by `sum_scale`.
    #[inline(always)]
    fn copies_pixels(&self) -> bool {
        self.translation && !(self.resampling == Resampling::Sum && self.sum_scale != 1.0)
    }

    fn working_memory(&self, sw: usize, sh: usize, dw: usize, dh: usize) -> f64 {
        let mut src_bits = self.out_bits * self.bands;
        if self.resampling == Resampling::Sum {
            src_bits = src_bits.max(self.source_bits);
        }
        if self.cutline {
            src_bits += 32;
        }
        if self.src_has_nodata {
            src_bits += self.bands;
        }
        if self.src_has_alpha {
            src_bits += 32;
        }
        let mut dst_bits = self.out_bits * self.bands;
        if self.dst_has_nodata {
            dst_bits += self.bands;
        }
        if self.dst_has_alpha {
            dst_bits += 32;
        }
        (src_bits as f64 * sw as f64 * sh as f64 + dst_bits as f64 * dw as f64 * dh as f64) / 8.0
    }

    /// Whether a source in memory is given whole to each chunk: with stable sampling, whose kernels
    /// are bounded by the source's edges alone, but for `sum` and the area methods on longitudes,
    /// whose footprints the chunks' windows are estimated from.
    fn takes_whole_source(&self) -> bool {
        self.grid_invariant && self.resampling != Resampling::Sum && !self.uses_angular_area()
    }

    /// GDAL's `CollectChunkListInternal()`: splits the output in halves until a chunk's working
    /// memory fits.
    fn collect_chunks(&self, dx: usize, dy: usize, dw: usize, dh: usize, out: &mut Vec<Chunk>) {
        let estimated = self.estimate_source_window(dx, dy, dw, dh);
        let (mut sx, mut sy, mut sw, mut sh, fill, mut raw_w, mut raw_h) = estimated.unwrap_or((0, 0, 0, 0, 0.0, 0.0, 0.0));
        let split = |out: &mut Vec<Chunk>| {
            if dw > dh {
                let c1 = dw / 2;
                self.collect_chunks(dx, dy, c1, dh, out);
                self.collect_chunks(dx + c1, dy, dw - c1, dh, out);
            } else {
                let c1 = dh / 2;
                self.collect_chunks(dx, dy, dw, c1, out);
                self.collect_chunks(dx, dy + c1, dw, dh - c1, out);
            }
        };
        let mem = self.working_memory(sw, sh, dw, dh);
        if (mem > self.memory_limit && (dw > 2 || dh > 2)) || (fill > 0.0 && fill < 0.5 && (dw > 100 || dh > 100)) {
            split(out);
            return;
        }
        let stable_window = self.takes_whole_source();
        if stable_window && self.resident {
            // The whole source is in memory and stable kernels are clipped only at its edges: its
            // whole extent bounds every kernel, as `source_window` would find pixel by pixel, and
            // a pixel that maps outside it is skipped as there. The values are the same.
            let (w, h) = (self.src_w as f64, self.src_h as f64);
            out.push(Chunk { dx, dy, dw, dh, sx: 0, sy: 0, sw: self.src_w, sh: self.src_h, raw_w: w, raw_h: h, frame: None });
            return;
        }
        // Polygon kernels already bound every footprint in the estimate under both policies.
        let win = match estimated {
            // GDAL's estimate from the chunk's edges, padded: the warp checks it holds every tap
            // (see `guessed`), so the source window is not bounded pixel by pixel up front.
            Some((x, y, w, h, fill, rw, rh)) if stable_window && self.guessed && w > 0 && h > 0 => {
                let (x0, y0) = (x.saturating_sub(GUESS_PAD), y.saturating_sub(GUESS_PAD));
                let (x1, y1) = ((x + w + GUESS_PAD).min(self.src_w), (y + h + GUESS_PAD).min(self.src_h));
                // Tests shrink the guess to make chunks miss taps and warp again.
                #[cfg(test)]
                let (x0, y0, x1, y1) = {
                    let shrink = GUESS_SHRINK.with(std::cell::Cell::get);
                    ((x0 + shrink).min(x1), (y0 + shrink).min(y1), x1.saturating_sub(shrink).max(x0), y1.saturating_sub(shrink).max(y0))
                };
                (x1 > x0 && y1 > y0).then(|| (x0, y0, x1 - x0, y1 - y0, fill, rw, rh)).or_else(|| self.source_window(dx, dy, dw, dh))
            }
            _ if stable_window => self.source_window(dx, dy, dw, dh),
            _ => estimated,
        };
        if let Some((x, y, w, h, _, rw, rh)) = win {
            (sx, sy, sw, sh, raw_w, raw_h) = (x, y, w, h, rw, rh);
        }
        if self.working_memory(sw, sh, dw, dh) > self.memory_limit && (dw > 2 || dh > 2) {
            split(out);
            return;
        }
        if win.is_some() && sw > 0 && sh > 0 {
            out.push(Chunk { dx, dy, dw, dh, sx, sy, sw, sh, raw_w, raw_h, frame: None });
        }
    }

    /// After a chunk is warped from a guessed window (see `guessed`): `None` when the window held
    /// every tap, else the chunk with its exact window, bounded pixel by pixel, to warp again.
    fn exact_chunk(&self, c: &Chunk) -> Option<Chunk> {
        if !self.missed.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        // An exact window holds every tap: warped from it, the chunk is not checked again.
        let (sx, sy, sw, sh, _, raw_w, raw_h) = self.source_window(c.dx, c.dy, c.dw, c.dh)?;
        let exact = Chunk { sx, sy, sw, sh, raw_w, raw_h, ..*c };
        #[cfg(test)]
        GUESS_RETRIES.with(|n| n.set(n.get() + 1));
        ((sx, sy, sw, sh) != (c.sx, c.sy, c.sw, c.sh) && sw > 0 && sh > 0).then_some(exact)
    }

    /// The source pixels `(x0, y0, x1, y1)` (end exclusive, not clipped to the source) that a
    /// stable point kernel reads around source point `(x, y)`: `scale` is the pixel's kernel
    /// scales, `None` for nearest. [`Self::source_window`] bounds a chunk's window with it, and
    /// a guessed window is checked against it (see `guessed`).
    #[inline(always)]
    fn tap_box(&self, x: f64, y: f64, scale: Option<(f64, f64)>) -> (f64, f64, f64, f64) {
        let Some((sx, sy)) = scale else {
            // Sampling validates the unrounded centre, then selects its epsilon-rounded tap.
            // Keep both when they straddle an integer.
            return (x.floor(), y.floor(), (x + 1e-10).floor() + 1.0, (y + 1e-10).floor() + 1.0);
        };
        let four = matches!(self.resampling, Resampling::Bilinear | Resampling::Cubic) && self.is_four_tap(sx, sy);
        let (x, y) = ((x - 0.5).floor(), (y - 0.5).floor());
        if four {
            let before = if self.resampling == Resampling::Cubic { 1.0 } else { 0.0 };
            (x - before, y - before, x + before + 2.0, y + before + 2.0)
        } else {
            let radius = self.resampling.radius() as f64;
            let xr = (radius / sx.min(1.0)).ceil();
            let yr = (radius / sy.min(1.0)).ceil();
            let ix = general_init_offset(self.resampling, xr as i64, sx) as f64;
            let iy = general_init_offset(self.resampling, yr as i64, sy) as f64;
            (x + ix, y + iy, x + xr + 1.0, y + yr + 1.0)
        }
    }

    /// Sets `missed` when the kernel at source point `(x, y)` reads source pixels outside chunk
    /// `c`'s guessed window. Out of line, to keep the sampling loops tight.
    #[cold]
    #[inline(never)]
    fn check_taps(&self, c: &Chunk, (x, y): (f64, f64), scale: Option<(f64, f64)>) {
        let (x0, y0, x1, y1) = self.tap_box(x, y, scale);
        let (x0, y0, x1, y1) = (x0.max(0.0), y0.max(0.0), x1.min(self.src_w as f64), y1.min(self.src_h as f64));
        let (left, top) = (c.sx as f64, c.sy as f64);
        if x0 < x1 && y0 < y1 && (x0 < left || y0 < top || x1 > left + c.sw as f64 || y1 > top + c.sh as f64) {
            self.missed.store(true, Ordering::Relaxed);
        }
    }

    /// Whether bilinear and cubic use their fixed four-tap kernels at scales `(xscale, yscale)`.
    #[inline(always)]
    fn is_four_tap(&self, xscale: f64, yscale: f64) -> bool {
        match self.kernel_version {
            KernelVersion::Gdal312 => xscale >= 0.95 && yscale >= 0.95,
            KernelVersion::Gdal313 => xscale > 0.5 && yscale > 0.5,
        }
    }

    /// [`Self::source_point`]'s longitude rules, the same for every point of a warp: computed
    /// once per row, not per pixel.
    fn source_wrap(&self) -> SourceWrap {
        SourceWrap {
            global: self.global_longitude_turn().is_some(),
            regional_turn: self.longitude_turn().filter(|turn| self.src_w as f64 <= *turn),
        }
    }

    /// Retry/edge rules follow GDAL 3.13.3 `GWKCheckAndComputeSrcOffsets()`.
    /// The sample point is validated against the source, not a requested crop. Near-edge
    /// approximations use the same exact retry in a full warp and in a narrow window.
    #[inline(always)]
    fn source_point(
        &self,
        wrap: SourceWrap,
        point: Option<(f64, f64)>,
        dx: f64,
        dy: f64,
        bounds: (usize, usize, usize, usize),
    ) -> Option<(f64, f64)> {
        let (mut x, mut y) = point?;
        let (sx, sy, w, h) = (bounds.0 as f64, bounds.1 as f64, bounds.2 as f64, bounds.3 as f64);
        for attempt in 0..2 {
            if attempt == 1 {
                (x, y) = self.t.point(true, dx, dy)?;
            }
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            if wrap.global {
                x = x.rem_euclid(self.src_w as f64);
                if x + 1e-10 > self.src_w as f64 {
                    x = 0.0;
                }
            } else if (x < 0.0 || x >= self.src_w as f64)
                && let Some(turn) = wrap.regional_turn
            {
                // A regional source is not periodic in its stored width. Move only by
                // the actual angular turn, and only when that reaches a stored column.
                let shifted = x.rem_euclid(turn);
                if shifted < self.src_w as f64 {
                    x = shifted;
                }
            }
            if x < sx {
                if attempt == 0 && x > sx - 1.0 {
                    continue;
                }
                return None;
            }
            if y < sy {
                if attempt == 0 && y > sy - 1.0 {
                    continue;
                }
                return None;
            }
            if x + 1e-10 > sx + w {
                if attempt == 0 && x < sx + w + 1.0 {
                    continue;
                }
                return None;
            }
            if y + 1e-10 > sy + h {
                if attempt == 0 && y < sy + h + 1.0 {
                    continue;
                }
                return None;
            }
            return Some((x, y));
        }
        None
    }

    /// Geographic area kernels use local polygons under either grid policy.
    fn uses_angular_area(&self) -> bool {
        self.resampling.is_area_based() && self.resampling != Resampling::Sum && self.longitude_turn().is_some() && self.t.ct.is_some()
    }

    /// The tap bounds of a region's point kernels in an affine warp, from its four corner pixels,
    /// when their centres map inside the source; else None. The source points of the region's
    /// pixel centres are then an affine image of the region inside the (convex) source, all
    /// accepted as the corners are, and each bound of [`Self::tap_box`], which grows with the
    /// point, is a corner's: the bounds [`Self::source_window`] finds pixel by pixel.
    fn affine_corner_taps(&self, dx: usize, dy: usize, dw: usize, dh: usize, nearest: bool) -> Option<(f64, f64, f64, f64)> {
        if self.t.ct.is_some() || self.t.src_gcp.is_some() {
            return None;
        }
        let (left, right) = (dx as f64 + 0.5, (dx + dw - 1) as f64 + 0.5);
        let (top, bottom) = (dy as f64 + 0.5, (dy + dh - 1) as f64 + 0.5);
        let (mut xs, mut ys, mut ok) = ([left, right, left, right], [top, top, bottom, bottom], [false; 4]);
        self.t.transform(true, &mut xs, &mut ys, &mut ok);
        let (w, h) = (self.src_w as f64, self.src_h as f64);
        // `source_point`'s test, which rejects NaN too.
        if !(0..4).all(|k| ok[k] && xs[k] >= 0.0 && ys[k] >= 0.0 && xs[k] + 1e-10 <= w && ys[k] + 1e-10 <= h) {
            return None;
        }
        // An affine warp's pixels all have the same kernel scales.
        let scale = (!nearest).then(|| self.pixel_scales_row(dx, dy, 1)[0]);
        Some(
            (0..4)
                .map(|k| self.tap_box(xs[k], ys[k], scale))
                .fold((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), |a, b| {
                    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
                }),
        )
    }

    /// Bounds the actual point kernels or area footprints. Geometry buffers are one row wide;
    /// no source pixels are read while planning. `sum` retains its exact polygon planner.
    /// Scales are recomputed after the source read rather than retaining a chunk-sized matrix.
    fn source_window(&self, dx: usize, dy: usize, dw: usize, dh: usize) -> Option<SourceWindow> {
        #[cfg(test)]
        WINDOW_COMPUTATIONS.with(|n| n.set(n.get() + 1));
        if (dw == 0 || dh == 0) && self.grid_invariant && self.resampling != Resampling::Sum {
            return None;
        }
        if self.uses_angular_area() && dw > 0 && dh > 0 {
            return self.angular_area_source_window(dx, dy, dw, dh);
        }
        if !self.grid_invariant || self.resampling == Resampling::Sum {
            return self.estimate_source_window(dx, dy, dw, dh);
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        let mut transformed = false;
        let area = self.resampling.is_area_based() && !self.copies_pixels();
        let nearest = self.resampling == Resampling::Nearest || self.copies_pixels() || self.src_w == 1 || self.src_h == 1;
        let wrap = self.source_wrap();
        let corners =
            (!area && !wrap.global && wrap.regional_turn.is_none()).then(|| self.affine_corner_taps(dx, dy, dw, dh, nearest)).flatten();
        if let Some(bounds) = corners {
            (x0, y0, x1, y1) = bounds;
            transformed = true;
        }
        let rows = if corners.is_some() { 0..0 } else { dy..dy + dh };
        let mut xs = vec![0.0; dw];
        let mut ys = vec![0.0; dw];
        let mut ok = vec![false; dw];
        let mut bx = vec![0.0; if area { dw } else { 0 }];
        let mut by = bx.clone();
        let mut bok = vec![false; bx.len()];
        for row in rows {
            for i in 0..dw {
                xs[i] = (dx + i) as f64 + if area { 0.0 } else { 0.5 };
                ys[i] = row as f64 + if area { 0.0 } else { 0.5 };
                if area {
                    bx[i] = (dx + i + 1) as f64;
                    by[i] = (row + 1) as f64;
                }
            }
            ok.fill(false);
            self.transform_row(&mut xs, &mut ys, &mut ok);
            if area {
                bok.fill(false);
                self.transform_row(&mut bx, &mut by, &mut bok);
            }
            let scales = (!area && !nearest).then(|| self.pixel_scales_row(dx, row, dw));
            for i in 0..dw {
                transformed |= ok[i];
                let bounds = if area {
                    if !(ok[i] && bok[i] && [xs[i], ys[i], bx[i], by[i]].iter().all(|v| v.is_finite())) {
                        continue;
                    }
                    // Every part of the footprint the kernel takes ([`Self::footprint_moves`]).
                    let mut x = [xs[i], bx[i]];
                    let moves = self.footprint_moves(&mut x, ((dx + i) as f64 + 0.5, row as f64 + 0.5));
                    let (lo, hi) = (x[0].min(x[1]), x[0].max(x[1]));
                    let (left, right) =
                        moves.into_iter().flatten().fold((f64::INFINITY, f64::NEG_INFINITY), |(l, r), s| (l.min(lo + s), r.max(hi + s)));
                    (left.floor(), ys[i].min(by[i]).floor(), right.ceil() + 1.0, ys[i].max(by[i]).ceil() + 1.0)
                } else {
                    let point = ok[i].then_some((xs[i], ys[i]));
                    let Some((x, y)) =
                        self.source_point(wrap, point, (dx + i) as f64 + 0.5, row as f64 + 0.5, (0, 0, self.src_w, self.src_h))
                    else {
                        continue;
                    };
                    self.tap_box(x, y, (!nearest).then(|| scales.as_ref().unwrap()[i]))
                };
                x0 = x0.min(bounds.0);
                y0 = y0.min(bounds.1);
                x1 = x1.max(bounds.2);
                y1 = y1.max(bounds.3);
            }
        }
        if !transformed {
            return None;
        }
        if x0 >= x1 || y0 >= y1 {
            return Some((0, 0, 0, 0, 0.0, 0.0, 0.0));
        }
        let extra = self.source_extra.unwrap_or(0) as f64;
        let raw = ((x1 - x0).max(0.0), (y1 - y0).max(0.0));
        (x0, x1) = self.wrap_source_bounds(x0 - extra, x1 + extra);
        let sx = x0.clamp(0.0, self.src_w as f64) as usize;
        let sy = (y0 - extra).clamp(0.0, self.src_h as f64) as usize;
        let ex = x1.clamp(0.0, self.src_w as f64) as usize;
        let ey = (y1 + extra).clamp(0.0, self.src_h as f64) as usize;
        Some((sx, sy, ex.saturating_sub(sx), ey.saturating_sub(sy), 1.0, raw.0, raw.1))
    }

    /// A window holding every source pixel that a region's point kernels read, from the corners of
    /// every [`SAMPLED_ROWS`]th output row: [`Self::source_window`], which transforms every pixel,
    /// with a margin. `None`, for the caller to take that one, for a small or narrow region (a few
    /// corners in a row do not show where the pixels' centres lie), for the other kernels and
    /// georeferencings, where the corners do not follow a smooth transformation (around a pole,
    /// across a longitude cut, where points fail), and where no pixel seems to reach the source: an
    /// empty window is never warped, so nothing would check it.
    fn sampled_source_window(&self, dx: usize, dy: usize, dw: usize, dh: usize) -> Option<SourceWindow> {
        if !self.grid_invariant
            || self.resampling.is_area_based()
            || self.t.ct.is_none()
            || self.t.src_gcp.is_some()
            || dw < SAMPLED_ROWS
            || dh < 4 * SAMPLED_ROWS
        {
            return None;
        }
        // How far a sampled corner may lie from the line between its neighbours. Smooth rows stay
        // about a quarter of it from the lines between the sampled ones: twice it is ample room.
        let tolerance = 0.5 + 2.0 * self.approx.max_error;
        let pad = 2.0 * tolerance;
        let straight = |a: f64, b: f64, c: f64, at: f64| (a + (c - a) * at - b).abs() <= tolerance;
        let (w, h) = (self.src_w as f64, self.src_h as f64);
        let wrap = self.source_wrap();
        let turn = if wrap.global { Some(w) } else { wrap.regional_turn };
        let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        // The largest steps `(x, y, length)` from a corner to the next along a row and down a column.
        let (mut along, mut down) = ((0.0f64, 0.0f64, 0.0f64), (0.0f64, 0.0f64, 0.0f64));
        let grow = |m: &mut (f64, f64, f64), x: f64, y: f64| *m = (m.0.max(x.abs()), m.1.max(y.abs()), m.2.max(x.hypot(y)));
        let n = dh.div_ceil(SAMPLED_ROWS);
        let mut above: [Option<(usize, CornerRow)>; 2] = [None, None];
        for k in 0..=n {
            let y = dy + (k as u64 * dh as u64 / n as u64) as usize;
            let row = self.corner_row(dx, y, dw);
            if !row.ok.iter().all(|ok| *ok)
                || !(1..dw)
                    .all(|i| straight(row.x[i - 1], row.x[i], row.x[i + 1], 0.5) && straight(row.y[i - 1], row.y[i], row.y[i + 1], 0.5))
            {
                return None;
            }
            if let [Some((ya, a)), Some((yb, b))] = &above {
                let at = (yb - ya) as f64 / (y - ya) as f64;
                if !(0..=dw).all(|i| straight(a.x[i], b.x[i], row.x[i], at) && straight(a.y[i], b.y[i], row.y[i], at)) {
                    return None;
                }
            }
            for i in 0..dw {
                grow(&mut along, row.x[i + 1] - row.x[i], row.y[i + 1] - row.y[i]);
            }
            if let Some((yb, b)) = &above[1] {
                let rows = (y - yb) as f64;
                for i in 0..=dw {
                    grow(&mut down, (row.x[i] - b.x[i]) / rows, (row.y[i] - b.y[i]) / rows);
                }
                // The part inside the source of the pixels of each column between the two rows: a
                // pixel whose centre is outside reads nothing.
                for i in 0..dw {
                    let bounds = |v: &[f64], u: &[f64]| {
                        (v[i].min(v[i + 1]).min(u[i]).min(u[i + 1]) - pad, v[i].max(v[i + 1]).max(u[i]).max(u[i + 1]) + pad)
                    };
                    let ((left, right), (top, bottom)) = (bounds(&row.x, &b.x), bounds(&row.y, &b.y));
                    let (top, bottom) = (top.max(0.0), bottom.min(h));
                    if top > bottom {
                        continue;
                    }
                    // Its images, whole turns of longitude apart, that reach the source.
                    let (mut image, last) = turn.map_or((0.0, 0.0), |t| ((-right / t).ceil(), ((w - left) / t).floor()));
                    while image <= last {
                        let shift = image * turn.unwrap_or(0.0);
                        let (left, right) = ((left + shift).max(0.0), (right + shift).min(w));
                        if left <= right {
                            (x0, y0, x1, y1) = (x0.min(left), y0.min(top), x1.max(right), y1.max(bottom));
                        }
                        image += 1.0;
                    }
                }
            }
            above = [above[1].take(), Some((y, row))];
        }
        if x0 > x1 {
            return None;
        }
        // No pixel's footprint is wider, in the measure of either kernel version
        // ([`Self::footprint_scales`]): 0.2 covers its rounding and the steps between the rows.
        let side = (along.0 + down.0).max(along.1 + down.1).max(along.2).max(down.2) + 0.2;
        let reach = (self.resampling.radius() as f64 * side.max(1.0)).ceil() + 2.0 + self.source_extra.unwrap_or(0) as f64;
        let raw = (x1 - x0, y1 - y0);
        (x0, x1) = self.wrap_source_bounds(x0 - reach, x1 + reach);
        let sx = x0.floor().clamp(0.0, w) as usize;
        let sy = (y0 - reach).floor().clamp(0.0, h) as usize;
        let ex = x1.ceil().clamp(0.0, w) as usize;
        let ey = (y1 + reach).ceil().clamp(0.0, h) as usize;
        Some((sx, sy, ex.saturating_sub(sx), ey.saturating_sub(sy), 1.0, raw.0, raw.1))
    }

    /// Plan from the same angular polygons the sampler uses, retaining only two rows
    /// of corners and no source pixels. Both grid policies need all four corners.
    #[allow(clippy::type_complexity)]
    fn angular_area_source_window(
        &self,
        dx: usize,
        dy: usize,
        dw: usize,
        dh: usize,
    ) -> Option<(usize, usize, usize, usize, f64, f64, f64)> {
        let c = Chunk {
            dx,
            dy,
            dw,
            dh,
            sx: 0,
            sy: 0,
            sw: self.src_w,
            sh: self.src_h,
            raw_w: self.src_w as f64,
            raw_h: self.src_h as f64,
            frame: None,
        };
        let (mut left, mut top, mut right, mut bottom) = (self.src_w, self.src_h, 0, 0);
        let mut scratch = CornerBatch::default();
        let mut previous = self.sum_corners(&c, 0, &mut scratch);
        let mut transformed = previous.ok.iter().any(|ok| *ok);
        for row in 0..dh {
            let next = self.sum_corners(&c, row + 1, &mut scratch);
            transformed |= next.ok.iter().any(|ok| *ok);
            for i in 0..dw {
                let Some(footprint) = self.angular_area_footprint(&c, (&previous, &next), i, row) else { continue };
                for part in [Some(&footprint), footprint.next.as_deref()].into_iter().flatten() {
                    left = left.min(part.cols.0);
                    right = right.max(part.cols.1);
                    top = top.min(part.rows.0);
                    bottom = bottom.max(part.rows.1);
                }
            }
            previous = next;
        }
        if !transformed {
            return None;
        }
        if left >= right || top >= bottom {
            return Some((0, 0, 0, 0, 1.0, 0.0, 0.0));
        }
        let raw = ((right - left) as f64, (bottom - top) as f64);
        let extra = self.source_extra.unwrap_or(0);
        left = left.saturating_sub(extra);
        top = top.saturating_sub(extra);
        right = right.saturating_add(extra).min(self.src_w);
        bottom = bottom.saturating_add(extra).min(self.src_h);
        Some((left, top, right - left, bottom - top, 1.0, raw.0, raw.1))
    }

    /// Points on the north and the south pole of the source's CRS, each `[sx, sy, dx, dy]`: its
    /// source pixel and the output pixel it lands on (those that land). A longitude and latitude
    /// source's poles are sampled at 25 longitudes evenly spaced from the least to the greatest
    /// that its corners hold, so that they span its longitudes whichever way its geotransform
    /// turns them (along its rows when it is north up: at every 24th of its width); a projected
    /// source's, every 15° of longitude.
    fn poles(&self) -> &[Vec<[f64; 4]>; 2] {
        self.poles.get_or_init(|| {
            let t = self.t;
            let source: [Vec<(f64, f64)>; 2] = match t.src_poles() {
                SourcePoles::None => Default::default(),
                SourcePoles::Angular(latitude) => {
                    // The first corner (in this order) of least longitude and the first of
                    // greatest, between which the longitudes vary evenly.
                    let (w, h) = (self.src_w as f64, self.src_h as f64);
                    let corners =
                        [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)].map(|(c, r)| (c, r, t.src_to_geo(c, r).map_or(f64::NAN, |(x, _)| x)));
                    let least = corners.into_iter().reduce(|a, b| if b.2 < a.2 { b } else { a });
                    let greatest = corners.into_iter().reduce(|a, b| if b.2 > a.2 { b } else { a });
                    match (least, greatest) {
                        (Some((c0, r0, _)), Some((c1, r1, _))) => [1.0, -1.0].map(|sign| {
                            (0..=24)
                                .filter_map(|k| {
                                    let (c, r) = (c0 + k as f64 * (c1 - c0) / 24.0, r0 + k as f64 * (r1 - r0) / 24.0);
                                    let (longitude, _) = t.src_to_geo(c, r)?;
                                    t.geo_to_src(longitude, sign * latitude)
                                })
                                .collect()
                        }),
                        _ => Default::default(),
                    }
                }
                SourcePoles::Projected(points) => points.clone().map(|p| p.into_iter().filter_map(|(x, y)| t.geo_to_src(x, y)).collect()),
            };
            source.map(|pole| {
                pole.into_iter()
                    .filter(|(sx, sy)| sx.is_finite() && sy.is_finite())
                    .filter_map(|(sx, sy)| t.point(false, sx, sy).map(|(dx, dy)| [sx, sy, dx, dy]))
                    .filter(|p| p[2].is_finite() && p[3].is_finite())
                    .collect()
            })
        })
    }

    /// GDAL's `ComputeSourceWindow()`: the source window a destination window reads, with room for
    /// the kernel, and the fill ratio. In the chunk-dependent sampling, the window of a kernel
    /// other than `sum` also reaches the poles of the source's CRS that the points sampled along
    /// its edges cannot bound ([`WarpContext::poles`]).
    #[allow(clippy::type_complexity)]
    fn estimate_source_window(&self, dx: usize, dy: usize, dw: usize, dh: usize) -> Option<(usize, usize, usize, usize, f64, f64, f64)> {
        if self.uses_angular_area() && dw > 0 && dh > 0 {
            return self.angular_area_source_window(dx, dy, dw, dh);
        }
        let (dxf, dyf, dwf, dhf) = (dx as f64, dy as f64, dw as f64, dh as f64);
        let all = self.sample_all || {
            let mut cx = [dxf, dxf + dwf, dxf, dxf + dwf];
            let mut cy = [dyf, dyf, dyf + dhf, dyf + dhf];
            let mut cok = [false; 4];
            self.approx.transform(true, &mut cx, &mut cy, &mut cok);
            !cok.iter().all(|b| *b)
        };
        let sample = |grid: bool| -> (Vec<f64>, Vec<f64>) {
            let (mut xs, mut ys) = (Vec::new(), Vec::new());
            if grid {
                let steps = 21usize;
                let step = 1.0 / (steps - 1) as f64;
                for iy in 0..steps + 2 {
                    let ry = if iy == 0 {
                        0.5 / dwf
                    } else if iy <= steps {
                        (iy - 1) as f64 * step
                    } else {
                        1.0 - 0.5 / dwf
                    };
                    for ix in 0..steps + 2 {
                        let rx = if ix == 0 {
                            0.5 / dwf
                        } else if ix <= steps {
                            (ix - 1) as f64 * step
                        } else {
                            1.0 - 0.5 / dwf
                        };
                        xs.push(rx * dwf + dxf);
                        ys.push(ry * dhf + dyf);
                    }
                }
            } else if all {
                for ix in 0..=dw {
                    xs.extend([dxf + ix as f64, dxf + ix as f64]);
                    ys.extend([dyf, dyf + dhf]);
                }
                for iy in 1..dh {
                    xs.extend([dxf, dxf + dwf]);
                    ys.extend([dyf + iy as f64, dyf + iy as f64]);
                }
            } else {
                let step = 1.0 / 20.0;
                let mut r = 0.0;
                while r <= 1.0 + step * 0.5 {
                    xs.extend([r * dwf + dxf, r * dwf + dxf, dxf, dwf + dxf]);
                    ys.extend([dyf, dyf + dhf, r * dhf + dyf, r * dhf + dyf]);
                    r += step;
                }
            }
            (xs, ys)
        };
        let run = |grid: bool| {
            let (mut xs, mut ys) = sample(grid);
            let turn = (!self.grid_invariant && self.resampling != Resampling::Sum && dw > 0 && dh > 0)
                .then(|| self.global_longitude_turn().or_else(|| self.longitude_turn().filter(|turn| self.src_w as f64 <= *turn)))
                .flatten();
            // Longitude at a point pole is undefined. Use the same pixel tolerance as the
            // pole-inside test below, so an almost coincident sample cannot invent a cut.
            let singularities: Vec<(f64, f64)> = if turn.is_some() {
                self.poles()
                    .iter()
                    .filter_map(|pole| {
                        let &[_, _, x, y] = pole.first()?;
                        pole.iter().all(|p| (p[2] - x).hypot(p[3] - y) <= 0.5).then_some((x, y))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let regular = (!singularities.is_empty()).then(|| {
                xs.iter()
                    .zip(&ys)
                    .map(|(x, y)| singularities.iter().all(|(px, py)| (x - px).abs() > 1e-6 || (y - py).abs() > 1e-6))
                    .collect::<Vec<_>>()
            });
            let mut ok = vec![false; xs.len()];
            self.approx.transform(true, &mut xs, &mut ys, &mut ok);
            // Adjacent samples can straddle the longitude cut without either reaching a stored
            // edge. Their min/max then bounds the long way around, omitting the meridian side.
            // The chunk-dependent non-sum planner needs both stored edges in that case.
            let cut = turn.is_some_and(|turn| {
                let crosses = |a: usize, b: usize| {
                    ok[a]
                        && ok[b]
                        && regular.as_ref().is_none_or(|points| points[a] && points[b])
                        && [xs[a], ys[a], xs[b], ys[b]].iter().all(|v| v.is_finite())
                        && (xs[a] - xs[b]).abs() > turn / 2.0 + 1e-7
                };
                let jumps = |begin: usize, end: usize, stride: usize| (begin..end.saturating_sub(stride)).any(|i| crosses(i, i + stride));
                if grid {
                    const SIDE: usize = 23;
                    (0..xs.len()).any(|i| (i % SIDE + 1 < SIDE && crosses(i, i + 1)) || (i + SIDE < xs.len() && crosses(i, i + SIDE)))
                } else if all {
                    let end = 2 * (dw + 1);
                    jumps(0, end, 2)
                        || jumps(end, xs.len(), 2)
                        || if dh > 1 {
                            crosses(0, end) || crosses(1, xs.len() - 2) || crosses(2 * dw, end + 1) || crosses(2 * dw + 1, xs.len() - 1)
                        } else {
                            crosses(0, 1) || crosses(2 * dw, 2 * dw + 1)
                        }
                } else {
                    jumps(0, xs.len(), 4)
                }
            });
            let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
            let mut failed = 0;
            for i in 0..xs.len() {
                if !ok[i] || xs[i].is_nan() || ys[i].is_nan() {
                    failed += 1;
                    continue;
                }
                x0 = x0.min(xs[i]);
                y0 = y0.min(ys[i]);
                x1 = x1.max(xs[i]);
                y1 = y1.max(ys[i]);
            }
            // The columns of the samples that `cut` looks at, for the arc they span across the cut
            // (see `arc` below).
            let columns: Vec<f64> = if turn.is_some() && self.arc_turn().is_some() {
                (0..xs.len())
                    .filter(|&i| ok[i] && regular.as_ref().is_none_or(|points| points[i]) && xs[i].is_finite() && ys[i].is_finite())
                    .map(|i| xs[i])
                    .collect()
            } else {
                Vec::new()
            };
            (x0, y0, x1, y1, failed, xs.len(), cut, columns)
        };
        let mut r = run(false);
        let edge_failed = r.4 > 0;
        let grid = edge_failed || r.5 < 5;
        if grid {
            // GDAL keeps the bounds of the edge points (its ComputeSourceWindowTransformPoints()
            // only grows them), and counts the grid's failures.
            let mut g = run(true);
            g.7.append(&mut r.7);
            r = (r.0.min(g.0), r.1.min(g.1), r.2.max(g.2), r.3.max(g.3), g.4, g.5, r.6 || g.6, g.7);
        }
        let (mut x0, mut y0, mut x1, mut y1, failed, total, cut, columns) = r;
        if failed + 5 > total {
            return None;
        }
        let (sw, sh) = (self.src_w as f64, self.src_h as f64);
        if edge_failed || failed > 0 {
            // GDAL's ComputeSourceWindowStartingFromSource(): the points of a grid over the
            // source that land in the window extend it (where the reverse transformation fails).
            let (gx, gy, gok) = self.src_grid.get_or_init(|| {
                let steps = 21usize;
                let step = 1.0 / (steps - 1) as f64;
                let ratio = |i: usize, n: f64| {
                    if i == 0 {
                        0.5 / n
                    } else if i <= steps {
                        (i - 1) as f64 * step
                    } else {
                        1.0 - 0.5 / n
                    }
                };
                let (mut xs, mut ys) = (Vec::new(), Vec::new());
                for iy in 0..steps + 2 {
                    for ix in 0..steps + 2 {
                        xs.push(ratio(ix, sw) * sw);
                        ys.push(ratio(iy, sh) * sh);
                    }
                }
                let (src_x, src_y) = (xs.clone(), ys.clone());
                let mut ok = vec![false; xs.len()];
                self.approx.transform(false, &mut xs, &mut ys, &mut ok);
                let inside: Vec<bool> = (0..xs.len()).map(|i| ok[i]).collect();
                // Keep the destination positions, and the source ones to extend by.
                let dst: Vec<(f64, f64)> = xs.into_iter().zip(ys).collect();
                (dst, src_x.into_iter().zip(src_y).collect(), inside)
            });
            for i in 0..gx.len() {
                let (dx, dy) = gx[i];
                if gok[i] && dx >= dxf && dx <= dxf + dwf && dy >= dyf && dy <= dyf + dhf {
                    let (sx, sy) = gy[i];
                    x0 = x0.min(sx);
                    y0 = y0.min(sy);
                    x1 = x1.max(sx);
                    y1 = y1.max(sy);
                }
            }
        }
        // A wider geographic source can choose a complete placement beyond the raw
        // sampled span, even when no second placement is needed. Area methods must
        // include that placement too, rather than clipping away its final column.
        // So must they of a projected source, for a footprint across the edge of its world.
        let wide_area = self.resampling.is_area_based()
            && self.longitude_turn().map_or_else(|| self.world_turn(x1 - x0).is_some(), |turn| sw > turn && x1 - x0 > turn / 2.0);
        if (self.resampling == Resampling::Sum || wide_area) && !self.copies_pixels() {
            // Sampled edges do not bound a strongly curved or folded transformation. Include
            // every exact footprint corner, in the same batches as the kernel (RPCs depend on
            // their batch). Planning precedes memory-limit splitting, so retain only a fixed
            // number of corners even for a very wide output, including interior extrema.
            let mut scratch = CornerBatch::default();
            for y in dy..=dy + dh {
                for offset in (0..=dw).step_by(SUM_CORNER_BATCH) {
                    let n = (dw - offset).min(SUM_CORNER_BATCH - 1);
                    let row = self.sum_corner_row(dx + offset, y, n, &mut scratch);
                    for ((x, y), ok) in row.x.iter().zip(&row.y).zip(&row.ok) {
                        if *ok && x.is_finite() && y.is_finite() {
                            x0 = x0.min(*x);
                            y0 = y0.min(*y);
                            x1 = x1.max(*x);
                            y1 = y1.max(*y);
                        }
                    }
                }
            }
            // Regional longitude images can put the continuous footprint outside the
            // raw sampled span. Include the same shifted quadrilaterals the kernels
            // use. Recompute rows y and y + 1 for each output row, retaining
            // two bounded corner rows without reading pixels.
            let images = self.global_longitude_turn().is_none()
                && self.longitude_turn().or_else(|| self.world_turn(x1 - x0)).is_some_and(|turn| {
                    let overlaps = (-x1 / turn).floor() + 1.0 <= ((sw - x0) / turn).ceil() - 1.0;
                    // Around a jump, the footprints across it lie outside the raw span.
                    x1 - x0 > turn / 2.0 || (overlaps && (x1 < 0.0 || x0 > sw))
                });
            if images {
                let batch = SUM_CORNER_BATCH - 1;
                for y in dy..dy + dh {
                    for offset in (0..dw).step_by(batch) {
                        let n = (dw - offset).min(batch);
                        let top = self.sum_corner_row(dx + offset, y, n, &mut scratch);
                        let bottom = self.sum_corner_row(dx + offset, y + 1, n, &mut scratch);
                        for i in 0..n {
                            if !(top.ok[i] && top.ok[i + 1] && bottom.ok[i] && bottom.ok[i + 1]) {
                                continue;
                            }
                            let mut xs = [top.x[i], top.x[i + 1], bottom.x[i + 1], bottom.x[i]];
                            let ys = [top.y[i], top.y[i + 1], bottom.y[i + 1], bottom.y[i]];
                            if !xs.iter().chain(&ys).all(|v| v.is_finite()) {
                                continue;
                            }
                            let moves = self.footprint_moves(&mut xs, ((dx + offset + i) as f64 + 0.5, y as f64 + 0.5));
                            for shift in moves.into_iter().flatten() {
                                for (&x, &y) in xs.iter().zip(&ys) {
                                    x0 = x0.min(x + shift);
                                    x1 = x1.max(x + shift);
                                    y0 = y0.min(y);
                                    y1 = y1.max(y);
                                }
                            }
                        }
                    }
                }
            }
            // Preserve the sampled-window padding as well.
            let pad = 1.0 + self.approx.max_error.max(0.0).ceil();
            (x0, y0, x1, y1) = (x0 - pad, y0 - pad, x1 + pad, y1 + pad);
        }
        // Around a pole of the source's CRS that the output has as a point ([`WarpContext::poles`]),
        // the source's coordinates turn too fast for the points sampled along the window's edges
        // to bound them. A pole inside the window lies on none of its edges, which may all pass
        // far from it (no closer than 57° N in a polar grid holding the North Pole): the window is
        // extended to every point of the pole (every column of a north-up longitude and latitude
        // grid), up to the source's edges. Next to a pole on the window's edge or outside it, the
        // window's pixel centres nearest to the pole may lie between two of those points, closer
        // to the pole than either: the window is extended to the source position of the point
        // nearest the pole, in the output's CRS, of the box through its outermost pixel centres,
        // which is no farther from the pole than any of them (and which the edges' points bound
        // wherever their spacing is small beside their distance to the pole). That point bounds
        // the window's rows or columns where they follow latitude, not on a rotated longitude and
        // latitude grid, whose axes follow neither. A pole the output has as a line, as a
        // cylindrical projection has, lies on the edge of its domain, where the window's edges
        // reach it. An empty region has no pixel centre: its window stays the edges' points'.
        // The stable sampling bounds each pixel's own kernel or footprint instead
        // ([`WarpContext::source_window`]), and a `sum` every corner of its footprints (above):
        // only the chunk-dependent sampling's other kernels need the poles.
        let empty = dw == 0 || dh == 0;
        let poles: &[Vec<[f64; 4]>] = if self.grid_invariant || self.resampling == Resampling::Sum || empty { &[] } else { self.poles() };
        for pole in poles {
            let Some(&[_, _, ox, oy]) = pole.first() else { continue };
            if pole.iter().any(|p| (p[2] - ox).hypot(p[3] - oy) > 0.5) {
                continue;
            }
            let inside = |v: f64, lo: f64, len: f64| v > lo + 1e-6 && v < lo + len - 1e-6;
            let points: Vec<(f64, f64)> = if inside(ox, dxf, dwf) && inside(oy, dyf, dhf) {
                pole.iter().map(|&[px, py, ..]| (px.clamp(0.0, sw), py.clamp(0.0, sh))).collect()
            } else {
                let (lo, hi) = ((dxf + 0.5, dyf + 0.5), (dxf + dwf - 0.5, dyf + dhf - 0.5));
                // The squared lengths of the steps to the next column and to the next row in the
                // output's CRS, and their dot product: zero where the output's axes are
                // perpendicular, where the box's point nearest the pole is the pole clamped per
                // axis. On a sheared grid it is the nearest of its four edges' points nearest the
                // pole.
                let g = &self.t.dst_gt;
                let (uu, uv, vv) = (g[1] * g[1] + g[4] * g[4], g[1] * g[2] + g[4] * g[5], g[2] * g[2] + g[5] * g[5]);
                let centre = if uv == 0.0 {
                    (ox.clamp(lo.0, hi.0), oy.clamp(lo.1, hi.1))
                } else {
                    let d2 = |(u, v): (f64, f64)| uu * (u - ox) * (u - ox) + 2.0 * uv * (u - ox) * (v - oy) + vv * (v - oy) * (v - oy);
                    let [left, right] = [lo.0, hi.0].map(|u| (u, (oy - uv / vv * (u - ox)).clamp(lo.1, hi.1)));
                    let [top, bottom] = [lo.1, hi.1].map(|v| ((ox - uv / uu * (v - oy)).clamp(lo.0, hi.0), v));
                    [right, top, bottom].into_iter().fold(left, |best, p| if d2(p) < d2(best) { p } else { best })
                };
                self.t.point(true, centre.0, centre.1).filter(|(px, py)| px.is_finite() && py.is_finite()).into_iter().collect()
            };
            for (px, py) in points {
                (x0, y0, x1, y1) = (x0.min(px), y0.min(py), x1.max(px), y1.max(py));
            }
        }
        let raw_span = (x1 - x0).max(0.0);
        // A chunk whose samples cross the longitude cut (`cut`) of a periodic full-turn source
        // ([`Self::global_longitude_turn`]) or of a regional source narrower than a turn
        // ([`Self::arc_turn`]) has samples beside both of the cut's columns, so its least and
        // greatest sampled columns are the long way round apart. Its kernel scale takes the arc of
        // columns that its samples span across the cut instead, when that arc is shorter than half
        // a turn: no step between adjacent samples, which `cut` takes to be shorter than half a
        // turn, then passes outside it. Chunks mirrored across the cut so get mirrored kernels. A
        // regional source places the arc in its stored columns by whole turns, as it does a chunk's
        // bounds (`wrap_source_bounds`, which keeps their off-source margins): where the arc meets
        // both stored edges, the span between them stays. Samples around a pole span more than
        // half a turn and keep the distance between the least and greatest. Without
        // `periodic_longitude`, the stored edges of a source covering one turn are a regional
        // source's, which interpolation does not cross: the span between them stays.
        let round_close = |v: f64| if (v.round() - v).abs() < 1e-6 { v.round() } else { v };
        let arc = self.arc_turn().filter(|_| cut).and_then(|turn| {
            // A whole-turn footprint can have coincident endpoints on the circle. A collapsed
            // arc must not replace its continuous span with a zero-width kernel.
            short_arc(&columns, turn).filter(|&(low, high)| high - low > 1e-7)
        });
        let kernel_bounds = arc
            .filter(|_| self.global_longitude_turn().is_none())
            .map(|(low, high)| self.wrap_source_bounds(low, high))
            .map(|(low, high)| (round_close(low), round_close(high)))
            // Near-coincident endpoints of a whole-turn footprint can leave a tiny arc.
            // If rounding collapses it, fall back to the sampled bounds to keep that full span.
            .filter(|(low, high)| high > low);
        (x0, x1) = self.wrap_source_bounds(x0, x1);
        if x0 > sw || x1 < 0.0 || y0 > sh || y1 < 0.0 {
            return Some((0, 0, 0, 0, 0.0, 0.0, 0.0));
        }
        (x0, y0, x1, y1) = (round_close(x0), round_close(y0), round_close(x1), round_close(y1));
        let res_win = if self.copies_pixels() { 0 } else { self.resampling.radius() };
        let xscale = (dwf / if self.global_longitude_turn().is_some() { raw_span } else { x1 - x0 }).max(1e-3);
        let yscale = (dhf / (y1 - y0)).max(1e-3);
        let mut xr = if xscale < 0.95 { (res_win as f64 / xscale).ceil() as i64 } else { res_win as i64 };
        let mut yr = if yscale < 0.95 { (res_win as f64 / yscale).ceil() as i64 } else { res_win as i64 };
        if let Some(extra) = self.source_extra {
            xr += extra as i64;
            yr += extra as i64;
        } else if failed > 0 {
            xr += 10;
            yr += 10;
        }
        let (iw, ih) = (self.src_w as i64, self.src_h as i64);
        let minxc = x0.max(0.0) as i64;
        let minyc = y0.max(0.0) as i64;
        let maxxc = x1.ceil().min(sw) as i64;
        let maxyc = y1.ceil().min(sh) as i64;
        let periodic_edge = self.global_longitude_turn().is_some() && (minxc - xr < 0 || maxxc + xr > iw);
        let (sx, sws) = if cut || periodic_edge || (maxxc - minxc) as f64 > 0.9 * sw {
            (0, iw)
        } else {
            let sx = (minxc - xr).clamp(0, iw);
            (sx, (iw - sx).min(maxxc - sx + xr).max(0))
        };
        let (sy, shs) = if (maxyc - minyc) as f64 > 0.9 * sh {
            (0, ih)
        } else {
            let sy = (minyc - yr).clamp(0, ih);
            (sy, (ih - sy).min(maxyc - sy + yr).max(0))
        };
        let fill = (sws * shs) as f64 / ((x1 - x0 + 2.0 * xr as f64) * (y1 - y0 + 2.0 * yr as f64)).max(1.0);
        // Without a separate arc, kx0.max(0).trunc() is the minxc column computed above.
        let (kx0, kx1) = kernel_bounds.unwrap_or((x0, x1));
        let raw_w = if self.global_longitude_turn().is_some() {
            arc.map_or(raw_span, |(low, high)| high - low).min(sw)
        } else {
            (sw - kx0.max(0.0).trunc()).min(kx1 - kx0).max(0.0)
        };
        let raw_h = (sh - minyc as f64).min(y1 - y0).max(0.0);
        Some((sx as usize, sy as usize, sws as usize, shs as usize, fill, raw_w, raw_h))
    }

    /// The kernel scales of a chunk, as GDAL 3.12's warp kernel computes them: the ratio of the
    /// destination window's size to the (unpadded) source window's.
    fn scales(&self, c: &Chunk) -> (f64, f64) {
        if self.kernel_version == KernelVersion::Gdal313 {
            return self.local_scales(c);
        }
        let (dw, dh) = (c.dw as f64, c.dh as f64);
        let (extra_x, extra_y) = (c.sw as f64 - c.raw_w, c.sh as f64 - c.raw_h);
        let mut sx = dw / (c.sw as f64 - extra_x);
        let mut sy = dh / (c.sh as f64 - extra_y);
        if c.sw >= c.dw && c.sw as f64 <= dw + extra_x {
            sx = 1.0;
        }
        if c.sh >= c.dh && c.sh as f64 <= dh + extra_y {
            sy = 1.0;
        }
        let fix = |s: f64| {
            if s < 1.0 {
                let r = 1.0 / s;
                let n = (r + 0.5) as i64;
                if (r - n as f64).abs() < 0.05 {
                    return 1.0 / n as f64;
                }
            }
            s
        };
        (sx, sy) = (fix(sx), fix(sy));
        if sy / sx > 100.0 {
            // Probably a source wrapping around the antimeridian: sample the local x scale.
            let npx = c.dw.min(10);
            let npy = c.dh.min(10);
            let mut scales = Vec::new();
            for iy in 0..npy {
                for ix in 0..npx {
                    let x = if npx == 1 { 0.0 } else { ix as f64 * dw / (npx - 1) as f64 };
                    let y = if npy == 1 { 0.0 } else { iy as f64 * dh / (npy - 1) as f64 };
                    let mut xs = [x, if ix == npx - 1 { x - 1.0 } else { x + 1.0 }, x];
                    let mut ys = [y, y, if iy == npy - 1 { y - 1.0 } else { y + 1.0 }];
                    let mut ok = [false; 3];
                    self.approx.transform(true, &mut xs, &mut ys, &mut ok);
                    if ok.iter().all(|b| *b) {
                        scales.push(1.0 / (xs[1] - xs[0]).abs().max((xs[2] - xs[0]).abs()));
                    }
                }
            }
            scales.sort_by(f64::total_cmp);
            if let Some(&max) = scales.last() {
                let kept: Vec<f64> = scales.into_iter().filter(|v| *v > max / 10.0).collect();
                if !kept.is_empty() {
                    sx = kept.iter().sum::<f64>() / kept.len() as f64;
                }
            }
        }
        (sx, sy)
    }

    /// GDAL 3.13 samples transformed unit squares on a 10 by 10 destination grid: that of a chunk
    /// of its size at the output's origin, wherever the chunk is (GDAL 3.13.4). The
    /// grid-invariant sampling takes the chunk's own.
    fn local_scales(&self, c: &Chunk) -> (f64, f64) {
        let (nx, ny) = (c.dw.min(10), c.dh.min(10));
        let (dx, dy) = if self.grid_invariant { (c.dx, c.dy) } else { (0, 0) };
        let mut xs = Vec::with_capacity(nx * ny * 4);
        let mut ys = Vec::with_capacity(nx * ny * 4);
        let position = |i: usize, n: usize, size: usize, offset: usize| {
            offset as f64 + if n == 1 { 0.0 } else { i as f64 * size as f64 / (n - 1) as f64 - if i == n - 1 { 1.0 } else { 0.0 } }
        };
        for iy in 0..ny {
            let y = position(iy, ny, c.dh, dy);
            for ix in 0..nx {
                let x = position(ix, nx, c.dw, dx);
                xs.extend([x, x + 1.0, x, x + 1.0]);
                ys.extend([y, y, y + 1.0, y + 1.0]);
            }
        }
        let mut ok = vec![false; xs.len()];
        self.approx.transform(true, &mut xs, &mut ys, &mut ok);
        let mut values: Vec<(f64, f64)> = (0..xs.len())
            .step_by(4)
            .filter_map(|i| {
                if !ok[i..i + 4].iter().all(|v| *v) {
                    return None;
                }
                let mut corners = std::array::from_fn(|k| (xs[i + k], ys[i + k]));
                if let Some(turn) = self.longitude_turn() {
                    let pixel = i / 4;
                    let centre = (position(pixel % nx, nx, c.dw, dx) + 0.5, position(pixel / nx, ny, c.dh, dy) + 0.5);
                    let mut columns = corners.map(|p| p.0);
                    self.unwrap_longitudes(&mut columns, turn, centre);
                    for (corner, column) in corners.iter_mut().zip(columns) {
                        corner.0 = column;
                    }
                }
                square_scales(corners)
            })
            .collect();
        values.sort_by(|a, b| (a.0 * a.1).total_cmp(&(b.0 * b.1)));
        let max = values.iter().fold((0.0_f64, 0.0_f64), |a, b| (a.0.max(b.0), a.1.max(b.1)));
        let mut mean = (0.0, 0.0);
        let mut count = 0;
        for (x, y) in values {
            if x > 0.1 * max.0 && y > 0.1 * max.1 {
                count += 1;
                let inv = 1.0 / count as f64;
                mean.0 += (x - mean.0) * inv;
                mean.1 += (y - mean.1) * inv;
            }
        }
        let fix = |s: f64| {
            if s <= 0.0 {
                return 1.0;
            }
            if s < 1.0 {
                let r = 1.0 / s;
                let n = (r + 0.5) as i64;
                if (r - n as f64).abs() < 0.05 {
                    return 1.0 / n as f64;
                }
            }
            s
        };
        (fix(mean.0), fix(mean.1))
    }

    /// Transform complete, fixed spans of the output pixel lattice, independent of read bounds.
    /// All entries in `y` must describe the same row.
    /// Exact pointwise transforms need no extra anchors. The world-grid offset also keeps spans
    /// aligned when a separately requested tile changes only the destination origin.
    fn transform_row(&self, x: &mut [f64], y: &mut [f64], ok: &mut [bool]) {
        if x.is_empty() {
            return;
        }
        if !self.grid_invariant {
            self.approx.transform(true, x, y, ok);
            return;
        }
        let approx = &self.approx;
        if (approx.max_error == 0.0 && self.t.pointwise(true)) || (self.t.ct.is_none() && self.t.src_gcp.is_none()) {
            self.t.transform(true, x, y, ok);
            return;
        }
        const SPAN: i64 = 512;
        let gt = self.t.dst_gt;
        let det = gt[1] * gt[5] - gt[2] * gt[4];
        let offset = (gt[5] * gt[0] - gt[2] * gt[3]) / det;
        let offset = if (offset - offset.round()).abs() < 1e-7 { offset.round() } else { offset.floor() };
        let offset = floor_i(offset);
        let begin = floor_i(x[0]);
        let end = begin + x.len() as i64;
        let phase = x[0] - begin as f64;
        let row = y[0];
        let mut start = (offset + begin).div_euclid(SPAN) * SPAN - offset;
        let mut bx = vec![0.0; SPAN as usize + 1];
        let mut by = vec![row; bx.len()];
        let mut valid = vec![false; bx.len()];
        while start < end {
            for (i, value) in bx.iter_mut().enumerate() {
                *value = start as f64 + i as f64 + phase;
            }
            by.fill(row);
            valid.fill(false);
            let lo = begin.max(start);
            let hi = end.min(start + SPAN);
            let need = (lo - start) as usize..(hi - start) as usize;
            approx.transform_part(true, &mut bx, &mut by, &mut valid, need.clone());
            let target = (lo - begin) as usize..(hi - begin) as usize;
            x[target.clone()].copy_from_slice(&bx[need.clone()]);
            y[target.clone()].copy_from_slice(&by[need.clone()]);
            ok[target].copy_from_slice(&valid[need]);
            start += SPAN;
        }
    }

    /// Apply GDAL 3.12.1 axis-range or GDAL 3.13.3 transformed-square scale arithmetic
    /// locally. The per-pixel footprint policy is Terrio's rather than GDAL's chunk sampling.
    fn footprint_scales(&self, turn: Option<f64>, mut p: [(f64, f64); 4], output_center: Option<(f64, f64)>) -> (f64, f64) {
        // `unwrap_longitudes` moves nothing unless the corners span more than half a turn: a
        // footprint of a few source columns skips the call.
        let span = p.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), q| (lo.min(q.0), hi.max(q.0)));
        if let (Some(turn), Some(centre)) = (turn.filter(|turn| span.1 - span.0 > turn / 2.0), output_center) {
            let mut xs = p.map(|point| point.0);
            self.unwrap_longitudes(&mut xs, turn, centre);
            for (point, x) in p.iter_mut().zip(xs) {
                point.0 = x;
            }
        }
        if self.kernel_version == KernelVersion::Gdal313 {
            // Bilinear and cubic take their four-tap kernels at every scale above 0.5 and never
            // read the scale then: when the footprint is surely smaller than two source pixels,
            // skip `square_scales`'s square roots (the same kernel, the same values).
            if matches!(self.resampling, Resampling::Bilinear | Resampling::Cubic) && square_scales_above_half(p) {
                return (1.0, 1.0);
            }
            return square_scales(p).unwrap_or((1.0, 1.0));
        }
        let range = |axis: usize| {
            let value = |p: &(f64, f64)| if axis == 0 { p.0 } else { p.1 };
            let lo = p.iter().map(value).fold(f64::INFINITY, f64::min);
            let hi = p.iter().map(value).fold(f64::NEG_INFINITY, f64::max);
            axis_range_scale(hi - lo)
        };
        (range(0), range(1))
    }

    /// Transform pixel quadrilaterals under the configured approximation policy, then use
    /// the GDAL 3.12.1/3.13.3 arithmetic in `footprint_scales` for their local kernel scales.
    fn pixel_scales_row(&self, dx: usize, dy: usize, width: usize) -> Vec<(f64, f64)> {
        if self.t.ct.is_none() && self.t.src_gcp.is_none() {
            let g = self.t.dst_gt;
            let inv = self.t.src_inv;
            let a = (inv[1] * g[1] + inv[2] * g[4], inv[4] * g[1] + inv[5] * g[4]);
            let b = (inv[1] * g[2] + inv[2] * g[5], inv[4] * g[2] + inv[5] * g[5]);
            return vec![self.footprint_scales(None, [(0.0, 0.0), a, b, (a.0 + b.0, a.1 + b.1)], None); width];
        }
        self.scales_between(dx, dy, width, &self.corner_row(dx, dy, width), &self.corner_row(dx, dy + 1, width))
    }

    /// Whether [`Self::pixel_scales_row`] transforms rows of corners (it does not for an affine
    /// warp, whose every pixel has the same scales).
    fn scales_from_corners(&self) -> bool {
        !(self.t.ct.is_none() && self.t.src_gcp.is_none())
    }

    /// The `width + 1` pixel corners of output row boundary `y` from column `dx`, transformed to
    /// the source under the anchored approximation policy of the sample coordinates: an exact
    /// threshold still transforms every corner exactly; approximate warps do not pay for exact
    /// transformations merely to size their kernels. A row's bottom boundary is the next row's
    /// top one: the same points, transformed alike.
    fn corner_row(&self, dx: usize, y: usize, width: usize) -> CornerRow {
        let mut row =
            CornerRow { x: (dx..=dx + width).map(|i| i as f64).collect(), y: vec![y as f64; width + 1], ok: vec![false; width + 1] };
        self.transform_row(&mut row.x, &mut row.y, &mut row.ok);
        row
    }

    /// The centres of `width` pixels of output row `dy`, from column `dx`, on the source grid.
    fn centre_row(&self, dx: usize, dy: usize, width: usize) -> CornerRow {
        let mut row = CornerRow {
            x: (0..width).map(|i| i as f64 + 0.5 + dx as f64).collect(),
            y: vec![dy as f64 + 0.5; width],
            ok: vec![false; width],
        };
        self.transform_row(&mut row.x, &mut row.y, &mut row.ok);
        row
    }

    /// [`Self::scales_between`] for a warp of the whole row, which samples no pixel whose centre
    /// is well outside the source ([`Self::source_point`]): those more than two pixels out, half of
    /// a slanted tile's output, are given scales of 1.
    fn sampled_scales_between(&self, dx: usize, dy: usize, width: usize, top: &CornerRow, bottom: &CornerRow) -> RowScales {
        if self.kernel_version == KernelVersion::Gdal312 || self.longitude_turn().is_some() {
            return RowScales { of: self.scales_between(dx, dy, width, top, bottom), centres: None };
        }
        let centres = self.centre_row(dx, dy, width);
        let (w, h) = (self.src_w as f64 + 2.0, self.src_h as f64 + 2.0);
        let sampled: Vec<bool> = centres.x.iter().zip(&centres.y).map(|(&x, &y)| x > -2.0 && x < w && y > -2.0 && y < h).collect();
        RowScales { of: self.square_scales_between(None, dx, dy, width, top, bottom, Some(&sampled)), centres: Some(centres) }
    }

    /// The kernel scales of output row `dy`'s pixels from column `dx`, from its `top` and `bottom`
    /// [`Self::corner_row`]s.
    fn scales_between(&self, dx: usize, dy: usize, width: usize, top: &CornerRow, bottom: &CornerRow) -> Vec<(f64, f64)> {
        let turn = self.longitude_turn();
        if self.kernel_version == KernelVersion::Gdal312 {
            return self.axis_range_scales_between(turn, dx, dy, width, top, bottom);
        }
        self.square_scales_between(turn, dx, dy, width, top, bottom, None)
    }

    /// [`Self::scales_between`] with GDAL 3.13.3's transformed squares: [`Self::footprint_scales`]'s
    /// arithmetic on each pixel's corners, but the roots and divisions of near-rectangular
    /// footprints, most of its time, are taken for the row together, which the compiler vectorizes.
    /// Pixels that aren't `sampled` have scales of 1.
    #[allow(clippy::too_many_arguments)]
    fn square_scales_between(
        &self,
        turn: Option<f64>,
        dx: usize,
        dy: usize,
        width: usize,
        top: &CornerRow,
        bottom: &CornerRow,
        sampled: Option<&[bool]>,
    ) -> Vec<(f64, f64)> {
        let half_turn = turn.map_or(f64::INFINITY, |turn| turn / 2.0);
        // Their four-tap kernels never read a scale above 0.5: see `footprint_scales`.
        let four_tap = matches!(self.resampling, Resampling::Bilinear | Resampling::Cubic);
        let (tx, ty, bx, by) = (&top.x[..width + 1], &top.y[..width + 1], &bottom.x[..width + 1], &bottom.y[..width + 1]);
        let (tok, bok) = (&top.ok[..width + 1], &bottom.ok[..width + 1]);
        let mut scales = vec![(1.0, 1.0); width];
        // The products of squared opposite edges that become scales, and their pixels.
        let (mut at, mut xs, mut ys) = (Vec::new(), Vec::new(), Vec::new());
        for (i, scale) in scales.iter_mut().enumerate() {
            if sampled.is_some_and(|s| !s[i]) || !(tok[i] && tok[i + 1] && bok[i] && bok[i + 1]) {
                continue;
            }
            let p = [(tx[i], ty[i]), (tx[i + 1], ty[i + 1]), (bx[i], by[i]), (bx[i + 1], by[i + 1])];
            let spans_turn = half_turn.is_finite() && {
                let (lo, hi) = p.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), q| (lo.min(q.0), hi.max(q.0)));
                hi - lo > half_turn
            };
            match square_products(p).filter(|_| !spans_turn) {
                // As `square_scales_above_half`.
                Some((x, y)) if four_tap && x < 15.9 && y < 15.9 => {}
                Some((x, y)) => {
                    at.push(i);
                    xs.push(x);
                    ys.push(y);
                }
                None => *scale = self.footprint_scales(turn, p, Some(((dx + i) as f64 + 0.5, dy as f64 + 0.5))),
            }
        }
        for v in [&mut xs, &mut ys] {
            v.iter_mut().for_each(|v| *v = v.sqrt().sqrt());
        }
        for ((i, x), y) in at.into_iter().zip(xs).zip(ys) {
            if x > 1e-10 && y > 1e-10 {
                scales[i] = (1.0 / x, 1.0 / y);
            }
        }
        scales
    }

    /// [`Self::scales_between`] with GDAL 3.12.1's axis ranges: [`Self::footprint_scales`]'s
    /// arithmetic on each pixel's corners in the same order, without a call per pixel. A footprint
    /// spanning more than half a turn of longitude takes that call, which unwraps it.
    fn axis_range_scales_between(
        &self,
        turn: Option<f64>,
        dx: usize,
        dy: usize,
        width: usize,
        top: &CornerRow,
        bottom: &CornerRow,
    ) -> Vec<(f64, f64)> {
        let half_turn = turn.map_or(f64::INFINITY, |turn| turn / 2.0);
        let mut scales = Vec::with_capacity(width);
        let (tx, ty, bx, by) = (&top.x[..width + 1], &top.y[..width + 1], &bottom.x[..width + 1], &bottom.y[..width + 1]);
        let (tok, bok) = (&top.ok[..width + 1], &bottom.ok[..width + 1]);
        for i in 0..width {
            if !(tok[i] && tok[i + 1] && bok[i] && bok[i + 1]) {
                scales.push((1.0, 1.0));
                continue;
            }
            let x_lo = f64::INFINITY.min(tx[i]).min(tx[i + 1]).min(bx[i]).min(bx[i + 1]);
            let x_hi = f64::NEG_INFINITY.max(tx[i]).max(tx[i + 1]).max(bx[i]).max(bx[i + 1]);
            if x_hi - x_lo > half_turn {
                let p = [(tx[i], ty[i]), (tx[i + 1], ty[i + 1]), (bx[i], by[i]), (bx[i + 1], by[i + 1])];
                scales.push(self.footprint_scales(turn, p, Some(((dx + i) as f64 + 0.5, dy as f64 + 0.5))));
                continue;
            }
            let y_lo = f64::INFINITY.min(ty[i]).min(ty[i + 1]).min(by[i]).min(by[i + 1]);
            let y_hi = f64::NEG_INFINITY.max(ty[i]).max(ty[i + 1]).max(by[i]).max(by[i + 1]);
            scales.push((axis_range_scale(x_hi - x_lo), axis_range_scale(y_hi - y_lo)));
        }
        scales
    }

    /// Warps a chunk, its output rows in parallel, checking `cancel` across rows and reporting
    /// intermediate progress on the calling thread when `progress` is given.
    fn warp_chunk<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        src: &SrcData<T>,
        sink: &Sink,
        rows: Vec<RowOut<O>>,
        cancel: Option<&Cancellation>,
        progress: Option<ChunkProgress<'_>>,
    ) -> Result<()> {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        // A window without invalid pixels is warped as one without masks, by the unmasked kernels
        // (which add the taps of a cubic in `seq_accum`'s order, as the masked ones do). The kernels
        // read only the chunk's window, `Chunk::sw` columns of `Chunk::sh` rows of the source's
        // pixels, which is all that is looked at. A window of the whole source is looked at once. Each
        // row is folded whole, without an early exit, so that the loop vectorizes.
        let window_rows = || (0..c.sh).map(|y| (c.sy + y - src.origin.1) * src.width + c.sx - src.origin.0).map(|at| at..at + c.sw);
        let scan = || {
            src.valid.iter().flatten().all(|m| window_rows().all(|r| m[r].iter().fold(true, |all, &v| all & v)))
                // Taps that are all negative zeros sum to a negative zero in the unmasked kernels,
                // not in the masked ones, which start from 0.0. A negative value so small that its
                // product with a weight underflows is such a tap too (in Float32, only -0.0 is).
                && (T::ALWAYS_FINITE
                    || !src.bands.iter().any(|b| {
                        window_rows().any(|r| {
                            b[r].iter().fold(false, |any, v| any | (v.to_f64().is_sign_negative() & (v.to_f64() > -1e-200)))
                        })
                    }))
        };
        let whole = (c.sx, c.sy, c.sw, c.sh) == self.shared_window.unwrap_or((0, 0, self.src_w, self.src_h))
            && (self.shared_window.is_some() || (src.origin == (0, 0) && src.width == self.src_w));
        // Looking at many more pixels than the chunk outputs costs more than the planes do, where
        // most are not read: by nearest and by a copy, which read one for each output pixel, and of
        // a source in memory. The other kernels read every pixel of a window they shrink, and it
        // was just read for them. `Plan::context` decides for the whole of a source in memory, whose
        // chunks share one answer.
        let few_read = (self.resident || self.resampling == Resampling::Nearest || self.copies_pixels())
            && !(whole && self.resident)
            && c.sw * c.sh / SCANNED_PER_OUTPUT_PIXEL > c.dw * c.dh;
        let all_valid = !self.resampling.is_area_based()
            && !few_read
            && src.valid.iter().any(Option::is_some)
            && if whole { *self.whole_window_valid.get_or_init(scan) } else { scan() };
        #[cfg(test)]
        let all_valid = all_valid && !KEEP_VALID_PLANES.load(Ordering::Relaxed);
        #[cfg(test)]
        if all_valid {
            CHUNKS_WITHOUT_AND_WITH_PLANES.with(|n| n.set((n.get().0 + 1, n.get().1)));
        } else if src.valid.iter().any(Option::is_some) {
            CHUNKS_WITHOUT_AND_WITH_PLANES.with(|n| n.set((n.get().0, n.get().1 + 1)));
        }
        let no_planes: Vec<Option<Vec<bool>>> = if all_valid { vec![None; src.valid.len()] } else { Vec::new() };
        let bare = SrcData { valid: &no_planes, ..*src };
        let (src, seq_accum) = if all_valid { (&bare, true) } else { (src, self.seq_accum) };
        let Some(cp) = progress else {
            self.warp_chunk_rows(c, src, sink, 0, rows, cancel, seq_accum);
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            return Ok(());
        };
        let total_rows = rows.len();
        let step = (crate::par::threads() * 4).clamp(4, 32);
        let mut iter = rows.into_iter();
        let mut done = 0usize;
        while done < total_rows {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            let batch: Vec<RowOut<O>> = iter.by_ref().take(step).collect();
            let count = batch.len();
            self.warp_chunk_rows(c, src, sink, done, batch, cancel, seq_accum);
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            done += count;
            cp.report_rows(done, total_rows)?;
        }
        Ok(())
    }

    /// Warps a contiguous slice of chunk output rows starting at `row_offset` in parallel.
    #[allow(clippy::too_many_arguments)]
    fn warp_chunk_rows<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        src: &SrcData<T>,
        sink: &Sink,
        row_offset: usize,
        rows: Vec<RowOut<O>>,
        cancel: Option<&Cancellation>,
        seq_accum: bool,
    ) {
        let (xscale, yscale) = self.scales(c);
        let mut k = Kernel::new(src, *c, xscale, yscale, self.resampling);
        k.periodic_x = self.global_longitude_turn().is_some() && c.sx == 0 && c.sw == self.src_w;
        // GDAL 3.13.3 omits the Lanczos half-valid rejection when alpha is active; GDAL 3.12 keeps it.
        k.has_alpha = (self.src_has_alpha || self.dst_has_alpha) && self.kernel_version == KernelVersion::Gdal313;
        k.seq_accum = seq_accum;
        k.gdal_lanczos = !self.grid_invariant;
        let nrows = rows.len();
        if self.resampling == Resampling::Sum && !self.copies_pixels() {
            // The rows in groups, a few for each thread: a row of corners between two rows of a
            // group is transformed once, for both.
            let group = crate::par::chunk_len(nrows, 1);
            let mut rows = rows.into_iter();
            let groups: Vec<Vec<RowOut<O>>> = (0..nrows.div_ceil(group)).map(|_| rows.by_ref().take(group).collect()).collect();
            crate::par::for_each_owned(groups, |g, outs| {
                if cancel.is_some_and(Cancellation::is_cancelled) {
                    return;
                }
                let base = row_offset + g * group;
                let mut batch = CornerBatch::default();
                let mut top = self.sum_corners(c, base, &mut batch);
                for (j, mut out) in outs.into_iter().enumerate() {
                    if cancel.is_some_and(Cancellation::is_cancelled) {
                        break;
                    }
                    let bottom = self.sum_corners(c, base + j + 1, &mut batch);
                    self.warp_sum_row(c, &k, sink, (&top, &bottom), base + j, &mut out);
                    top = bottom;
                }
            });
            return;
        }
        if self.resampling.is_area_based() && !self.copies_pixels() {
            crate::par::for_each_owned(rows, |local_row, mut out| {
                if cancel.is_some_and(Cancellation::is_cancelled) {
                    return;
                }
                self.warp_area_row(c, &k, sink, row_offset + local_row, &mut out);
            });
            return;
        }
        let degenerate = if self.grid_invariant { self.src_w == 1 || self.src_h == 1 } else { c.sw == 1 || c.sh == 1 };
        let per_pixel_scales = self.grid_invariant && !(self.resampling == Resampling::Nearest || self.copies_pixels() || degenerate);
        if per_pixel_scales && self.scales_from_corners() {
            // Stable kernels take each pixel's scales from its corners: rows in groups, a few for
            // each thread, so a row of corners between two rows of a group is transformed once.
            // A row whose pixels all take scales (1, 1), or all take bilinear's or cubic's four-tap
            // kernel (which reads no scale), shares one kernel at scales (1, 1), sampled as one
            // kernel serves a whole chunk without grid invariance: `scales` is `None` for it.
            let mut unit = Kernel::new(src, *c, 1.0, 1.0, self.resampling);
            (unit.periodic_x, unit.has_alpha, unit.seq_accum) = (k.periodic_x, k.has_alpha, k.seq_accum);
            unit.tap_scales = Some((1.0, 1.0));
            let four_tap = matches!(self.resampling, Resampling::Bilinear | Resampling::Cubic);
            // With GDAL 3.13.3's rule, they take it when every edge of a footprint is under 1.98
            // pixels: the row's scales need not be computed. `footprint_scales` moves longitudes
            // only for corners more than half a turn apart, and these lie under 2 * 1.98 columns
            // apart: a turn over 8 columns moves none.
            let short_edges_suffice =
                four_tap && self.kernel_version == KernelVersion::Gdal313 && self.longitude_turn().is_none_or(|turn| turn > 8.0);
            let group = crate::par::chunk_len(nrows, 1);
            let mut rows = rows.into_iter();
            let groups: Vec<Vec<RowOut<O>>> = (0..nrows.div_ceil(group)).map(|_| rows.by_ref().take(group).collect()).collect();
            crate::par::for_each_owned(groups, |g, outs| {
                if cancel.is_some_and(Cancellation::is_cancelled) {
                    return;
                }
                let base = row_offset + g * group;
                let mut top = self.corner_row(c.dx, c.dy + base, c.dw);
                for (j, mut out) in outs.into_iter().enumerate() {
                    if cancel.is_some_and(Cancellation::is_cancelled) {
                        break;
                    }
                    let row = base + j;
                    let bottom = self.corner_row(c.dx, c.dy + row + 1, c.dw);
                    #[cfg(test)]
                    let unit_rows = !PER_PIXEL_KERNELS.load(Ordering::Relaxed);
                    #[cfg(not(test))]
                    let unit_rows = true;
                    let scales = (!(unit_rows && short_edges_suffice && short_edges(&top, &bottom)))
                        .then(|| self.sampled_scales_between(c.dx, c.dy + row, c.dw, &top, &bottom))
                        .filter(|scales| {
                            !(unit_rows && scales.of.iter().all(|&(x, y)| (x, y) == (1.0, 1.0) || (four_tap && self.is_four_tap(x, y))))
                        });
                    #[cfg(test)]
                    if scales.is_none() {
                        UNIT_ROWS.fetch_add(1, Ordering::Relaxed);
                    }
                    self.warp_row(c, if scales.is_none() { &unit } else { &k }, sink, row, scales, &mut out);
                    top = bottom;
                }
            });
            return;
        }
        crate::par::for_each_owned(rows, |local_row, mut out| {
            if cancel.is_some_and(Cancellation::is_cancelled) {
                return;
            }
            let row = row_offset + local_row;
            let scales = per_pixel_scales.then(|| RowScales { of: self.pixel_scales_row(c.dx, c.dy + row, c.dw), centres: None });
            self.warp_row(c, &k, sink, row, scales, &mut out)
        });
    }

    /// Warps one output row of a chunk.
    fn warp_row<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        k: &Kernel<T>,
        sink: &Sink,
        row: usize,
        scales: Option<RowScales>,
        out: &mut RowOut<'_, O>,
    ) {
        // Source dimensions, rather than a cropped window's dimensions, choose the degenerate case.
        let degenerate = if self.grid_invariant { self.src_w == 1 || self.src_h == 1 } else { c.sw == 1 || c.sh == 1 };
        let nearest = self.resampling == Resampling::Nearest || self.copies_pixels() || degenerate;
        if k.src.density.is_some() {
            if nearest {
                self.warp_row_with_density(c, k, sink, row, None, out, true, |k, b, ix, iy, _, _| {
                    k.valid(b, ix, iy).then(|| (k.value(b, ix, iy), k.density(ix, iy) as f64))
                });
            } else {
                self.warp_row_with_density(c, k, sink, row, scales, out, false, |k, b, _, _, fx, fy| {
                    let four = self.is_four_tap(k.xscale, k.yscale);
                    if four && self.resampling == Resampling::Bilinear {
                        k.bilinear_with_density(b, fx, fy)
                    } else if four && self.resampling == Resampling::Cubic {
                        k.cubic_with_density(b, fx, fy)
                    } else {
                        k.general_with_density(b, fx, fy)
                    }
                });
            }
            return;
        }
        if nearest {
            self.warp_row_nearest(c, k, sink, row, out);
        } else if k.src.valid.iter().all(Option::is_none) {
            // Without per-band validity planes, tap ranges, weights and their sum depend only on
            // the pixel's coordinates and scales: compute them once and loop over bands inside.
            // Dispatch on resampling outside the row loop so each hot loop only contains its own
            // kernel.
            match self.resampling {
                Resampling::Bilinear => {
                    if scales.is_none() && self.is_four_tap(k.xscale, k.yscale) {
                        self.warp_row_with(c, k, sink, row, None, out, |k, _, _, fx, fy, bands, i| {
                            k.bilinear_unmasked(fx, fy, sink, bands, i)
                        });
                    } else if scales.is_none() {
                        self.warp_row_with(c, k, sink, row, None, out, |k, _, _, fx, fy, bands, i| {
                            k.general_unmasked_with(fx, fy, sink, bands, i, |x| Resampling::Bilinear.weight(x))
                        });
                    } else {
                        self.warp_row_with(c, k, sink, row, scales, out, |k, _, _, fx, fy, bands, i| {
                            if self.is_four_tap(k.xscale, k.yscale) {
                                k.bilinear_unmasked(fx, fy, sink, bands, i)
                            } else {
                                k.general_unmasked_with(fx, fy, sink, bands, i, |x| Resampling::Bilinear.weight(x))
                            }
                        });
                    }
                }
                Resampling::Cubic => {
                    self.warp_row_with(c, k, sink, row, scales, out, |k, _, _, fx, fy, bands, i| {
                        if self.is_four_tap(k.xscale, k.yscale) {
                            k.cubic_unmasked(fx, fy, sink, bands, i)
                        } else {
                            k.general_unmasked_with(fx, fy, sink, bands, i, |x| Resampling::Cubic.weight(x))
                        }
                    });
                }
                method => {
                    self.warp_row_with(c, k, sink, row, scales, out, |k, _, _, fx, fy, bands, i| {
                        k.general_unmasked_with(fx, fy, sink, bands, i, move |x| method.weight(x))
                    });
                }
            }
        } else if self.resampling == Resampling::Bilinear && scales.is_none() && self.is_four_tap(k.xscale, k.yscale) {
            self.warp_row_with(c, k, sink, row, None, out, |k, _, _, fx, fy, bands, i| k.bilinear_masked(fx, fy, sink, bands, i));
        } else {
            self.warp_row_with(c, k, sink, row, scales, out, |k, _, _, fx, fy, bands, i| {
                let four = self.is_four_tap(k.xscale, k.yscale);
                let mut found = false;
                for (b, o) in bands.iter_mut().enumerate() {
                    let v = if four && self.resampling == Resampling::Bilinear {
                        k.bilinear(b, fx, fy)
                    } else if four && self.resampling == Resampling::Cubic {
                        k.cubic(b, fx, fy)
                    } else {
                        k.general(b, fx, fy)
                    };
                    if let Some(v) = v {
                        o[i] = sink.store(v, b);
                        found = true;
                    }
                }
                found
            });
        }
    }

    /// [`Self::warp_row`] for nearest, a function of its own: inlined there, its loop made the
    /// masked kernels' slower.
    #[inline(never)]
    fn warp_row_nearest<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        k: &Kernel<T>,
        sink: &Sink,
        row: usize,
        out: &mut RowOut<'_, O>,
    ) {
        let keep = sink.keeps_source_values;
        let nodata: Vec<Option<f64>> = (0..self.bands).map(|b| sink.avoid_nodata.then(|| sink.nodata(b)).flatten()).collect();
        self.warp_row_with(
            c,
            k,
            sink,
            row,
            None,
            out,
            #[inline(always)]
            |k, ix, iy, _, _, bands, i| {
                let mut found = false;
                let at = k.index(ix, iy);
                for (b, o) in bands.iter_mut().enumerate() {
                    if k.src.valid[b].as_ref().is_none_or(|m| m[at]) {
                        let v = crate::pixel::Pixel::to_f64(k.src.bands[b][at]);
                        o[i] = if keep && nodata[b] != Some(v) { O::from_sink(v) } else { sink.store(v, b) };
                        found = true;
                    }
                }
                found
            },
        );
    }

    /// [`Self::warp_row`] with `sample_pixel`, which samples all bands at source pixel `(ix, iy)`
    /// and window point `(fx, fy)`, writing column `i` of `out.bands` and returning whether any
    /// band was written.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn warp_row_with<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        k: &Kernel<T>,
        sink: &Sink,
        row: usize,
        scales: Option<RowScales>,
        out: &mut RowOut<'_, O>,
        sample_pixel: impl Fn(&Kernel<T>, usize, usize, f64, f64, &mut [&mut [O]], usize) -> bool,
    ) {
        // Include stored masks/cutlines as well as nodata, but skip the all-band
        // hot-loop check when this chunk has no validity planes.
        let global_validity = self.global_validity && k.src.valid.iter().any(Option::is_some);
        // With one band, the unified check below already tests the band's own validity.
        let all_bands = global_validity && !(self.unified_center && self.bands == 1);
        let (scales, centres) = scales.map_or((None, None), |s| (Some(s.of), s.centres));
        let CornerRow { x: mut xs, y: mut ys, ok } = centres.unwrap_or_else(|| self.centre_row(c.dx, c.dy + row, c.dw));
        let (sxo, syo, sw, sh) = (c.sx as f64, c.sy as f64, c.sw as f64, c.sh as f64);
        let wrap = self.source_wrap();
        let bounds = if self.grid_invariant { (0, 0, self.src_w, self.src_h) } else { (c.sx, c.sy, c.sw, c.sh) };
        {
            let y = row as f64 + 0.5 + c.dy as f64;
            // Within a guessed window, a point this far from its sides reads nothing outside it
            // ([`Self::tap_box`]): only the others are checked.
            let margin = if self.guessed {
                let least = scales.iter().flatten().fold(1.0f64, |least, s| least.min(s.0).min(s.1));
                (self.resampling.radius() as f64 / least).ceil() + 2.0
            } else {
                0.0
            };
            // Without shared masks, alpha, density or tests over all bands, a point inside the window
            // on the first try needs few of the general loop's checks: `source_point` would return
            // it unchanged (no retry, no longitude shift), so it is sampled here as the general loop
            // samples it, with its own scales where it has them. The centre's validity is tested,
            // and the written pixels are recorded, here too.
            // `warp_chunk` takes the validity planes from most windows without invalid pixels (not
            // from those of area-based methods, nor those with a negative zero): without planes,
            // `unified_center` tests nothing.
            let lean = !all_bands
                && k.src.shared_valid.is_none()
                && k.src.alpha_valid.is_none()
                && !sink.avoid_all_nodata
                && out.dst_density.is_none()
                && !wrap.global;
            #[cfg(test)]
            let lean = lean && !GENERAL_ROWS.load(Ordering::Relaxed);
            let test_center = self.unified_center && k.src.valid.first().is_some_and(Option::is_some);
            let (bx, by, bw, bh) = (bounds.0 as f64, bounds.1 as f64, bounds.2 as f64, bounds.3 as f64);
            // The two limits on each side, merged: `a >= lo1 && a >= lo2` is `a >= lo1.max(lo2)`.
            let (x_lo, y_lo) = (bx.max(sxo + margin), by.max(syo + margin));
            let (x_hi, y_hi) = ((bx + bw).min(sxo + sw - margin), (by + bh).min(syo + sh - margin));
            // The kernel of each pixel's own scales, one for the row: rescaled for each pixel.
            let src_w = self.src_w as f64;
            let mut local = scales.as_ref().map(|_| {
                let mut local = Kernel::new(k.src, *c, 1.0, 1.0, self.resampling);
                (local.periodic_x, local.has_alpha, local.seq_accum) = (k.periodic_x, k.has_alpha, k.seq_accum);
                local.gdal_lanczos = k.gdal_lanczos;
                local
            });
            for i in 0..c.dw {
                if lean {
                    let (px, py) = (xs[i], ys[i]);
                    if ok[i]
                        && px >= x_lo
                        && py >= y_lo
                        && px + 1e-10 <= x_hi
                        && py + 1e-10 <= y_hi
                        // `source_point` shifts x >= src_w regionally; `1e-10` vanishes past 2^20.
                        && px < src_w
                    {
                        // `px >= x_lo >= 0` and `px < src_w`: `as i64` equals `as usize` here, in fewer instructions.
                        let ix = ((px + 1e-10) as i64 as usize - c.sx).min(c.sw - 1);
                        let iy = ((py + 1e-10) as i64 as usize - c.sy).min(c.sh - 1);
                        if test_center && !k.valid(0, ix, iy) {
                            continue;
                        }
                        let k = if let (Some(scales), Some(local)) = (&scales, &mut local) {
                            local.rescale(scales[i].0, scales[i].1);
                            &*local
                        } else {
                            k
                        };
                        let found = sample_pixel(k, ix, iy, px - sxo, py - syo, &mut out.bands, i);
                        if found && let Some(w) = &mut out.written {
                            w[i] = true;
                        }
                        #[cfg(test)]
                        LEAN_PIXELS.fetch_add(1, Ordering::Relaxed);
                        #[cfg(test)]
                        if scales.is_some() {
                            LEAN_RESCALED_PIXELS.fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    }
                }
                let point = ok[i].then_some((xs[i], ys[i]));
                let Some((px, py)) = self.source_point(wrap, point, i as f64 + 0.5 + c.dx as f64, y, bounds) else {
                    continue;
                };
                (xs[i], ys[i]) = (px, py);
                if self.guessed && !(px >= sxo + margin && py >= syo + margin && px <= sxo + sw - margin && py <= syo + sh - margin) {
                    self.check_taps(c, (px, py), scales.as_ref().map(|s| s[i]).or(k.tap_scales));
                }
                if px < sxo || py < syo || px + 1e-10 > sxo + sw || py + 1e-10 > syo + sh {
                    continue;
                }
                let mut ix = (xs[i] + 1e-10) as usize - c.sx;
                let mut iy = (ys[i] + 1e-10) as usize - c.sy;
                if ix == c.sw {
                    ix -= 1;
                }
                if iy == c.sh {
                    iy -= 1;
                }
                // GWKGeneralCaseThread() and the other kernels: with a unified source mask, a
                // pixel whose source pixel is invalid is left alone; with per-band masks and the
                // shared validity of `UNIFIED_SRC_NODATA=PARTIAL`, one whose every band is invalid.
                if k.src.shared_valid.or(k.src.alpha_valid).is_some_and(|m| !m[k.index(ix, iy)])
                    || (self.unified_center && !k.valid(0, ix, iy))
                    || (all_bands && (0..self.bands).all(|b| !k.valid(b, ix, iy)))
                {
                    continue;
                }
                let (fx, fy) = (xs[i] - sxo, ys[i] - syo);
                let k = if let (Some(scales), Some(local)) = (&scales, &mut local) {
                    local.rescale(scales[i].0, scales[i].1);
                    &*local
                } else {
                    k
                };
                let found = sample_pixel(k, ix, iy, fx, fy, &mut out.bands, i);
                if found {
                    if let Some(w) = &mut out.written {
                        w[i] = true;
                    }
                    if sink.avoid_all_nodata {
                        sink.avoid_all(&mut out.bands, i);
                    }
                    if let Some(dd) = &mut out.dst_density {
                        dd[i] = 1.0f32;
                    }
                }
            }
        }
    }

    /// [`Self::warp_row_with`] when the source alpha band carries partial transparency
    /// (`pafUnifiedSrcDensity` in GDAL 3.13.3's `GWKGeneralCaseThread`): blends resampled values
    /// onto the destination using the resampled source density and updates `dst_density` from
    /// the centre source pixel's density.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn warp_row_with_density<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        k: &Kernel<T>,
        sink: &Sink,
        row: usize,
        scales: Option<RowScales>,
        out: &mut RowOut<'_, O>,
        nearest: bool,
        sample: impl Fn(&Kernel<T>, usize, usize, usize, f64, f64) -> Option<(f64, f64)>,
    ) {
        let scales = scales.map(|s| s.of);
        let global_validity = self.global_validity && k.src.valid.iter().any(Option::is_some);
        let keep = nearest && sink.keeps_source_values;
        let all_bands = global_validity && !(self.unified_center && self.bands == 1);
        let nodata: Vec<Option<f64>> = (0..self.bands).map(|b| sink.avoid_nodata.then(|| sink.nodata(b)).flatten()).collect();
        let mut xs = vec![0.0; c.dw];
        let mut ys = vec![0.0; c.dw];
        let mut ok = vec![false; c.dw];
        let (sxo, syo, sw, sh) = (c.sx as f64, c.sy as f64, c.sw as f64, c.sh as f64);
        let wrap = self.source_wrap();
        let bounds = if self.grid_invariant { (0, 0, self.src_w, self.src_h) } else { (c.sx, c.sy, c.sw, c.sh) };
        let y = row as f64 + 0.5 + c.dy as f64;
        for (i, x) in xs.iter_mut().enumerate() {
            *x = i as f64 + 0.5 + c.dx as f64;
        }
        ys.iter_mut().for_each(|v| *v = y);
        self.transform_row(&mut xs, &mut ys, &mut ok);
        for i in 0..c.dw {
            let point = ok[i].then_some((xs[i], ys[i]));
            let Some((px, py)) = self.source_point(wrap, point, i as f64 + 0.5 + c.dx as f64, y, bounds) else {
                continue;
            };
            (xs[i], ys[i]) = (px, py);
            if self.guessed {
                self.check_taps(c, (px, py), scales.as_ref().map(|s| s[i]).or(k.tap_scales));
            }
            if px < sxo || py < syo || px + 1e-10 > sxo + sw || py + 1e-10 > syo + sh {
                continue;
            }
            let mut ix = (xs[i] + 1e-10) as usize - c.sx;
            let mut iy = (ys[i] + 1e-10) as usize - c.sy;
            if ix == c.sw {
                ix -= 1;
            }
            if iy == c.sh {
                iy -= 1;
            }
            if k.src.shared_valid.or(k.src.alpha_valid).is_some_and(|m| !m[k.index(ix, iy)])
                || (self.unified_center && !k.valid(0, ix, iy))
                || (all_bands && (0..self.bands).all(|b| !k.valid(b, ix, iy)))
            {
                continue;
            }
            let center_density = k.density(ix, iy);
            if center_density < 1e-9 {
                continue;
            }
            let (fx, fy) = (xs[i] - sxo, ys[i] - syo);
            let mut local;
            let k = if let Some(scales) = &scales {
                local = Kernel::new(k.src, *c, scales[i].0, scales[i].1, self.resampling);
                local.periodic_x = k.periodic_x;
                local.has_alpha = k.has_alpha;
                local.seq_accum = k.seq_accum;
                &local
            } else {
                k
            };
            let dst_d = dst_pixel_density(sink, out, i);
            let mut found = false;
            let mut wrote = false;
            for (b, o) in out.bands.iter_mut().enumerate() {
                if let Some((v, raw_density)) = sample(k, b, ix, iy, fx, fy)
                    && raw_density > 0.0
                {
                    found = true;
                    if raw_density >= 0.0001 {
                        let df_density = raw_density.min(1.0);
                        let blended = if df_density >= 0.9999 {
                            v
                        } else {
                            let dst_w = (1.0 - df_density) * dst_d;
                            let sum_w = df_density + dst_w;
                            (v * df_density + o[i].to_f64() * dst_w) / sum_w
                        };
                        o[i] = if keep && df_density >= 0.9999 && nodata[b] != Some(blended) {
                            O::from_sink(blended)
                        } else {
                            sink.store(blended, b)
                        };
                        wrote = true;
                    }
                }
            }
            if wrote {
                if let Some(w) = &mut out.written {
                    w[i] = true;
                }
                if sink.avoid_all_nodata {
                    sink.avoid_all(&mut out.bands, i);
                }
            }
            if found
                && center_density >= 0.0001
                && let Some(dd) = &mut out.dst_density
            {
                dd[i] = 1.0f32 - (1.0f32 - center_density) * (1.0f32 - dd[i]);
            }
        }
    }

    /// Columns per longitude turn on an unrotated, affine geographic source grid.
    /// The CRS supplies its angular period, including units other than degrees.
    fn source_longitude_turn(&self) -> Option<f64> {
        let period = self.t.src_longitude_period?;
        let gt = self.t.src_gt;
        (self.t.src_gcp.is_none() && gt[2] == 0.0 && gt[4] == 0.0 && gt[1] != 0.0).then(|| period / gt[1].abs())
    }

    /// Only a source covering exactly one turn has an unambiguous periodic column grid.
    /// Regional right edges and sources covering multiple turns keep their existing rules, and
    /// so does a one-turn source without [`WarpOptions::periodic_longitude`].
    fn global_longitude_turn(&self) -> Option<f64> {
        if !self.periodic_longitude {
            return None;
        }
        self.source_longitude_turn().filter(|turn| turn.is_finite() && *turn > 0.0 && (self.src_w as f64 - turn).abs() <= turn * 1e-10)
    }

    /// Columns per turn of a source whose chunks across the longitude cut take the arc that their
    /// samples span there for their 3.12 kernel scale ([`Self::estimate_source_window`]): a
    /// periodic source covering one turn, or a regional source narrower than a turn. A source
    /// covering one turn without [`WarpOptions::periodic_longitude`] keeps the span between its
    /// stored edges.
    fn arc_turn(&self) -> Option<f64> {
        self.global_longitude_turn().or_else(|| self.longitude_turn().filter(|turn| (self.src_w as f64) < turn * (1.0 - 1e-10)))
    }

    /// Geographic footprints may use equivalent longitude numberings even without a CRS change.
    fn longitude_turn(&self) -> Option<f64> {
        self.source_longitude_turn()
            .filter(|turn| turn.is_finite() && *turn > 0.0 && (self.t.ct.is_some() || self.src_w as f64 <= turn * (1.0 + 1e-10)))
    }

    /// Columns per turn of longitude of a projected source ([`GenImgProj::src_world_width`]), when
    /// a footprint `span` columns wide may hold the jump at the edge of its world: more than half a
    /// turn. [`Self::unwrap_longitudes`] tells it from a pixel as wide.
    fn world_turn(&self, span: f64) -> Option<f64> {
        let gt = self.t.src_gt;
        if gt[1] == 0.0 || gt[2] != 0.0 || gt[4] != 0.0 {
            return None;
        }
        self.t.src_world_width().map(|width| width / gt[1].abs()).filter(|turn| span > turn / 2.0)
    }

    /// Bounds equivalent longitude images, retaining a single image's off-source margins
    /// for filter scales and covering both stored edges when multiple images intersect.
    fn wrap_source_bounds(&self, left: f64, right: f64) -> (f64, f64) {
        if !left.is_finite() || !right.is_finite() || right < left {
            return (left, right);
        }
        let width = self.src_w as f64;
        let span = right - left;
        if self.global_longitude_turn().is_some() {
            let start = left.rem_euclid(width);
            return if span >= width || start + span > width { (0.0, width) } else { (start, start + span) };
        }
        let Some(turn) = self.longitude_turn().filter(|turn| width <= *turn) else { return (left, right) };
        let (first, last) = if span > 0.0 {
            ((-right / turn).floor() + 1.0, ((width - left) / turn).ceil() - 1.0)
        } else {
            ((-left / turn).ceil(), ((width - left) / turn).ceil() - 1.0)
        };
        if !first.is_finite() || !last.is_finite() || first > last {
            return (left, right);
        }
        if first == last {
            // Keep the entire translated interval, including its off-source margins:
            // those margins determine chunk-dependent filter scales.
            let shift = first * turn;
            (left + shift, right + shift)
        } else {
            // Images intersect both stored edges; a contiguous read must cover both.
            (0.0, width)
        }
    }

    /// Moves the source columns `xs` of an output pixel's footprint corners by whole turns of
    /// longitude (`turn` columns each), so that the footprint does not cross the source's
    /// longitude cut, and returns whether any moved. A large span alone is ambiguous: a coarse
    /// pixel can span up to a whole turn too. Only corners over half a turn from its exact
    /// centre (`centre`, in output pixels) are moved toward it. A corner exactly on the meridian
    /// can put the centre inside the original long-way-round span, so containment alone does
    /// not establish continuity. A proposed wrap must narrow the span and still contain the
    /// centre, or the original coarse footprint is retained.
    fn unwrap_longitudes(&self, xs: &mut [f64], turn: f64, (dx, dy): (f64, f64)) -> bool {
        let (low, high) = xs.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), x| (lo.min(*x), hi.max(*x)));
        let mut moved = false;
        if high - low > turn / 2.0
            && high - low <= turn * (1.0 + 1e-10)
            && let Some((middle, _)) = self.t.point(true, dx, dy)
            && middle.is_finite()
        {
            let shift = |x: f64| {
                let delta = x - middle;
                if delta.abs() > turn / 2.0 + 1e-7 { x - (delta / turn).round() * turn } else { x }
            };
            let (new_low, new_high) =
                xs.iter().map(|x| shift(*x)).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), x| (lo.min(x), hi.max(x)));
            if new_high - new_low < high - low && middle >= new_low - 1e-7 && middle <= new_high + 1e-7 {
                for x in xs {
                    let candidate = shift(*x);
                    moved |= candidate != *x;
                    *x = candidate;
                }
            }
        }
        moved
    }

    /// The moves along x, in source columns, that place the footprint of the output pixel whose
    /// centre is `centre` (whose corners' source columns are `xs`) on the source, for the area
    /// methods and `sum` to take the source inside each. Where the footprint can cross the
    /// source's longitude cut ([`Self::longitude_turn`]), `xs` are first made continuous across
    /// it ([`Self::unwrap_longitudes`]). A footprint across the cut is then moved by each whole
    /// number of turns that makes it meet the source's columns. As it spans less than a turn, at
    /// most two do on a source no wider than a turn: two when it meets the source on both sides
    /// of the cut, as near both edges of a source of every longitude, one when it meets it on one
    /// side, and none when it lies beside it. A source wider than a turn holds some longitudes
    /// twice: the placement covering the most of the footprint comes first, then another
    /// placement if needed. Consumers clip the second with [`Self::footprint_clip`] so no
    /// longitude is counted twice. Full-turn sources also move continuous footprints across
    /// their stored edge, including a cut at zero longitude and warps within the source CRS.
    /// Regional sources also take equivalent continuous footprints; wider sources retain their
    /// existing rules for continuous footprints. A projected source is cut likewise at the edge of
    /// its world ([`Self::world_turn`]); its continuous footprints stay where they are.
    fn footprint_moves(&self, xs: &mut [f64], centre: (f64, f64)) -> [Option<f64>; 2] {
        let span = || {
            let (lo, hi) = xs.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), x| (lo.min(*x), hi.max(*x)));
            hi - lo
        };
        let Some(turn) = self.longitude_turn().or_else(|| self.world_turn(span())) else {
            return [Some(0.0), None];
        };
        // A projected source's footprint moves only when the edge of the world crosses it.
        if !self.unwrap_longitudes(xs, turn, centre) && (self.longitude_turn().is_none() || self.src_w as f64 > turn * (1.0 + 1e-10)) {
            return [Some(0.0), None];
        }
        let w = self.src_w as f64;
        let (x0, x1) = xs.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), x| (lo.min(*x), hi.max(*x)));
        // A footprint without width meets the column it lies on, each holding its left edge.
        let meets = |s: f64| x0 + s < w && (x1 + s > 0.0 || (x0 == x1 && x0 + s >= 0.0));
        // The moves that meet the source, of the three that can: the first leaves the footprint
        // no further east than the source's first column, and the footprint, made continuous,
        // spans less than a turn.
        let first = (-x1 / turn).floor() as i64;
        let meeting = (first..first.saturating_add(3)).map(|k| k as f64 * turn).filter(|s| meets(*s));
        if w > turn * (1.0 + 1e-10) {
            let on = |s: f64| (x1 + s).min(w) - (x0 + s).max(0.0);
            let best = meeting.clone().reduce(|b, s| if on(s) > on(b) || (on(s) == on(b) && s.abs() < b.abs()) { s } else { b });
            let best = best.unwrap_or(0.0);
            let extra = (on(best) < x1 - x0)
                .then(|| {
                    meeting.clone().find(|s| {
                        let (left, right) = self.footprint_clip(*s, best);
                        *s != best && (x1 + s).min(right) > (x0 + s).max(left)
                    })
                })
                .flatten();
            return [Some(best), extra];
        }
        debug_assert!(meeting.clone().count() <= 2, "a footprint across the cut meets a source no wider than a turn at most twice");
        let mut moves = [None; 2];
        for (slot, s) in moves.iter_mut().zip(meeting) {
            *slot = Some(s);
        }
        if moves[0].is_none() {
            moves[0] = Some(0.0);
        }
        moves
    }

    /// Source columns owned by a placement, excluding longitudes held by the first placement.
    /// On a source no wider than a turn the placements already have disjoint coverage.
    fn footprint_clip(&self, shift: f64, first: f64) -> (f64, f64) {
        let width = self.src_w as f64;
        if shift > first {
            (0.0, width.min(shift - first))
        } else if shift < first {
            ((width + shift - first).max(0.0), width)
        } else {
            (f64::NEG_INFINITY, f64::INFINITY)
        }
    }

    /// How far past a source pixel's edge, in source pixels, rounding alone can put an output
    /// pixel's edge that lies on it: the area methods take a footprint reaching no further into a
    /// pixel as not reaching it. GDAL (3.13.3) allows 1e-10 whatever the grid, less than the
    /// rounding of 0.1 m pixels at UTM coordinates; here that is the least allowed. An edge goes
    /// from the output grid to georeferenced coordinates and on to source pixels, each step
    /// rounding terms as large as the coordinates in pixels.
    fn area_tolerance(&self) -> f64 {
        *self.area_tolerance.get_or_init(|| self.find_area_tolerance())
    }

    fn find_area_tolerance(&self) -> f64 {
        if self.t.src_gcp.is_some() {
            return AREA_TOLERANCE;
        }
        let (w, h) = (self.src_w as f64, self.src_h as f64);
        let corners = [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)].map(|(c, r)| apply_gt(&self.t.src_gt, c, r));
        // An output grid's origin far from the source rounds more than the source's coordinates.
        // In another CRS its size says nothing in source pixels; what the change of CRS gives is
        // rounded as the source's coordinates are.
        let origin = self.t.ct.is_none().then_some((self.t.dst_gt[0], self.t.dst_gt[3]));
        let (x, y) = corners.into_iter().chain(origin).fold((0.0f64, 0.0f64), |(x, y), p| (x.max(p.0.abs()), y.max(p.1.abs())));
        let g = &self.t.src_inv;
        let terms = |k: usize| g[k].abs() + g[k + 1].abs() * x + g[k + 2].abs() * y;
        // At most three units of rounding in terms of half this size, and room to spare. The
        // upper limit keeps coordinates too coarse for their pixels from dropping parts that count.
        (4.0 * f64::EPSILON * terms(0).max(terms(3))).clamp(AREA_TOLERANCE, 1e-4)
    }

    /// The area-based methods other than `sum` (average, mode, min, max, quantiles, RMS): each
    /// output pixel summarizes the source inside both its footprint and the chunk's source window,
    /// each source pixel weighed by its part inside them.
    fn warp_area_row<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        k: &Kernel<T>,
        sink: &Sink,
        row: usize,
        out: &mut RowOut<'_, O>,
    ) {
        if self.longitude_turn().is_some() && self.t.ct.is_some() {
            return self.warp_angular_area_row(c, k, sink, row, out);
        }
        let n = c.dw;
        let (mut x1, mut y1, mut o1) = (vec![0.0; n], vec![0.0; n], vec![false; n]);
        let (mut x2, mut y2, mut o2) = (vec![0.0; n], vec![0.0; n], vec![false; n]);
        let (sxo, syo, sw, sh) = (c.sx as f64, c.sy as f64, c.sw as f64, c.sh as f64);
        let mut values: Vec<(f64, f64)> = Vec::new();
        let tolerance = self.area_tolerance();
        {
            for i in 0..n {
                x1[i] = (i + c.dx) as f64;
                y1[i] = (row + c.dy) as f64;
                x2[i] = (i + c.dx) as f64 + 1.0;
                y2[i] = (row + c.dy) as f64 + 1.0;
            }
            self.transform_row(&mut x1, &mut y1, &mut o1);
            self.transform_row(&mut x2, &mut y2, &mut o2);
            for i in 0..n {
                let (ax, bx, mut ay, mut by) = (x1[i], x2[i], y1[i], y2[i]);
                // A corner that could not be transformed, or not to a finite position, leaves the
                // pixel alone. The others may lie far beyond the window, as those of a pixel larger
                // than the source do.
                if !(o1[i] && o2[i] && [ax, bx, ay, by].iter().all(|v| v.is_finite())) {
                    continue;
                }
                let mut xs = [ax, bx];
                let moves = self.footprint_moves(&mut xs, ((i + c.dx) as f64 + 0.5, (row + c.dy) as f64 + 0.5));
                let (ax, bx) = (xs[0].min(xs[1]), xs[0].max(xs[1]));
                if ay > by {
                    std::mem::swap(&mut ay, &mut by);
                }
                // A footprint that does not meet the window, as one beside it does, leaves the pixel
                // alone. Of the others, the part inside the window counts; one without width or
                // height takes the source pixel it lies on, each pixel holding its left and top
                // edges: on the window's left or top edge, its first column or row; on its right or
                // bottom edge, none. A footprint across the source's longitude cut counts on both
                // of its sides ([`Self::footprint_moves`]).
                let (ex, ey) = (edge_tolerance(bx - ax, tolerance), edge_tolerance(by - ay, tolerance));
                let meets = |lo: f64, hi: f64, size: f64, e: f64| lo < size - e && (hi > e || (hi - lo <= e && lo > -e));
                let (fy0, fy1) = (ay - syo, by - syo);
                if !meets(fy0, fy1, sh, ey) {
                    continue;
                }
                // Each part's columns, and its bounds along x.
                let (mut parts, mut count) = ([(0, 0, 0.0, 0.0); 2], 0);
                for s in moves.into_iter().flatten() {
                    let (left, right) = self.footprint_clip(s, moves[0].unwrap());
                    let (fx0, fx1) = ((ax + s).max(left) - sxo, (bx + s).min(right) - sxo);
                    if fx0 > fx1 {
                        continue;
                    }
                    if !meets(fx0, fx1, sw, ex) {
                        continue;
                    }
                    let (xmin, xmax) = (fx0.max(0.0), fx1.min(sw));
                    let ix0 = (xmin + ex).floor().max(0.0) as usize;
                    let mut ix1 = ((xmax - ex).ceil().max(0.0) as usize).min(c.sw);
                    if ix0 == ix1 && ix1 < c.sw {
                        ix1 += 1;
                    }
                    parts[count] = (ix0, ix1, xmin, xmax);
                    count += 1;
                }
                // Ownership is decided in placement order; mode ties use source-column order.
                parts[..count].sort_unstable_by_key(|part| part.0);
                let parts = &parts[..count];
                if parts.is_empty() {
                    continue;
                }
                // The weights of a footprint in two parts add up across them, so that a part of one
                // column weighs the width it covers, as each column of a wider part weighs its
                // overlap. A footprint in one part weighs its pixels against each other only, and
                // a column of its own weighs 1, as one without width does.
                let split = parts.len() == 2;
                let (ymin, ymax) = (fy0.max(0.0), fy1.min(sh));
                let iy0 = (ymin + ey).floor().max(0.0) as usize;
                let mut iy1 = ((ymax - ey).ceil().max(0.0) as usize).min(c.sh);
                if iy0 == iy1 && iy1 < c.sh {
                    iy1 += 1;
                }
                let wy = |y: usize| {
                    if y == iy0 {
                        if iy0 + 1 == iy1 { 1.0 } else { 1.0 - (ymin - iy0 as f64) }
                    } else if y + 1 == iy1 {
                        1.0 - (iy1 as f64 - ymax)
                    } else {
                        1.0
                    }
                };
                let wx = |(ix0, ix1, xmin, xmax): (usize, usize, f64, f64), x: usize, w: f64| {
                    if x == ix0 {
                        if ix0 + 1 != ix1 {
                            w * (1.0 - (xmin - ix0 as f64))
                        } else if split {
                            w * (xmax - xmin)
                        } else {
                            w
                        }
                    } else if x + 1 == ix1 {
                        w * (1.0 - (ix1 as f64 - xmax))
                    } else {
                        w
                    }
                };
                let mut found = false;
                if let &[part] = parts
                    && self.resampling == Resampling::Average
                {
                    for (b, o) in out.bands.iter_mut().enumerate() {
                        if let Some(mean) = k.average(b, part.0..part.1, iy0..iy1, wy, |x, w| wx(part, x, w)) {
                            o[i] = sink.store(mean, b);
                            found = true;
                        }
                    }
                    if found {
                        if let Some(w) = &mut out.written {
                            w[i] = true;
                        }
                        sink.avoid_all(&mut out.bands, i);
                        if let Some(dd) = &mut out.dst_density {
                            dd[i] = 1.0f32;
                        }
                    }
                    continue;
                }
                for (b, o) in out.bands.iter_mut().enumerate() {
                    values.clear();
                    for y in iy0..iy1 {
                        let w = wy(y);
                        for &part in parts {
                            for x in part.0..part.1 {
                                if k.valid(b, x, y) {
                                    values.push((k.value(b, x, y), wx(part, x, w)));
                                }
                            }
                        }
                    }
                    if let Some(v) = area_value(
                        self.resampling,
                        &mut values,
                        matches!(sink.out_type, DataType::U8 | DataType::I8 | DataType::U16 | DataType::I16),
                    ) {
                        o[i] = sink.store(v, b);
                        found = true;
                    }
                }
                if found {
                    if let Some(w) = &mut out.written {
                        w[i] = true;
                    }
                    sink.avoid_all(&mut out.bands, i);
                    if let Some(dd) = &mut out.dst_density {
                        dd[i] = 1.0f32;
                    }
                }
            }
        }
    }

    /// Angular source footprints use every corner and actual source-cell overlap. At a
    /// projected point pole, the incoming and outgoing edges have separate longitude limits.
    /// Reference: GDAL 3.12.1, whose pole sectors differ here by design (see docs/testing.md).
    fn warp_angular_area_row<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        k: &Kernel<T>,
        sink: &Sink,
        row: usize,
        out: &mut RowOut<'_, O>,
    ) {
        let mut scratch = CornerBatch::default();
        let top = self.sum_corners(c, row, &mut scratch);
        let bottom = self.sum_corners(c, row + 1, &mut scratch);
        let (mut areas, mut values) = (Vec::new(), Vec::new());
        for i in 0..c.dw {
            let Some(footprint) = self.angular_area_footprint(c, (&top, &bottom), i, row) else { continue };
            let mut found = false;
            for (b, o) in out.bands.iter_mut().enumerate() {
                let value = if self.resampling == Resampling::Average {
                    // Keep average streaming, as the existing rectangle fast path is:
                    // a coarse footprint must not allocate one pair per source cell.
                    let (mut total, mut mean) = (0.0, 0.0);
                    footprint.visit_area_values(k, b, &mut areas, |v, w| {
                        total += w;
                        mean += (w / total) * (v - mean);
                    });
                    (total > 0.0).then_some(mean)
                } else {
                    values.clear();
                    footprint.visit_area_values(k, b, &mut areas, |v, w| values.push((v, w)));
                    area_value(
                        self.resampling,
                        &mut values,
                        matches!(sink.out_type, DataType::U8 | DataType::I8 | DataType::U16 | DataType::I16),
                    )
                };
                if let Some(value) = value {
                    o[i] = sink.store(value, b);
                    found = true;
                }
            }
            if found {
                if let Some(w) = &mut out.written {
                    w[i] = true;
                }
                sink.avoid_all(&mut out.bands, i);
                if let Some(dd) = &mut out.dst_density {
                    dd[i] = 1.0f32;
                }
            }
        }
    }

    /// A point pole is a latitude line in angular source coordinates. Replace its
    /// arbitrary inverse longitude by both incident edges' longitude limits.
    fn angular_area_footprint(&self, c: &Chunk, (top, bottom): (&CornerRow, &CornerRow), i: usize, row: usize) -> Option<SumFootprint> {
        if !(top.ok[i] && top.ok[i + 1] && bottom.ok[i + 1] && bottom.ok[i]) {
            return None;
        }
        let q = [(top.x[i], top.y[i]), (top.x[i + 1], top.y[i + 1]), (bottom.x[i + 1], bottom.y[i + 1]), (bottom.x[i], bottom.y[i])];
        if !q.iter().all(|&(x, y)| x.is_finite() && y.is_finite()) {
            return None;
        }
        let x = (c.dx + i) as f64;
        let y = (c.dy + row) as f64;
        let corners = [(x, y), (x + 1.0, y), (x + 1.0, y + 1.0), (x, y + 1.0)];
        let mut polygon = std::array::from_fn::<_, 8, _>(|j| q[j / 2]);
        let mut split_pole = false;
        for j in 0..4 {
            let Some(pole) = self.point_pole_corner(corners[j]) else { continue };
            split_pole = true;
            let latitude = self.t.src_to_geo(pole[0], pole[1])?.1;
            for (side, neighbor) in [(0, (j + 3) % 4), (1, (j + 1) % 4)] {
                let middle = ((corners[j].0 + corners[neighbor].0) / 2.0, (corners[j].1 + corners[neighbor].1) / 2.0);
                let (sx, sy) = self.t.point(true, middle.0, middle.1)?;
                let longitude = self.t.src_to_geo(sx, sy)?.0;
                polygon[2 * j + side] = self.t.geo_to_src(longitude, latitude)?;
            }
        }
        if !polygon.iter().all(|&(x, y)| x.is_finite() && y.is_finite()) {
            return None;
        }
        let mut xs = polygon.map(|p| p.0);
        let moves = self.footprint_moves(&mut xs, (x + 0.5, y + 0.5));
        // Match the existing area-kernel boundary tolerance: a corner that close to a pixel's
        // edge cannot be told from one on it, so the areas are no less exact. Equivalent longitude
        // numberings must not create vanishing overlaps in a neighboring source cell.
        let tolerance = self.area_tolerance();
        let snap = |v: f64| if (v - v.round()).abs() <= tolerance { v.round() } else { v };
        let mut parts = moves.into_iter().flatten().filter_map(|shift| {
            let (left, right) = self.footprint_clip(shift, moves[0].unwrap());
            let points = std::array::from_fn(|j| (snap(xs[j] + shift - c.sx as f64), snap(polygon[j].1 - c.sy as f64)));
            let clip = (left - c.sx as f64, right - c.sx as f64);
            if split_pole {
                SumFootprint::new_angular_clipped(points, c.sw, c.sh, clip, tolerance)
            } else {
                SumFootprint::new_clipped(std::array::from_fn(|j| points[2 * j]), c.sw, c.sh, clip, tolerance)
            }
        });
        let mut footprint = parts.next()?;
        footprint.next = parts.next().map(Box::new);
        Some(footprint)
    }

    /// Source pole samples must collapse to the same output point, not a geographic line.
    fn point_pole_corner(&self, (x, y): (f64, f64)) -> Option<[f64; 4]> {
        const EPS: f64 = 1e-7;
        self.poles().iter().find_map(|pole| {
            let first = *pole.first()?;
            ((x - first[2]).hypot(y - first[3]) <= EPS && pole.iter().all(|p| (p[2] - first[2]).hypot(p[3] - first[3]) <= EPS))
                .then_some(first)
        })
    }

    /// The corners of a chunk's output pixels along its row `y` of corners (from its top edge), on
    /// the source grid. Each is transformed exactly: interpolated along the row, a corner would lie
    /// on a chord of the curve the row follows on the source grid, by up to the error threshold
    /// and on the same side along the whole row, which moves the footprints and the total. The
    /// corners are taken in batches of the whole grid's, the `SUM_CORNER_BATCH` columns from a
    /// multiple of that number, which a transformer that does not transform each point alone
    /// transforms together, so that the chunks (or regions) sharing a corner agree on it; of a
    /// batch, only the chunk's corners are computed otherwise. `scratch` holds a batch's points,
    /// for the rows of corners of a group of rows to share.
    fn sum_corners(&self, c: &Chunk, y: usize, scratch: &mut CornerBatch) -> CornerRow {
        self.sum_corner_row(c.dx, c.dy + y, c.dw, scratch)
    }

    fn sum_corner_row(&self, dx: usize, y: usize, n: usize, scratch: &mut CornerBatch) -> CornerRow {
        const BATCH: usize = SUM_CORNER_BATCH;
        let mut row = CornerRow { x: Vec::with_capacity(n + 1), y: Vec::with_capacity(n + 1), ok: Vec::with_capacity(n + 1) };
        let CornerBatch { x: xs, y: ys, ok } = scratch;
        for batch in dx / BATCH..=(dx + n) / BATCH {
            let start = batch * BATCH;
            for (i, (x, v)) in xs.iter_mut().zip(ys.iter_mut()).enumerate() {
                (*x, *v) = ((start + i) as f64, y as f64);
            }
            // The batch's corners that the chunk needs, short of the batch's last point: that is
            // the next batch's first, which the next batch computes.
            let need = dx.max(start) - start..(dx + n).min(start + BATCH - 1) - start + 1;
            if self.t.pointwise(true) {
                self.approx.exact(true, xs, ys, ok, 0..BATCH + 1, &need);
            } else {
                // RPC/DEM transforms depend on the complete 513-point batch. Reuse that exact
                // batch across narrow chunks, with a fixed bound (~560 KiB of sample storage).
                let hit = {
                    let mut cache = self.t.sum_batches.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(i) = cache.iter().position(|(b, r, _)| *b == batch && *r == y) {
                        let entry = cache.remove(i).unwrap();
                        xs.copy_from_slice(&entry.2.x);
                        ys.copy_from_slice(&entry.2.y);
                        ok.copy_from_slice(&entry.2.ok);
                        cache.push_back(entry);
                        true
                    } else {
                        false
                    }
                };
                if !hit {
                    // Transform without the cache lock so Rayon row groups remain parallel.
                    self.approx.exact(true, xs, ys, ok, 0..BATCH + 1, &need);
                    let mut cache = self.t.sum_batches.lock().unwrap_or_else(|e| e.into_inner());
                    // A racing worker may have inserted this deterministic batch meanwhile.
                    if !cache.iter().any(|(b, r, _)| *b == batch && *r == y) {
                        if cache.len() == 64 {
                            cache.pop_front();
                        }
                        cache.push_back((batch, y, CornerRow { x: xs.clone(), y: ys.clone(), ok: ok.clone() }));
                    }
                }
            }
            row.x.extend_from_slice(&xs[need.clone()]);
            row.y.extend_from_slice(&ys[need.clone()]);
            row.ok.extend_from_slice(&ok[need]);
        }
        row
    }

    /// `sum`: each output pixel is the sum of the valid source pixels it overlaps, each times the
    /// share of its area inside the output pixel. On the source grid, an output pixel is the
    /// quadrilateral of its four corners; neighbouring pixels share their corners, so that the
    /// output pixels tile the source and, where they cover it whole, keep its total up to
    /// rounding: floating-point rounding in a floating-point output, and in an integer one the
    /// rounding of each pixel to a whole number and its clamping to the type's range. The source
    /// is the level the warp reads; a pixel of an overview counts for the full-resolution pixels
    /// it stands for (`sum_scale`), so that the total is an estimate of the full resolution's. A
    /// pixel that overlaps no valid source pixel is left as it is.
    fn warp_sum_row<T: crate::pixel::Pixel, O: WarpOut>(
        &self,
        c: &Chunk,
        k: &Kernel<T>,
        sink: &Sink,
        (top, bottom): (&CornerRow, &CornerRow),
        row: usize,
        out: &mut RowOut<'_, O>,
    ) {
        let (mut areas, mut sums) = (Vec::new(), vec![SumAcc::default(); out.bands.len()]);
        for i in 0..c.dw {
            let Some(footprint) = self.sum_footprint(c, (top, bottom), i, row) else {
                continue;
            };
            sums.fill(SumAcc::default());
            footprint.add(k, footprint.rows, &mut areas, &mut sums);
            let density = if out.dst_density.is_some() && k.src.density.is_some() {
                let mut acc = (0.0, 0.0);
                footprint.add_density(k, footprint.rows, &mut areas, &mut acc);
                if acc.1 > 0.0 { (acc.0 / acc.1) as f32 } else { 1.0f32 }
            } else {
                1.0f32
            };
            self.store_sums(sink, &sums, density, out, i);
        }
    }

    /// The footprint on a chunk's source window of pixel `i` of the chunk's row `row`, whose
    /// corners are along `top` and `bottom` ([`Self::sum_corners`]); None for a pixel left alone.
    /// A footprint across the source's longitude cut holds its parts on both sides of it
    /// ([`Self::footprint_moves`]).
    fn sum_footprint(&self, c: &Chunk, (top, bottom): (&CornerRow, &CornerRow), i: usize, row: usize) -> Option<SumFootprint> {
        if !(top.ok[i] && top.ok[i + 1] && bottom.ok[i + 1] && bottom.ok[i]) {
            return None;
        }
        let (sxo, syo) = (c.sx as f64, c.sy as f64);
        // The quadrilateral, corner after corner, on the source grid.
        let mut xs = [top.x[i], top.x[i + 1], bottom.x[i + 1], bottom.x[i]];
        let ys = [top.y[i], top.y[i + 1], bottom.y[i + 1], bottom.y[i]];
        // A corner that is not a finite number leaves the pixel alone. The others may lie far
        // beyond the window, as those of a pixel much larger than the source do: only the
        // window's pixels within the quadrilateral's bounds are visited.
        if !xs.iter().chain(&ys).all(|v| v.is_finite()) {
            return None;
        }
        let moves = self.footprint_moves(&mut xs, ((c.dx + i) as f64 + 0.5, (c.dy + row) as f64 + 0.5));
        let tolerance = self.area_tolerance();
        // In the pixels of the chunk's source window.
        let mut parts = moves.into_iter().flatten().filter_map(|s| {
            let (left, right) = self.footprint_clip(s, moves[0].unwrap());
            SumFootprint::new_clipped(
                std::array::from_fn(|j| (xs[j] + s - sxo, ys[j] - syo)),
                c.sw,
                c.sh,
                (left - sxo, right - sxo),
                tolerance,
            )
        });
        let mut footprint = parts.next()?;
        footprint.next = parts.next().map(Box::new);
        Some(footprint)
    }

    /// Stores the sums of pixel `i` of a row, one per band, each with its resampled density and
    /// whether a valid source pixel was added ([`SumFootprint::add`]): partially transparent sums
    /// are composited over existing destination values before updating destination alpha, while
    /// opaque sums replace destination directly and pixels with no valid contribution are left as is.
    fn store_sums<O: WarpOut>(&self, sink: &Sink, sums: &[SumAcc], density: f32, out: &mut RowOut<'_, O>, i: usize) {
        let dst_d = dst_pixel_density(sink, out, i);
        let mut found = false;
        let mut wrote = false;
        for (b, (o, acc)) in out.bands.iter_mut().zip(sums).enumerate() {
            if acc.any {
                let raw_density = acc.density();
                if raw_density > 0.0 {
                    found = true;
                    if raw_density >= 0.0001 {
                        let v = acc.sum * self.sum_scale;
                        let df_density = raw_density.min(1.0);
                        let blended = if df_density >= 0.9999 {
                            v
                        } else {
                            let dst_w = (1.0 - df_density) * dst_d;
                            let sum_w = df_density + dst_w;
                            (v * df_density + o[i].to_f64() * dst_w) / sum_w
                        };
                        o[i] = sink.store(blended, b);
                        wrote = true;
                    }
                }
            }
        }
        if wrote {
            if let Some(w) = &mut out.written {
                w[i] = true;
            }
            sink.avoid_all(&mut out.bands, i);
        }
        if found
            && density >= 0.0001
            && let Some(dd) = &mut out.dst_density
        {
            dd[i] = 1.0f32 - (1.0f32 - density) * (1.0f32 - dd[i]);
        }
    }

    /// The rows of a `sum` chunk's source window that a read holds at once: the whole window when
    /// its working memory (including source/conversion buffers) fits the limit, else a strip of
    /// as many rows as fit, at least one. Only a chunk of at most 2 x 2 pixels, which [`Self::collect_chunks`]
    /// does not split, can exceed the limit.
    fn sum_strip_rows(&self, c: &Chunk) -> usize {
        let source_row = self.working_memory(c.sw, 1, 0, 0);
        let output = self.working_memory(0, 0, c.dw, c.dh);
        if self.resampling != Resampling::Sum || self.copies_pixels() || source_row * c.sh as f64 + output <= self.memory_limit {
            return c.sh;
        }
        // Chunk collection uses the same source/conversion footprint, so only the minimum
        // unsplittable output chunk can require strips and per-output-pixel accumulators.
        debug_assert!(c.dw <= 2 && c.dh <= 2);
        let rows = (self.memory_limit - output) / source_row;
        (rows.floor() as usize).clamp(1, c.sh)
    }

    /// A `sum` chunk to sum a strip of its source window at a time ([`Self::add_sum_strip`]).
    fn sum_strips(&self, c: &Chunk) -> SumStrips {
        let mut batch = CornerBatch::default();
        let mut top = self.sum_corners(c, 0, &mut batch);
        let mut footprints = Vec::with_capacity(c.dw * c.dh);
        for y in 0..c.dh {
            let bottom = self.sum_corners(c, y + 1, &mut batch);
            footprints.extend((0..c.dw).map(|i| self.sum_footprint(c, (&top, &bottom), i, y)));
            top = bottom;
        }
        let density = (self.dst_has_alpha && self.src_has_alpha).then(|| vec![(0.0, 0.0); footprints.len()]);
        SumStrips { sums: vec![SumAcc::default(); footprints.len() * self.bands], density, footprints }
    }

    /// Sums a `sum` chunk from its source window, read `strip` rows at a time by `read`: each strip
    /// is summed while the next one is read, so that two strips are held at most.
    fn sum_in_strips(
        &self,
        c: &Chunk,
        strip: usize,
        data_src: &[usize],
        cancel: Option<&Cancellation>,
        progress: Option<ChunkProgress<'_>>,
        mut read: impl FnMut(crate::Window) -> Result<Strip>,
    ) -> Result<SumStrips> {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        let mut sums = self.sum_strips(c);
        let window = |r0: usize| crate::Window::new(c.sx, c.sy + r0, c.sw, strip.min(c.sh - r0));
        let (mut r0, mut current) = (0, read(window(0))?);
        loop {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            let rows = (r0, r0 + strip.min(c.sh - r0));
            if rows.1 == c.sh {
                self.add_strip(c, &current, data_src, rows, &mut sums, cancel);
                if let Some(cancel) = cancel {
                    cancel.check()?;
                }
                return Ok(sums);
            }
            let next = alongside(
                || self.add_strip(c, &current, data_src, rows, &mut sums, cancel),
                || {
                    if let Some(cancel) = cancel {
                        cancel.check()?;
                    }
                    read(window(rows.1))
                },
            )?;
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            if let Some(cp) = progress {
                cp.report_rows(rows.1, c.sh)?;
            }
            (r0, current) = (rows.1, next);
        }
    }

    /// Adds a strip of a `sum` chunk's source window, its rows `rows`, to the chunk's sums.
    fn add_strip(
        &self,
        c: &Chunk,
        strip: &Strip,
        data_src: &[usize],
        rows: (usize, usize),
        sums: &mut SumStrips,
        cancel: Option<&Cancellation>,
    ) {
        if cancel.is_some_and(Cancellation::is_cancelled) {
            return;
        }
        let sn = c.sw * (rows.1 - rows.0);
        crate::pixel::with_data!(&strip.data.raster.data, v => {
            let typed: Vec<&[_]> = data_src.iter().map(|&sb| &v[sb * sn..(sb + 1) * sn]).collect();
            let part = SrcData {
                bands: &typed,
                valid: &strip.valid,
                density: strip.density.as_deref(),
                alpha_valid: strip.alpha_valid.as_deref(),
                shared_valid: strip.shared_valid.as_deref(),
                width: c.sw,
                origin: (c.sx, c.sy + rows.0),
            };
            self.add_sum_strip(c, &part, rows, sums, cancel);
        });
    }

    /// Adds the rows `rows` of a `sum` chunk's source window, whose pixels `src` holds, to the
    /// sums of the chunk's pixels: each pixel's sums get the rows of its footprint in the same
    /// order as from the whole window, so that summed a strip at a time, they are the same.
    fn add_sum_strip<T: crate::pixel::Pixel>(
        &self,
        c: &Chunk,
        src: &SrcData<T>,
        rows: (usize, usize),
        strips: &mut SumStrips,
        cancel: Option<&Cancellation>,
    ) {
        let k = Kernel::new(src, *c, 1.0, 1.0, self.resampling);
        if let Some(dens) = &mut strips.density {
            let pixels: Vec<_> = strips.footprints.iter().zip(strips.sums.chunks_mut(self.bands)).zip(dens.iter_mut()).collect();
            crate::par::for_each_owned(pixels, |_, ((footprint, sums), dacc)| {
                if cancel.is_some_and(Cancellation::is_cancelled) {
                    return;
                }
                if let Some(f) = footprint {
                    let rows = (f.rows.0.max(rows.0), f.rows.1.min(rows.1));
                    if rows.0 < rows.1 {
                        let mut areas = Vec::new();
                        f.add(&k, rows, &mut areas, sums);
                        f.add_density(&k, rows, &mut areas, dacc);
                    }
                }
            });
            return;
        }
        let pixels: Vec<_> = strips.footprints.iter().zip(strips.sums.chunks_mut(self.bands)).collect();
        crate::par::for_each_owned(pixels, |_, (footprint, sums)| {
            if cancel.is_some_and(Cancellation::is_cancelled) {
                return;
            }
            if let Some(f) = footprint {
                let rows = (f.rows.0.max(rows.0), f.rows.1.min(rows.1));
                if rows.0 < rows.1 {
                    f.add(&k, rows, &mut Vec::new(), sums);
                }
            }
        });
    }

    /// Stores the sums of a `sum` chunk summed a strip at a time in the chunk's rows.
    fn store_sum_strips(&self, c: &Chunk, strips: &SumStrips, sink: &Sink, rows: Vec<RowOut>) {
        for (y, mut out) in rows.into_iter().enumerate() {
            for i in 0..c.dw {
                let p = y * c.dw + i;
                let density = strips.density.as_ref().map_or(1.0f32, |d| if d[p].1 > 0.0 { (d[p].0 / d[p].1) as f32 } else { 1.0f32 });
                self.store_sums(sink, &strips.sums[p * self.bands..(p + 1) * self.bands], density, &mut out, i);
            }
        }
    }
}

/// A strip of a chunk's source window: its pixels in the working type, and their validity.
struct Strip {
    data: RasterDataset,
    valid: Vec<Option<Vec<bool>>>,
    density: Option<Vec<f32>>,
    alpha_valid: Option<Vec<bool>>,
    shared_valid: Option<Vec<bool>>,
}

/// Destination density for partial-alpha compositing at column `i`: the explicit destination alpha
/// density when present, otherwise `0.0` for an invalid destination nodata pixel and `1.0` for a
/// valid destination pixel (GDAL 3.13.3 `GDALWarpOperation::CreateKernelMask`).
fn dst_pixel_density<O: WarpOut>(sink: &Sink, out: &RowOut<'_, O>, i: usize) -> f64 {
    if let Some(dd) = &out.dst_density {
        return dd[i] as f64;
    }
    let is_dst_nodata =
        !out.bands.is_empty() && out.bands.iter().enumerate().all(|(b, o)| sink.nodata(b).is_some_and(|nd| is_nodata(o[i].to_f64(), nd)));
    if is_dst_nodata { 0.0 } else { 1.0 }
}

/// Per-band accumulator for `sum` resampling, carrying resampled source density when source alpha
/// is active so partially transparent sums composite over existing destination pixels.
#[derive(Clone, Copy, Default)]
struct SumAcc {
    sum: f64,
    density_sum: f64,
    weight_sum: f64,
    any: bool,
}

impl SumAcc {
    fn density(self) -> f64 {
        if self.weight_sum > 0.0 { self.density_sum / self.weight_sum } else { 1.0 }
    }
}

/// Runs `background` on another thread while `foreground` runs on this one, and returns what
/// `foreground` returns; one after the other in WebAssembly.
fn alongside<R>(background: impl FnOnce() + Send, foreground: impl FnOnce() -> Result<R>) -> Result<R> {
    #[cfg(not(target_family = "wasm"))]
    {
        // Keep ownership outside the spawned closure so a failed spawn can run the same task
        // on the caller instead. A resource-constrained process still completes sequentially.
        let pending = std::sync::Mutex::new(Some(background));
        // The caller's scoped thread limit is thread-local: the background thread takes it too.
        let limit = crate::par::scoped_thread_limit();
        let run_background = || {
            let task = pending.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(task) = task {
                crate::par::with_optional_limit(limit, task);
            }
        };
        std::thread::scope(|s| {
            let running = std::thread::Builder::new().spawn_scoped(s, run_background).ok();
            if running.is_none() {
                run_background();
            }
            let result = foreground();
            if let Some(running) = running
                && let Err(panic) = running.join()
            {
                std::panic::resume_unwind(panic);
            }
            result
        })
    }
    #[cfg(target_family = "wasm")]
    {
        background();
        foreground()
    }
}

/// A `sum` chunk summed a strip of its source window at a time: the footprint of each of its
/// pixels, row after row, and their sums, band by band, with whether a valid source pixel was
/// added.
struct SumStrips {
    footprints: Vec<Option<SumFootprint>>,
    sums: Vec<SumAcc>,
    density: Option<Vec<(f64, f64)>>,
}

/// The shares of the source pixels a `sum` adds at once, at most: of an output pixel's footprint,
/// as many of its rows as this many bytes hold, at least one.
const SUM_SHARE_BYTES: usize = 8 << 20;

/// An output pixel's footprint on a chunk's source window, for a `sum`: the window's pixels within
/// the bounds of its quadrilateral, and how the share of each inside the quadrilateral is computed.
/// All the paths are exact, and compute each pixel's share alone, whichever of its rows they are
/// asked for.
struct SumFootprint {
    /// The quadrilateral's bounds, along x and along y, in the window's pixels.
    x: (f64, f64),
    y: (f64, f64),
    /// The window's pixels within the bounds.
    cols: (usize, usize),
    rows: (usize, usize),
    shares: Shares,
    /// A share no larger than this may be a sliver of rounding. A `sum` adds it, so that the total
    /// is kept, but an output pixel holding no other stays invalid; the other methods skip it.
    /// 0 when the footprint is too small to tell ([`sliver_area`]).
    sliver: f64,
    /// The footprint's part on the other side of the source's longitude cut, a whole turn of
    /// longitude along x, in the same rows ([`WarpContext::footprint_moves`]).
    next: Option<Box<SumFootprint>>,
}

/// How the shares of a [`SumFootprint`]'s pixels are computed.
enum Shares {
    /// An axis-aligned rectangle: each share is the product of the overlaps along the axes.
    Rectangle,
    /// A pixel turned by a few degrees, as a change of CRS turns it, inside the window.
    Clean(CleanBlock),
    /// A quadrilateral within 2 x 2 source pixels, inside the window: the shares, row after row.
    Block([f64; 4]),
    /// Any other quadrilateral.
    General(QuadEdges),
    /// An angular footprint with separate limits at a projected point pole.
    Angular(Box<QuadEdges<8>>),
}

impl SumFootprint {
    /// Pole-limit vertices form a polygon with up to eight corners; repeated corners
    /// contribute no edge. Reuse the quadrilateral's bounds and ownership clipping.
    fn new_angular_clipped(q: [(f64, f64); 8], sw: usize, sh: usize, clip: (f64, f64), tolerance: f64) -> Option<Self> {
        let (x0, x1, y0, y1) =
            q.iter().fold((f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY), |(x0, x1, y0, y1), &(x, y)| {
                (x0.min(x), x1.max(x), y0.min(y), y1.max(y))
            });
        let mut footprint = Self::new_clipped([(x0, y0), (x1, y0), (x1, y1), (x0, y1)], sw, sh, clip, tolerance)?;
        let (cols, rows) = (footprint.cols, footprint.rows);
        let mut edges = QuadEdges::new(&q.map(|(x, y)| (x - cols.0 as f64, y - rows.0 as f64)), cols.1 - cols.0, rows.1 - rows.0);
        for edge in edges.edges.iter_mut().flatten() {
            edge.lo = edge.lo.max(footprint.x.0 - cols.0 as f64);
            edge.hi = edge.hi.min(footprint.x.1 - cols.0 as f64);
        }
        footprint.shares = Shares::Angular(Box::new(edges));
        footprint.sliver = sliver_area(&q, (x1 - x0, y1 - y0), tolerance);
        Some(footprint)
    }

    /// Visit positive-overlap valid pixels in source-row and source-column order,
    /// preserving the existing mode tie rule across longitude-cut placements.
    fn visit_area_values<T: crate::pixel::Pixel>(&self, k: &Kernel<T>, band: usize, areas: &mut Vec<f64>, mut visit: impl FnMut(f64, f64)) {
        let mut parts = [Some(self), self.next.as_deref()];
        if parts[1].is_some_and(|next| next.cols.0 < self.cols.0) {
            parts.swap(0, 1);
        }
        for y in self.rows.0..self.rows.1 {
            for part in parts.into_iter().flatten() {
                part.shares((y, y + 1), areas);
                for (x, &weight) in (part.cols.0..part.cols.1).zip(areas.iter()) {
                    if weight > part.sliver && k.valid(band, x, y) {
                        visit(k.value(band, x, y), weight);
                    }
                }
            }
        }
    }

    /// The footprint of the quadrilateral `q`, whose corners are finite, on a window of `sw` x `sh`
    /// pixels; None when its bounds hold none of the window's pixels.
    #[cfg(test)]
    fn new(q: [(f64, f64); 4], sw: usize, sh: usize) -> Option<Self> {
        Self::new_clipped(q, sw, sh, (0.0, sw as f64), AREA_TOLERANCE)
    }

    /// Clips the quadrilateral to the placement's owned columns before computing pixel shares.
    /// `tolerance` is [`WarpContext::area_tolerance`].
    fn new_clipped(q: [(f64, f64); 4], sw: usize, sh: usize, clip: (f64, f64), tolerance: f64) -> Option<Self> {
        let (x0, x1) = q.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p.0), hi.max(p.0)));
        let unclipped = x0 >= clip.0 && x1 <= clip.1;
        let (x0, x1) = (x0.max(clip.0), x1.min(clip.1));
        if x0 >= x1 {
            return None;
        }
        let (y0, y1) = q.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p.1), hi.max(p.1)));
        let (swf, shf) = (sw as f64, sh as f64);
        let rectangle = (q[0].1 == q[1].1 && q[2].1 == q[3].1 && q[0].0 == q[3].0 && q[1].0 == q[2].0)
            || (q[0].0 == q[1].0 && q[2].0 == q[3].0 && q[0].1 == q[3].1 && q[1].1 == q[2].1);
        let sliver = sliver_area(&q, (x1 - x0, y1 - y0), tolerance);
        // The window's pixels within the quadrilateral's bounds. An edge of a rectangle (or of the
        // box around an angular footprint) that passes a pixel's edge by no more than
        // [`AREA_TOLERANCE`] does not reach the next pixel, as in the other area methods. Larger
        // slivers, and those of other quadrilaterals, are told by their area ([`sliver_area`]).
        let within = |lo: f64, hi: f64, size: f64| {
            let e = if rectangle && hi - lo > 2.0 * AREA_TOLERANCE { AREA_TOLERANCE } else { 0.0 };
            (floor_i((lo + e).clamp(0.0, size)) as usize, ceil_i((hi - e).clamp(0.0, size)) as usize)
        };
        let (cols, rows) = (within(x0, x1, swf), within(y0, y1, shf));
        if cols.0 >= cols.1 || rows.0 >= rows.1 {
            return None;
        }
        let (nx, ny) = (cols.1 - cols.0, rows.1 - rows.0);
        // The paths of a quadrilateral inside the window: a pixel turned by a few degrees, as a
        // change of CRS turns it, and one within 2 x 2 source pixels.
        let inside = unclipped && x0 >= 0.0 && y0 >= 0.0 && x1 <= swf && y1 <= shf;
        let shares = if rectangle {
            Shares::Rectangle
        } else if let Some(clean) = inside.then(|| CleanBlock::new(&q, cols, rows)).flatten() {
            Shares::Clean(clean)
        } else if inside && nx <= 2 && ny <= 2 {
            Shares::Block(block_areas(&q, cols, rows))
        } else {
            // In the block's own coordinates, as the other paths compute: the same in every
            // chunk, whichever source pixel the chunk's window starts at.
            let mut edges = QuadEdges::new(&q.map(|(x, y)| (x - cols.0 as f64, y - rows.0 as f64)), nx, ny);
            // Vertical clipping edges contribute no signed area to the x-integral. Restrict
            // the original edges instead, including a fractional first or last column.
            for edge in edges.edges.iter_mut().flatten() {
                edge.lo = edge.lo.max(x0 - cols.0 as f64);
                edge.hi = edge.hi.min(x1 - cols.0 as f64);
            }
            Shares::General(edges)
        };
        Some(Self { x: (x0, x1), y: (y0, y1), cols, rows, shares, sliver, next: None })
    }

    /// The shares of the footprint's pixels in the window's rows `rows.0..rows.1`, which are
    /// among its own, row after row in `areas`.
    fn shares(&self, rows: (usize, usize), areas: &mut Vec<f64>) {
        let (cols, nx) = (self.cols, self.cols.1 - self.cols.0);
        // The rows in the footprint's own.
        let block = (rows.0 - self.rows.0, rows.1 - self.rows.0);
        areas.clear();
        match &self.shares {
            Shares::Rectangle => {
                let ((x0, x1), (y0, y1)) = (self.x, self.y);
                for y in rows.0..rows.1 {
                    let wy = overlap(y0, y1, y);
                    areas.extend((cols.0..cols.1).map(|x| wy * overlap(x0, x1, x)));
                }
            }
            Shares::Clean(clean) => clean.areas(block, areas),
            Shares::Block(shares) => areas.extend_from_slice(&shares[block.0 * nx..block.1 * nx]),
            Shares::General(edges) => edges.areas(block, areas),
            Shares::Angular(edges) => edges.areas(block, areas),
        }
    }

    /// Adds each valid source pixel of the footprint in the window's rows `rows.0..rows.1` (which
    /// `k` holds), times its share, to its band's sum in `sums`, recording that one was added (a share
    /// larger than [`Self::sliver`]):
    /// row after row, from the left, as many rows at a time as [`SUM_SHARE_BYTES`] holds the
    /// shares of. `areas` is scratch space. A footprint in two parts takes the shares of both for
    /// those rows, and adds them a row at a time, the part it holds first, then the other: in the
    /// same order whichever rows are asked for, as the shares of a row do not depend on the rows
    /// asked for with it.
    fn add<T: crate::pixel::Pixel>(&self, k: &Kernel<T>, rows: (usize, usize), areas: &mut Vec<f64>, sums: &mut [SumAcc]) {
        let Some(next) = &self.next else {
            return self.add_part(k, rows, areas, sums);
        };
        let (nx, mx) = (self.cols.1 - self.cols.0, next.cols.1 - next.cols.0);
        let step = (SUM_SHARE_BYTES / (8 * (nx + mx))).max(1);
        let track_density = k.src.alpha_valid.is_some();
        let density = k.src.density;
        let mut others = Vec::new();
        let mut y0 = rows.0;
        while y0 < rows.1 {
            let y1 = rows.1.min(y0 + step);
            self.shares((y0, y1), areas);
            next.shares((y0, y1), &mut others);
            for (b, band) in sums.iter_mut().enumerate() {
                let (values, valid) = (k.src.bands[b], k.src.valid[b].as_deref());
                let mut acc = *band;
                for (j, y) in (y0..y1).enumerate() {
                    let parts = [
                        (self.cols.0, self.sliver, &areas[j * nx..(j + 1) * nx]),
                        (next.cols.0, next.sliver, &others[j * mx..(j + 1) * mx]),
                    ];
                    for (x, sliver, shares) in parts {
                        let start = k.index(x, y);
                        for (at, (w, v)) in (start..).zip(shares.iter().zip(&values[start..start + shares.len()])) {
                            if *w > 0.0 && valid.is_none_or(|m| m[at]) {
                                let d = density.map_or(1.0f32, |d| d[at]);
                                if d < 1e-9 {
                                    continue;
                                }
                                acc.sum += crate::pixel::Pixel::to_f64(*v) * w;
                                if track_density {
                                    acc.density_sum += d as f64 * w;
                                    acc.weight_sum += w;
                                }
                                acc.any |= *w > sliver;
                            }
                        }
                    }
                }
                *band = acc;
            }
            y0 = y1;
        }
    }

    /// [`Self::add`] for the footprint's first part alone.
    fn add_part<T: crate::pixel::Pixel>(&self, k: &Kernel<T>, rows: (usize, usize), areas: &mut Vec<f64>, sums: &mut [SumAcc]) {
        let (x, nx) = (self.cols.0, self.cols.1 - self.cols.0);
        let step = (SUM_SHARE_BYTES / (8 * nx)).max(1);
        let track_density = k.src.alpha_valid.is_some();
        let density = k.src.density;
        let mut y0 = rows.0;
        while y0 < rows.1 {
            let y1 = rows.1.min(y0 + step);
            self.shares((y0, y1), areas);
            for (b, band) in sums.iter_mut().enumerate() {
                let (values, valid) = (k.src.bands[b], k.src.valid[b].as_deref());
                // Summed here and stored once: the sums of a chunk's pixels lie side by side.
                let mut acc = *band;
                for (j, y) in (y0..y1).enumerate() {
                    // The row's pixels in the window, which hold its columns side by side.
                    let start = k.index(x, y);
                    for (at, (w, v)) in (start..).zip(areas[j * nx..(j + 1) * nx].iter().zip(&values[start..start + nx])) {
                        if *w > 0.0 && valid.is_none_or(|m| m[at]) {
                            let d = density.map_or(1.0f32, |d| d[at]);
                            if d < 1e-9 {
                                continue;
                            }
                            acc.sum += crate::pixel::Pixel::to_f64(*v) * w;
                            if track_density {
                                acc.density_sum += d as f64 * w;
                                acc.weight_sum += w;
                            }
                            acc.any |= *w > self.sliver;
                        }
                    }
                }
                *band = acc;
            }
            y0 = y1;
        }
    }

    /// Accumulates `(sum(share * src_density), sum(share))` over shared-valid (alpha, cutline, and
    /// dataset-mask) pixels in `rows`, keeping per-band nodata checks separate. For binary-alpha
    /// strips without a density plane, each valid opaque cell contributes density `1.0`.
    fn add_density<T: crate::pixel::Pixel>(&self, k: &Kernel<T>, rows: (usize, usize), areas: &mut Vec<f64>, acc: &mut (f64, f64)) {
        let density = k.src.density;
        let valid = k.src.shared_valid.or(k.src.alpha_valid);
        for part in [Some(self), self.next.as_deref()].into_iter().flatten() {
            let (x, nx) = (part.cols.0, part.cols.1 - part.cols.0);
            let step = (SUM_SHARE_BYTES / (8 * nx)).max(1);
            let mut y0 = rows.0;
            while y0 < rows.1 {
                let y1 = rows.1.min(y0 + step);
                part.shares((y0, y1), areas);
                for (j, y) in (y0..y1).enumerate() {
                    let start = k.index(x, y);
                    for (at, &w) in (start..).zip(&areas[j * nx..(j + 1) * nx]) {
                        if w > 0.0 && valid.is_none_or(|m| m[at]) {
                            let d = density.map_or(1.0f32, |d| d[at]);
                            if d < 1e-9 {
                                continue;
                            }
                            acc.0 += d as f64 * w;
                            acc.1 += w;
                        }
                    }
                }
                y0 = y1;
            }
        }
    }
}

/// The kernel scales of an output row's pixels, and their centres on the source grid when those
/// have been transformed already.
struct RowScales {
    of: Vec<(f64, f64)>,
    centres: Option<CornerRow>,
}

/// A row of output pixel corners (or centres) on the source grid, and whether each could be
/// transformed.
struct CornerRow {
    x: Vec<f64>,
    y: Vec<f64>,
    ok: Vec<bool>,
}

/// The points of a batch of corners ([`SUM_CORNER_BATCH`] columns and the next batch's first).
struct CornerBatch {
    x: Vec<f64>,
    y: Vec<f64>,
    ok: Vec<bool>,
}

impl Default for CornerBatch {
    fn default() -> Self {
        let n = SUM_CORNER_BATCH + 1;
        CornerBatch { x: vec![0.0; n], y: vec![0.0; n], ok: vec![false; n] }
    }
}

/// The batches of output pixel corners along a row that a `sum` transforms together when its
/// transformer does not transform each point alone: the corners of columns `k * SUM_CORNER_BATCH`
/// to `(k + 1) * SUM_CORNER_BATCH` of the whole output grid, whatever the chunk that needs them.
const SUM_CORNER_BATCH: usize = 512;

/// The least [`WarpContext::area_tolerance`], in source pixels: GDAL 3.13.3's.
const AREA_TOLERANCE: f64 = 1e-10;

/// The part of `tolerance` that a footprint of `length` source pixels along an axis allows: one so
/// short that the tolerance could take all of it keeps to [`AREA_TOLERANCE`].
fn edge_tolerance(length: f64, tolerance: f64) -> f64 {
    if length > 2.0 * tolerance { tolerance } else { AREA_TOLERANCE }
}

/// About the largest area that a footprint can have inside a source pixel it only reaches by
/// `tolerance`: a strip that wide along the footprint or the pixel, whichever is shorter. The
/// footprint is the polygon `q`, within bounds `width` by `height`. 0 for one so small or thin
/// that such a strip is a large part of it: its slivers cannot be told from the parts that
/// count, and count as well. Found for each output pixel, so without a root.
#[inline]
fn sliver_area(q: &[(f64, f64)], (width, height): (f64, f64), tolerance: f64) -> f64 {
    // From the first corner: far from the origin, the products would cancel.
    let from = |p: &(f64, f64)| (p.0 - q[0].0, p.1 - q[0].1);
    let twice: f64 = q[1..].windows(2).map(|p| (from(&p[0]), from(&p[1]))).map(|(a, b)| a.0 * b.1 - b.0 * a.1).sum();
    // The whole length tells how thin the footprint is: one over many pixels has a small part in each.
    let length = width + height;
    if twice.abs() > 16.0 * tolerance * length { tolerance * length.min(std::f64::consts::SQRT_2) } else { 0.0 }
}

/// The length of the interval `[lo, hi]` inside pixel `p`, `[p, p + 1]`.
fn overlap(lo: f64, hi: f64, p: usize) -> f64 {
    (hi.min(p as f64 + 1.0) - lo.max(p as f64)).max(0.0)
}

/// `x.floor()`, for a finite `x`, without the call to `floor` that targets without SSE4.1 make.
/// A value beyond ±2^62 is taken as ±2^62, so that neither the cast nor the step to the next
/// integer leaves the range of `i64`; callers clamp the result to a window far smaller.
#[inline]
fn floor_i(x: f64) -> i64 {
    super::floor_to_i64(x.clamp(-INTEGER_LIMIT, INTEGER_LIMIT))
}

/// `x.ceil()`, as [`floor_i`].
#[inline]
fn ceil_i(x: f64) -> i64 {
    let x = x.clamp(-INTEGER_LIMIT, INTEGER_LIMIT);
    let t = x as i64;
    if (t as f64) < x { t + 1 } else { t }
}

/// The magnitude [`floor_i`] and [`ceil_i`] clamp their argument to: 2^62.
const INTEGER_LIMIT: f64 = (1u64 << 62) as f64;

/// The area of the quadrilateral `q` inside each pixel of a block of at most 2 × 2 pixels
/// (`cols` × `rows`) that holds it whole, row after row (the first `cols × rows` values): from the
/// areas of the quadrilateral, of its part left of the block's middle column line, of its part
/// above the block's middle row line, and of its part in both, the top left pixel holds the last,
/// the top right and the bottom left the differences, the bottom right the rest. Each of those
/// areas is `∮ y dx` along the boundary of the part (`∮ min(y, 1) dx` for a part above `y = 1`), to
/// which the stretch along the middle column line adds nothing.
fn block_areas(q: &[(f64, f64); 4], cols: (usize, usize), rows: (usize, usize)) -> [f64; 4] {
    // `∫ min(y, 1) dx` along the segment from `a` to `b`.
    let below_one = |a: (f64, f64), b: (f64, f64)| match (a.1 <= 1.0, b.1 <= 1.0) {
        (true, true) => 0.5 * (b.0 - a.0) * (a.1 + b.1),
        (false, false) => b.0 - a.0,
        (above_a, _) => {
            let m = a.0 + (1.0 - a.1) / (b.1 - a.1) * (b.0 - a.0);
            if above_a { 0.5 * (m - a.0) * (a.1 + 1.0) + (b.0 - m) } else { (m - a.0) + 0.5 * (b.0 - m) * (1.0 + b.1) }
        }
    };
    // In the block's coordinates, where its middle lines are x = 1 and y = 1.
    let p = q.map(|(x, y)| (x - cols.0 as f64, y - rows.0 as f64));
    // Twice the signed areas: whole, whole above y = 1, left of x = 1, and left of and above.
    let (mut whole, mut top, mut left, mut corner) = (0.0, 0.0, 0.0, 0.0);
    for k in 0..4 {
        let (a, b) = (p[k], p[(k + 1) % 4]);
        whole += 0.5 * (b.0 - a.0) * (a.1 + b.1);
        top += below_one(a, b);
        let (a, b) = match (a.0 <= 1.0, b.0 <= 1.0) {
            (true, true) => (a, b),
            (false, false) => continue,
            (true, false) => (a, (1.0, a.1 + (1.0 - a.0) / (b.0 - a.0) * (b.1 - a.1))),
            (false, true) => ((1.0, a.1 + (1.0 - a.0) / (b.0 - a.0) * (b.1 - a.1)), b),
        };
        left += 0.5 * (b.0 - a.0) * (a.1 + b.1);
        corner += below_one(a, b);
    }
    let sign = if whole < 0.0 { -1.0 } else { 1.0 };
    let (whole, top, left, corner) = (sign * whole, sign * top, sign * left, sign * corner);
    let areas = match (cols.1 - cols.0, rows.1 - rows.0) {
        (1, 1) => [whole, 0.0, 0.0, 0.0],
        (2, 1) => [left, whole - left, 0.0, 0.0],
        (1, 2) => [top, whole - top, 0.0, 0.0],
        _ => [corner, top - corner, left - corner, whole - left - top + corner],
    };
    areas.map(|area| area.clamp(0.0, 1.0))
}

/// A quadrilateral `[tl, tr, br, bl]` in a block of pixels `cols` × `rows` (at least 2 × 2,
/// holding it whole) each of whose corners lies in the corner pixel of the block it names, and
/// whose sides run within 45 degrees of the axes: a pixel turned by a few degrees, each of whose
/// sides stays within one row or one column of the block's border. The pixels inside the border
/// are covered whole; along the border, a side cuts each pixel straight across, so that its
/// covered area is its height (or width) at its middle; in a corner, the covered part is the
/// quadrilateral that the corner of the shape and the pixel's inner sides make.
struct CleanBlock {
    /// The corners, in the block's coordinates, where the inner sides of its last column and row
    /// are x = w and y = h.
    corners: [(f64, f64); 4],
    nx: usize,
    ny: usize,
    /// The slopes of the sides as lines: y at x for the top and the bottom, x at y for the left
    /// and the right.
    slopes: [f64; 4],
}

impl CleanBlock {
    /// The block of `q`, or None for any other quadrilateral.
    fn new(q: &[(f64, f64); 4], cols: (usize, usize), rows: (usize, usize)) -> Option<Self> {
        let (nx, ny) = (cols.1 - cols.0, rows.1 - rows.0);
        if nx < 2 || ny < 2 {
            return None;
        }
        let [tl, tr, br, bl] = q.map(|(x, y)| (x - cols.0 as f64, y - rows.0 as f64));
        let (w, h) = ((nx - 1) as f64, (ny - 1) as f64);
        let across = |a: (f64, f64), b: (f64, f64)| b.0 - a.0 > (b.1 - a.1).abs();
        let down = |a: (f64, f64), b: (f64, f64)| b.1 - a.1 > (b.0 - a.0).abs();
        if !(tl.0 < 1.0
            && tl.1 < 1.0
            && tr.0 >= w
            && tr.1 < 1.0
            && br.0 >= w
            && br.1 >= h
            && bl.0 < 1.0
            && bl.1 >= h
            && across(tl, tr)
            && across(bl, br)
            && down(tl, bl)
            && down(tr, br))
        {
            return None;
        }
        let slopes =
            [(tr.1 - tl.1) / (tr.0 - tl.0), (br.1 - bl.1) / (br.0 - bl.0), (bl.0 - tl.0) / (bl.1 - tl.1), (br.0 - tr.0) / (br.1 - tr.1)];
        Some(Self { corners: [tl, tr, br, bl], nx, ny, slopes })
    }

    /// The area of the quadrilateral inside each pixel of the block's rows `rows.0..rows.1`, row
    /// after row, after those already in `areas`.
    fn areas(&self, rows: (usize, usize), areas: &mut Vec<f64>) {
        let ([tl, tr, br, bl], (nx, ny)) = (self.corners, (self.nx, self.ny));
        let (w, h) = ((nx - 1) as f64, (ny - 1) as f64);
        let [top_slope, bottom_slope, left_slope, right_slope] = self.slopes;
        let top = |x: f64| tl.1 + (x - tl.0) * top_slope;
        let bottom = |x: f64| bl.1 + (x - bl.0) * bottom_slope;
        let left = |y: f64| tl.0 + (y - tl.1) * left_slope;
        let right = |y: f64| tr.0 + (y - tr.1) * right_slope;
        let quad = |a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)| {
            0.5 * ((a.0 - c.0) * (b.1 - d.1) - (b.0 - d.0) * (a.1 - c.1)).abs()
        };
        for y in rows.0..rows.1 {
            let start = areas.len();
            areas.resize(start + nx, 1.0);
            let row = &mut areas[start..];
            if y == 0 {
                row[0] = quad(tl, (1.0, top(1.0)), (1.0, 1.0), (left(1.0), 1.0));
                row[nx - 1] = quad((w, top(w)), tr, (right(1.0), 1.0), (w, 1.0));
                for (area, x) in row[1..nx - 1].iter_mut().zip(1usize..) {
                    *area = 1.0 - top(x as f64 + 0.5);
                }
            } else if y == ny - 1 {
                row[0] = quad((left(h), h), (1.0, h), (1.0, bottom(1.0)), bl);
                row[nx - 1] = quad((w, h), (right(h), h), br, (w, bottom(w)));
                for (area, x) in row[1..nx - 1].iter_mut().zip(1usize..) {
                    *area = bottom(x as f64 + 0.5) - h;
                }
            } else {
                let middle = y as f64 + 0.5;
                row[0] = 1.0 - left(middle);
                row[nx - 1] = right(middle) - w;
            }
        }
    }
}

/// The edges of a quadrilateral (its corners in order, in pixel coordinates) over a block of
/// `nx` × `ny` pixels `[x, x + 1] × [y, y + 1]` from (0, 0), which holds the part of the
/// quadrilateral the area of which inside each pixel [`QuadEdges::areas`] computes, any of the
/// block's rows at a time.
///
/// By Green's theorem, the area of a polygon inside a pixel is the sum, over the polygon's edges,
/// of the integral along the part of the edge over the pixel's column of how far the edge is below
/// the pixel's top, `clamp(y - top, 0, 1)`, signed by the direction the edge runs in `x`. A piece
/// of an edge counts whole in the rows above it, in part in those it crosses and not at all in
/// those below it: the whole counts are carried up each column once its pieces are summed.
struct QuadEdges<const N: usize = 4> {
    nx: usize,
    ny: usize,
    /// The edges that run in `x` over the block's columns.
    edges: [Option<Edge>; N],
    /// The sign of the sums: that of the quadrilateral's area.
    sign: f64,
}

/// An edge of a quadrilateral that runs in `x` over a block's columns: its left end and its slope,
/// 1 or -1 as it runs right or left, and its part over the block's columns, from `x = lo` to
/// `x = hi`.
#[derive(Clone, Copy)]
struct Edge {
    left: (f64, f64),
    slope: f64,
    sign: f64,
    lo: f64,
    hi: f64,
}

impl<const N: usize> QuadEdges<N> {
    /// The edges of the quadrilateral `q` over a block of `nx` × `ny` pixels.
    fn new(q: &[(f64, f64); N], nx: usize, ny: usize) -> Self {
        let mut edges = [None; N];
        // Twice the signed area: its sign is the sign of the sums.
        let mut orientation = 0.0;
        for (e, edge) in edges.iter_mut().enumerate() {
            let ((ax, ay), (bx, by)) = (q[e], q[(e + 1) % N]);
            orientation += (bx - ax) * (ay + by);
            if ax == bx {
                continue;
            }
            let sign = if bx > ax { 1.0 } else { -1.0 };
            let ((lx, ly), (rx, ry)) = if ax < bx { ((ax, ay), (bx, by)) } else { ((bx, by), (ax, ay)) };
            let (lo, hi) = (lx.max(0.0), rx.min(nx as f64));
            if lo < hi {
                *edge = Some(Edge { left: (lx, ly), slope: (ry - ly) / (rx - lx), sign, lo, hi });
            }
        }
        Self { nx, ny, edges, sign: if orientation < 0.0 { -1.0 } else { 1.0 } }
    }

    /// The area of the quadrilateral inside each pixel of the block's rows `rows.0..rows.1`, row
    /// after row in `areas`, the same, bit for bit, whichever rows are asked for. In each column,
    /// the pieces of the edges over it are taken edge after edge, each adding its part to the rows
    /// it crosses; the whole counts are then carried up from the bottom of the block, those of the
    /// pieces starting in the same row summed first, so that the rows below those asked for count
    /// as they do when the whole block is.
    fn areas(&self, rows: (usize, usize), areas: &mut Vec<f64>) {
        let (nx, ny) = (self.nx, self.ny);
        let row_index = |y: i64| y.clamp(0, ny as i64) as usize;
        areas.clear();
        areas.resize(nx * (rows.1 - rows.0), 0.0);
        for col in 0..nx {
            // The whole counts of the column's pieces, by the row each starts in: they count in the
            // rows above it.
            let (mut counts, mut n) = ([(0, 0.0); N], 0);
            for edge in self.edges.iter().flatten() {
                if col < edge.lo as usize || col as f64 >= edge.hi {
                    continue;
                }
                // The piece of the edge over the column.
                let (xa, xb) = (edge.lo.max(col as f64), edge.hi.min((col + 1) as f64));
                if xa >= xb {
                    continue;
                }
                let (lx, ly) = edge.left;
                let (ya, yb) = (ly + edge.slope * (xa - lx), ly + edge.slope * (xb - lx));
                let length = edge.sign * (xb - xa);
                let first = row_index(floor_i(ya.min(yb)));
                for r in first.max(rows.0)..row_index(ceil_i(ya.max(yb))).min(rows.1) {
                    let top = r as f64;
                    areas[(r - rows.0) * nx + col] += length * ramp_mean(ya - top, yb - top);
                }
                if first > rows.0 {
                    match counts[..n].iter_mut().find(|(row, _)| *row == first) {
                        Some((_, count)) => *count += length,
                        None => {
                            counts[n] = (first, length);
                            n += 1;
                        }
                    }
                }
            }
            // From the bottom up: a row gets the counts of the pieces starting below it.
            counts[..n].sort_unstable_by_key(|(row, _)| std::cmp::Reverse(*row));
            let (mut carried, mut next) = (0.0, 0);
            for r in (rows.0..rows.1).rev() {
                while next < n && counts[next].0 > r {
                    carried += counts[next].1;
                    next += 1;
                }
                let area = &mut areas[(r - rows.0) * nx + col];
                *area = (self.sign * (*area + carried)).clamp(0.0, 1.0);
            }
        }
    }
}

/// The mean of `clamp(t, 0, 1)` as `t` goes linearly from `a` to `b`.
fn ramp_mean(a: f64, b: f64) -> f64 {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    if hi <= 0.0 {
        0.0
    } else if lo >= 1.0 {
        1.0
    } else if lo >= 0.0 {
        if hi <= 1.0 { 0.5 * (lo + hi) } else { 1.0 - (1.0 - lo) * (1.0 - lo) / (2.0 * (hi - lo)) }
    } else if hi <= 1.0 {
        hi * hi / (2.0 * (hi - lo))
    } else {
        (hi - 0.5) / (hi - lo)
    }
}

/// Combines the `(value, weight)` pairs of the source pixels a destination pixel covers.
pub(crate) fn area_value(method: Resampling, values: &mut [(f64, f64)], small_int: bool) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    match method {
        Resampling::Average => {
            let (mut total, mut mean) = (0.0, 0.0);
            for &(v, w) in values.iter() {
                if w > 0.0 {
                    total += w;
                    mean += (w / total) * (v - mean);
                }
            }
            (total > 0.0).then_some(mean)
        }
        Resampling::Rms => {
            let (mut total, mut sum) = (0.0, 0.0);
            for &(v, w) in values.iter() {
                total += w;
                sum += v * v * w;
            }
            (total > 0.0).then(|| (sum / total).sqrt())
        }
        Resampling::Sum => Some(values.iter().map(|(v, w)| v * w).sum()),
        Resampling::Min => values.iter().map(|v| v.0).reduce(f64::min),
        Resampling::Max => values.iter().map(|v| v.0).reduce(f64::max),
        Resampling::Mode => {
            // The value with the largest total weight; ties keep the first one met.
            // A newly seen value can already lead when its first overlap is larger.
            // This intentionally differs from GDAL 3.12.1's float-mode insertion
            // rule, which retains the first value for unequal single-cell overlaps.
            let mut counts: Vec<(f64, f32)> = Vec::new();
            let mut best: Option<usize> = None;
            for &(v, w) in values.iter() {
                let v = if small_int { v.trunc() } else { v };
                let i = match counts.iter().position(|(c, _)| *c == v || (c.is_nan() && v.is_nan())) {
                    Some(i) => {
                        counts[i].1 += w as f32;
                        i
                    }
                    None => {
                        counts.push((v, w as f32));
                        counts.len() - 1
                    }
                };
                match best {
                    None => best = Some(i),
                    Some(b) if counts[i].1 > counts[b].1 => best = Some(i),
                    _ => {}
                }
            }
            best.map(|b| counts[b].0)
        }
        Resampling::Med | Resampling::Q1 | Resampling::Q3 => {
            let q = match method {
                Resampling::Med => 0.5f32,
                Resampling::Q1 => 0.25,
                _ => 0.75,
            };
            values.sort_by(|a, b| a.0.total_cmp(&b.0));
            let idx = (q * values.len() as f32 - 1.0).ceil().max(0.0) as usize;
            Some(values[idx.min(values.len() - 1)].0)
        }
        _ => None,
    }
}

/// The interpolation kernels, on a chunk's source window.
struct Kernel<'a, T> {
    src: &'a SrcData<'a, T>,
    win: Chunk,
    xscale: f64,
    yscale: f64,
    method: Resampling,
    /// [`Kernel::general`]'s reach in source pixels: `(xr, yr)`, widened when the output is
    /// coarser, and the first tap's offset `(init_x, init_y)`. The same for every pixel.
    reach: (i64, i64),
    init: (i64, i64),
    /// This window holds every longitude once, so interpolation taps can cross its cut.
    periodic_x: bool,
    /// Whether source or destination alpha is active: GDAL 3.13.3's
    /// `GWKResampleOptimizedLanczos()`, which every Lanczos warp runs, then has no half-valid
    /// rejection (GDAL 3.12's kept it).
    has_alpha: bool,
    /// Preserve sequential tap accumulation even for non-`f64` outputs.
    seq_accum: bool,
    /// The scales [`WarpContext::check_taps`] takes for a pixel without scales of its own: those
    /// of a grid-invariant row whose pixels share one kernel at scales (1, 1).
    tap_scales: Option<(f64, f64)>,
    /// Lanczos weights as GDAL's optimised kernel computes them ([`LanczosTaps`]): in GDAL's
    /// sampling. Stable sampling, whose pixels each have scales of their own, keeps the windowed
    /// sinc's weights, which have no jump at a scale of 1 and no loss of precision at an offset
    /// near 1 (where GDAL's `sin(pi * d)`, from that of `pi * d / 3`, cancels).
    gdal_lanczos: bool,
}

/// The Lanczos weights of the taps along one axis, one after another from the first, as GDAL
/// 3.13.3's `GWKResampleOptimizedLanczos()` computes them (`alg/gdalwarpkernel.cpp`), without a
/// `sin` per tap: at a scale of 1 or more, from three constants of the offset, as
/// `sin(pi * (k - d)) = ±sin(pi * d)`; below 1, by rotating the sines and cosines of the first tap
/// by the scale's. Below 1 the weights carry GDAL's constant factor of `pi^4`, which their sum
/// divides out. The same arithmetic in the same order, so the same weights. In GDAL's sampling
/// only ([`Kernel::gdal_lanczos`]).
#[derive(Clone, Copy)]
enum LanczosTaps {
    /// Scale 1 or more: the weight of tap `i` is `cst[(i + 3) % 3] / (i - delta)^2`.
    Unit { cst: [f64; 3], delta: f64, i: i64 },
    /// Scale below 1: the tap at `x` (in scaled pixels), the sines and cosines of `pi * x` and
    /// `pi * x / 3`, the rotation `step` (the cosine and sine of `pi * scale`, then those of
    /// `pi * scale / 3`), and whether the first tap was given (`started`).
    Scaled { x: f64, scale: f64, sin: f64, cos: f64, sin3: f64, cos3: f64, step: [f64; 4], started: bool },
}

impl LanczosTaps {
    /// The taps from `first` at offset `delta` (the sample's position less its pixel's) and the
    /// axis's `scale`.
    fn new(first: i64, delta: f64, scale: f64) -> Self {
        use std::f64::consts::PI;
        if scale < 1.0 {
            // GWKResampleCreateWrkStruct()
            let cos_s3 = (PI / 3.0 * scale).cos();
            let sin_s3 = (1.0 - cos_s3 * cos_s3).sqrt();
            let cos_s = (4.0 * cos_s3 * cos_s3 - 3.0) * cos_s3;
            let sin_s = (1.0 - cos_s * cos_s).sqrt();
            let x = (first as f64 - delta) * scale;
            let p3 = PI / 3.0 * x;
            let (cos3, sin3) = (p3.cos(), p3.sin());
            let sin = (3.0 - 4.0 * sin3 * sin3) * sin3;
            let cos = (4.0 * cos3 * cos3 - 3.0) * cos3;
            Self::Scaled { x, scale, sin, cos, sin3, cos3, step: [cos_s, sin_s, cos_s3, sin_s3], started: false }
        } else {
            let s3 = ((-PI / 3.0) * delta).sin();
            let s3_sq = s3 * s3;
            // Ok to use sqrt(1 - sin^2) since pi / 3 * delta < pi / 2.
            let c3 = (1.0 - s3_sq).sqrt();
            let sin = (3.0 - 4.0 * s3_sq) * s3;
            let a = 3.0 / (PI * PI) * sin;
            let b = -0.5 * a * s3;
            let c = 0.8660254037844386 * a * c3;
            Self::Unit { cst: [a * s3, b - c, b + c], delta, i: first }
        }
    }

    /// The next tap's weight.
    #[inline(always)]
    fn next(&mut self) -> f64 {
        const THREE_PI_PI: f64 = 3.0 * std::f64::consts::PI * std::f64::consts::PI;
        match self {
            Self::Unit { cst, delta, i } => {
                let x = *i as f64 - *delta;
                let w = if x == 0.0 { 1.0 } else { cst[(*i + 3).rem_euclid(3) as usize] / (x * x) };
                *i += 1;
                w
            }
            Self::Scaled { x, scale, sin, cos, sin3, cos3, step: [cos_s, sin_s, cos_s3, sin_s3], started } => {
                if !*started {
                    *started = true;
                    return if *x == 0.0 { 1.0 } else { THREE_PI_PI * *sin * *sin3 / (*x * *x) };
                }
                *x += *scale;
                let new_sin = *sin * *cos_s + *cos * *sin_s;
                let new_sin3 = *sin3 * *cos_s3 + *cos3 * *sin_s3;
                let w = if *x == 0.0 { 1.0 } else { THREE_PI_PI * new_sin * new_sin3 / (*x * *x) };
                let new_cos = *cos * *cos_s - *sin * *sin_s;
                let new_cos3 = *cos3 * *cos_s3 - *sin3 * *sin_s3;
                (*sin, *cos, *sin3, *cos3) = (new_sin, new_cos, new_sin3, new_cos3);
                w
            }
        }
    }

    /// The weights of `out.len()` taps from `first`.
    #[inline(always)]
    fn fill(first: i64, delta: f64, scale: f64, out: &mut [f64]) {
        let mut taps = Self::new(first, delta, scale);
        for w in out {
            *w = taps.next();
        }
    }
}

/// First tap offset of [`Kernel::general`] along an axis of reach `reach` and scale `scale`.
/// Starts at `1 - reach` for bilinear, cubic and cubic spline when `-reach` has zero weight at
/// `dx = 0` (`reach * scale.min(1.0) >= radius`); retains `-reach` for Lanczos and for the rare
/// IEEE-754 rounding case (e.g. `1/161`) where `ceil(radius / s) * s < radius`.
#[inline]
fn general_init_offset(method: Resampling, reach: i64, scale: f64) -> i64 {
    if method == Resampling::Lanczos {
        return -reach;
    }
    let radius = method.radius() as f64;
    if (reach as f64) * scale.min(1.0) >= radius { 1 - reach } else { -reach }
}

impl<'a, T: crate::pixel::Pixel> Kernel<'a, T> {
    /// The kernels of `method` on source window `win` of `src`, at output-to-source scales
    /// `xscale` and `yscale` (below 1 when the output is coarser), with [`Kernel::general`]'s
    /// reach and first-tap offset computed once for the chunk.
    fn new(src: &'a SrcData<'a, T>, win: Chunk, xscale: f64, yscale: f64, method: Resampling) -> Self {
        let mut k = Self {
            src,
            win,
            xscale,
            yscale,
            method,
            reach: (0, 0),
            init: (0, 0),
            periodic_x: false,
            has_alpha: false,
            seq_accum: false,
            tap_scales: None,
            gdal_lanczos: false,
        };
        k.rescale(xscale, yscale);
        k
    }

    /// Sets the kernel's scales to `xscale` and `yscale`, and its reach and first-tap offsets
    /// to those [`Kernel::new`] computes for them, keeping its other settings.
    #[inline(always)]
    fn rescale(&mut self, xscale: f64, yscale: f64) {
        let radius = self.method.radius();
        let xr = if xscale < 1.0 { ceil_i(radius as f64 / xscale) } else { radius as i64 };
        let yr = if yscale < 1.0 { ceil_i(radius as f64 / yscale) } else { radius as i64 };
        self.init = (general_init_offset(self.method, xr, xscale), general_init_offset(self.method, yr, yscale));
        (self.xscale, self.yscale, self.reach) = (xscale, yscale, (xr, yr));
    }

    #[inline]
    fn column(&self, x: i64) -> i64 {
        if self.periodic_x { x.rem_euclid(self.win.sw as i64) } else { x }
    }

    #[inline]
    fn index(&self, x: usize, y: usize) -> usize {
        (self.win.sy + y - self.src.origin.1) * self.src.width + self.win.sx + x - self.src.origin.0
    }

    #[inline]
    fn value(&self, b: usize, x: usize, y: usize) -> f64 {
        crate::pixel::Pixel::to_f64(self.src.bands[b][self.index(x, y)])
    }

    #[inline]
    fn valid(&self, b: usize, x: usize, y: usize) -> bool {
        self.src.valid[b].as_ref().is_none_or(|m| m[self.index(x, y)])
    }

    #[inline]
    fn density(&self, x: usize, y: usize) -> f32 {
        self.src.density.map_or(1.0f32, |d| d[self.index(x, y)])
    }

    /// [`area_value`]'s `average` of band `b`'s valid pixels in columns `xs` and rows `ys`, each
    /// weighted `wx(x, wy(y))`: the same running mean over the same pixels in the same order,
    /// without collecting them first.
    #[inline(always)]
    fn average(
        &self,
        b: usize,
        xs: std::ops::Range<usize>,
        ys: std::ops::Range<usize>,
        wy: impl Fn(usize) -> f64,
        wx: impl Fn(usize, f64) -> f64,
    ) -> Option<f64> {
        let (data, valid) = (self.src.bands[b], self.src.valid[b].as_deref());
        let (mut total, mut mean) = (0.0, 0.0);
        for y in ys {
            let w = wy(y);
            let line = self.index(0, y);
            for x in xs.clone() {
                if valid.is_some_and(|m| !m[line + x]) {
                    continue;
                }
                let w = wx(x, w);
                if w > 0.0 {
                    total += w;
                    mean += (w / total) * (crate::pixel::Pixel::to_f64(data[line + x]) - mean);
                }
            }
        }
        (total > 0.0).then_some(mean)
    }

    /// `GWKBilinearResample4Sample()`: invalid or off-window neighbours are left out and the
    /// weights renormalized.
    fn bilinear(&self, b: usize, sx: f64, sy: f64) -> Option<f64> {
        let (w, h) = (self.win.sw as i64, self.win.sh as i64);
        let ((ix, rx, last_x), (iy, ry, last_y)) = (bilinear_start(sx, !self.periodic_x), bilinear_start(sy, true));
        // The taps' indexes from one base, instead of `index()` per tap per check: `row0` is the
        // index of column 0 on row `iy`, so tap `(x, iy + dy)` is `row0 + dy * width + x`.
        let band = self.src.bands[b];
        let mask = self.src.valid[b].as_ref();
        let width = self.src.width as i64;
        let row0 = (self.win.sy as i64 + iy - self.src.origin.1 as i64) * width + self.win.sx as i64 - self.src.origin.0 as i64;
        let (mut acc, mut div) = (0.0, 0.0);
        for (dx, dy, m) in [(0, 0, rx * ry), (1, 0, (1.0 - rx) * ry), (0, 1, rx * (1.0 - ry)), (1, 1, (1.0 - rx) * (1.0 - ry))] {
            if dx > last_x || dy > last_y {
                continue;
            }
            let (x, y) = (self.column(ix + dx), iy + dy);
            if x >= 0 && x < w && y >= 0 && y < h {
                let i = (row0 + dy * width + x) as usize;
                debug_assert_eq!(i, self.index(x as usize, y as usize), "the hoisted tap index must match index()");
                if mask.is_none_or(|valid| valid[i]) {
                    div += m;
                    acc += crate::pixel::Pixel::to_f64(band[i]) * m;
                }
            }
        }
        if div == 1.0 {
            Some(acc)
        } else if div < 0.00001 {
            None
        } else {
            Some(acc / div)
        }
    }

    /// `GWKCubicResample4Sample()`: falls back to bilinear at the edges and when a neighbour is
    /// invalid.
    fn cubic(&self, b: usize, sx: f64, sy: f64) -> Option<f64> {
        let ix = floor_i(sx - 0.5);
        let iy = (sy - 0.5) as i64;
        if (!self.periodic_x && (ix - 1 < 0 || ix + 2 >= self.win.sw as i64)) || iy - 1 < 0 || iy + 2 >= self.win.sh as i64 {
            return self.bilinear(b, sx, sy);
        }
        let cx = cubic_weights(sx - 0.5 - ix as f64);
        let mut rows = [0.0; 4];
        for (j, r) in rows.iter_mut().enumerate() {
            let y = (iy - 1 + j as i64) as usize;
            let mut acc = 0.0;
            for (i, w) in cx.iter().enumerate() {
                let x = self.column(ix - 1 + i as i64) as usize;
                if !self.valid(b, x, y) {
                    return self.bilinear(b, sx, sy);
                }
                acc += w * self.value(b, x, y);
            }
            *r = acc;
        }
        let cy = cubic_weights(sy - 0.5 - iy as f64);
        Some(cy[0] * rows[0] + cy[1] * rows[1] + cy[2] * rows[2] + cy[3] * rows[3])
    }

    /// The source pixels [`Self::general`] weighs for a sample, cut to the window.
    #[inline(always)]
    fn footprint(&self, sx: f64, sy: f64) -> Footprint {
        let (ix, iy) = (floor_i(sx - 0.5), floor_i(sy - 0.5));
        let (dx, dy) = (sx - 0.5 - ix as f64, sy - 0.5 - iy as f64);
        let ((mut i0, mut j0), (mut i1, mut j1)) = (self.init, self.reach);
        j0 = if iy + j0 < 0 { -iy } else { j0 };
        j1 = j1.min(self.win.sh as i64 - iy - 1);
        if !self.periodic_x {
            i0 = if ix + i0 < 0 { -ix } else { i0 };
            i1 = i1.min(self.win.sw as i64 - ix - 1);
        }
        if self.method == Resampling::Lanczos {
            // GWKResampleOptimizedLanczos(): only taps within the kernel's support.
            let (fx, fy) = (self.xscale.min(1.0), self.yscale.min(1.0));
            while (i0 as f64 - dx) * fx < -3.0 {
                i0 += 1;
            }
            while (i1 as f64 - dx) * fx > 3.0 {
                i1 -= 1;
            }
            while (j0 as f64 - dy) * fy < -3.0 {
                j0 += 1;
            }
            while (j1 as f64 - dy) * fy > 3.0 {
                j1 -= 1;
            }
        }
        Footprint { ix, iy, dx, dy, i0, i1, j0, j1 }
    }

    /// GWKResampleOptimizedLanczos(): no value when fewer than half of the taps are valid.
    #[inline(always)]
    fn enough_valid(&self, b: usize, f: &Footprint) -> bool {
        if self.method != Resampling::Lanczos || self.src.valid[b].is_none() || self.has_alpha {
            return true;
        }
        let mut count = 0;
        for j in f.j0..=f.j1 {
            for i in f.i0..=f.i1 {
                if self.valid(b, self.column(f.ix + i) as usize, (f.iy + j) as usize) {
                    count += 1;
                }
            }
        }
        count >= (f.j1 - f.j0 + 1) * (f.i1 - f.i0 + 1) / 2
    }

    /// The weights of the taps from `first`, `d` being the sample's offset from tap 0.
    #[inline(always)]
    fn fill_weights(&self, first: i64, d: f64, scale: f64, out: &mut [f64], weight: impl Fn(f64) -> f64) {
        if self.method == Resampling::Lanczos && self.gdal_lanczos {
            return LanczosTaps::fill(first, d, scale, out);
        }
        // Counted loops: inclusive ranges compile to slow iterators here.
        for (n, w) in out.iter_mut().enumerate() {
            let d = (first + n as i64) as f64 - d;
            *w = if scale < 1.0 { weight(d * scale) } else { weight(d) };
        }
    }

    /// `GWKResample()`, and for Lanczos `GWKResampleOptimizedLanczos()`: a separable kernel,
    /// stretched when downsampling, renormalized over the valid pixels.
    fn general(&self, b: usize, sx: f64, sy: f64) -> Option<f64> {
        // The kernel's weight function, chosen once per sample rather than per tap: each arm
        // compiles a loop with its weights inlined (the same arithmetic, so the same values).
        match self.method {
            Resampling::Bilinear => self.general_with(b, sx, sy, |x| Resampling::Bilinear.weight(x)),
            Resampling::Cubic => self.general_with(b, sx, sy, |x| Resampling::Cubic.weight(x)),
            method => self.general_with(b, sx, sy, move |x| method.weight(x)),
        }
    }

    #[inline(always)]
    fn general_with(&self, b: usize, sx: f64, sy: f64, weight: impl Fn(f64) -> f64) -> Option<f64> {
        let footprint = self.footprint(sx, sy);
        if !self.enough_valid(b, &footprint) {
            return None;
        }
        let Footprint { ix, iy, dx, dy, i0, i1, j0, j1 } = footprint;
        let wfn = |d: f64, s: f64| if s < 1.0 { weight(d * s) } else { weight(d) };
        let lanczos = self.method == Resampling::Lanczos && self.gdal_lanczos;
        // The column weights are the same on every row: computed once (the same values, summed
        // in the same order, so the same result).
        let mut wxs = [0.0f64; 64];
        let nx = (i1 - i0 + 1).max(0) as usize;
        let hoisted = nx <= wxs.len();
        if hoisted {
            self.fill_weights(i0, dx, self.xscale, &mut wxs[..nx], &weight);
        }
        let mut rows = lanczos.then(|| LanczosTaps::new(j0, dy, self.yscale));
        let (data, valid) = (self.src.bands[b], self.src.valid[b].as_deref());
        let (mut acc, mut wsum) = (0.0, 0.0);
        for j in j0..j1 + 1 {
            let wy = match rows.as_mut() {
                Some(t) => t.next(),
                None => wfn(j as f64 - dy, self.yscale),
            };
            let line = self.index(0, (iy + j) as usize);
            let (mut la, mut lw) = (0.0, 0.0);
            if hoisted && !self.periodic_x && nx > 0 {
                // Columns that do not wrap are contiguous: the row's taps as one slice, without a
                // bounds check or a wrap per tap (the same taps, summed in the same order).
                let start = line + (ix + i0) as usize;
                let (taps, ws) = (&data[start..start + nx], &wxs[..nx]);
                match valid {
                    None => {
                        for (v, wx) in taps.iter().zip(ws) {
                            la += crate::pixel::Pixel::to_f64(*v) * wx;
                            lw += wx;
                        }
                    }
                    Some(m) => {
                        for ((v, wx), ok) in taps.iter().zip(ws).zip(&m[start..start + nx]) {
                            if *ok {
                                la += crate::pixel::Pixel::to_f64(*v) * wx;
                                lw += wx;
                            }
                        }
                    }
                }
            } else {
                // Past 64 columns, a Lanczos row's weights tap after tap, whichever are valid.
                let mut cols = (lanczos && !hoisted).then(|| LanczosTaps::new(i0, dx, self.xscale));
                for i in i0..i1 + 1 {
                    let wl = cols.as_mut().map(LanczosTaps::next);
                    let at = line + self.column(ix + i) as usize;
                    if valid.is_some_and(|m| !m[at]) {
                        continue;
                    }
                    let wx = match wl {
                        Some(w) => w,
                        None if hoisted => wxs[(i - i0) as usize],
                        None => wfn(i as f64 - dx, self.xscale),
                    };
                    la += crate::pixel::Pixel::to_f64(data[at]) * wx;
                    lw += wx;
                }
            }
            acc += la * wy;
            wsum += lw * wy;
        }
        if wsum < 0.000001 {
            return None;
        }
        if !(0.99999..=1.00001).contains(&wsum) { Some(acc / wsum) } else { Some(acc) }
    }

    /// [`Self::bilinear`] of every band: the weights are computed once per output pixel, and a
    /// band whose four taps are inside the window and valid needs no more checks.
    #[inline(always)]
    fn bilinear_masked<O: WarpOut>(&self, sx: f64, sy: f64, sink: &Sink, bands: &mut [&mut [O]], out_i: usize) -> bool {
        let (xa, ya) = (sx - 0.5, sy - 0.5);
        let inside = xa >= 0.0 && ya >= 0.0 && xa < (self.win.sw as i64 - 1) as f64 && ya < (self.win.sh as i64 - 1) as f64;
        let (ix, iy) = (xa as i64, ya as i64);
        let (rx, ry) = (1.5 - (sx - ix as f64), 1.5 - (sy - iy as f64));
        let (w00, w10, w01, w11) = (rx * ry, (1.0 - rx) * ry, rx * (1.0 - ry), (1.0 - rx) * (1.0 - ry));
        let div = ((w00 + w10) + w01) + w11;
        let mut found = false;
        for (b, o) in bands.iter_mut().enumerate() {
            if inside && div >= 0.00001 {
                let i00 = self.index(ix as usize, iy as usize);
                let i01 = i00 + self.src.width;
                let all = |valid: &[bool]| valid[i00..i00 + 2] == [true; 2] && valid[i01..i01 + 2] == [true; 2];
                if self.src.valid[b].as_ref().is_none_or(|valid| all(valid)) {
                    let band = self.src.bands[b];
                    let (r0, r1) = (&band[i00..i00 + 2], &band[i01..i01 + 2]);
                    // From 0.0, as `bilinear` adds them: four negative zeros give a positive one.
                    let acc = (((0.0 + T::to_f64(r0[0]) * w00) + T::to_f64(r0[1]) * w10) + T::to_f64(r1[0]) * w01) + T::to_f64(r1[1]) * w11;
                    o[out_i] = sink.store(if div == 1.0 { acc } else { acc / div }, b);
                    found = true;
                    continue;
                }
            }
            if let Some(v) = self.bilinear(b, sx, sy) {
                o[out_i] = sink.store(v, b);
                found = true;
            }
        }
        found
    }

    /// Unmasked multi-band [`Self::bilinear`]: computes tap coordinates and weights once per
    /// output pixel, then samples every band.
    #[inline(always)]
    fn bilinear_unmasked<O: WarpOut>(&self, sx: f64, sy: f64, sink: &Sink, bands: &mut [&mut [O]], out_i: usize) -> bool {
        let (w, h) = (self.win.sw as i64, self.win.sh as i64);
        let (xa, ya) = (sx - 0.5, sy - 0.5);
        if xa >= 0.0 && ya >= 0.0 && xa < (w - 1) as f64 && ya < (h - 1) as f64 {
            // All four taps inside the window: truncation is the floor of these non-negative
            // values.
            let (ix, iy) = (xa as i64, ya as i64);
            let (rx, ry) = (1.5 - (sx - ix as f64), 1.5 - (sy - iy as f64));
            let (w00, w10, w01, w11) = (rx * ry, (1.0 - rx) * ry, rx * (1.0 - ry), (1.0 - rx) * (1.0 - ry));
            let div = ((w00 + w10) + w01) + w11;
            if div < 0.00001 {
                return false;
            }
            let width = self.src.width;
            let i00 = (self.win.sy + iy as usize - self.src.origin.1) * width + self.win.sx + ix as usize - self.src.origin.0;
            let i01 = i00 + width;
            let direct = sink.direct_out::<O>();
            for (b, o) in bands.iter_mut().enumerate() {
                let band = self.src.bands[b];
                let (r0, r1) = (&band[i00..i00 + 2], &band[i01..i01 + 2]);
                // Keep the sequential addition order of `Kernel::bilinear` / GDAL so `f64` outputs
                // and cancelling large terms stay bit-for-bit identical.
                let acc = ((T::to_f64(r0[0]) * w00 + T::to_f64(r0[1]) * w10) + T::to_f64(r1[0]) * w01) + T::to_f64(r1[1]) * w11;
                let v = if div != 1.0 { acc / div } else { acc };
                o[out_i] = if direct { O::warp_round_from(v) } else { sink.store(v, b) };
            }
            return true;
        }
        let ((ix, rx, last_x), (iy, ry, last_y)) = (bilinear_start(sx, !self.periodic_x), bilinear_start(sy, true));
        let width = self.src.width as i64;
        let row0 = (self.win.sy as i64 + iy - self.src.origin.1 as i64) * width + self.win.sx as i64 - self.src.origin.0 as i64;
        let direct = sink.direct_out::<O>();
        let mut taps = [(0usize, 0.0f64); 4];
        let mut ntaps = 0usize;
        let mut div = 0.0;
        for (dx, dy, m) in [(0, 0, rx * ry), (1, 0, (1.0 - rx) * ry), (0, 1, rx * (1.0 - ry)), (1, 1, (1.0 - rx) * (1.0 - ry))] {
            if dx > last_x || dy > last_y {
                continue;
            }
            let (x, y) = (self.column(ix + dx), iy + dy);
            if x >= 0 && x < w && y >= 0 && y < h {
                taps[ntaps] = ((row0 + dy * width + x) as usize, m);
                ntaps += 1;
                div += m;
            }
        }
        if div < 0.00001 {
            return false;
        }
        let normalize = div != 1.0;
        for (b, o) in bands.iter_mut().enumerate() {
            let band = self.src.bands[b];
            let mut acc = 0.0;
            for &(idx, m) in &taps[..ntaps] {
                acc += T::to_f64(band[idx]) * m;
            }
            let v = if normalize { acc / div } else { acc };
            o[out_i] = if direct { O::warp_round_from(v) } else { sink.store(v, b) };
        }
        true
    }

    /// Unmasked multi-band [`Self::cubic`]: computes the 4×4 weights once per output pixel,
    /// falling back to [`Self::bilinear_unmasked`] at the window edges.
    #[inline(always)]
    fn cubic_unmasked<O: WarpOut>(&self, sx: f64, sy: f64, sink: &Sink, bands: &mut [&mut [O]], out_i: usize) -> bool {
        let ix = floor_i(sx - 0.5);
        let iy = (sy - 0.5) as i64;
        if (!self.periodic_x && (ix - 1 < 0 || ix + 2 >= self.win.sw as i64)) || iy - 1 < 0 || iy + 2 >= self.win.sh as i64 {
            return self.bilinear_unmasked(sx, sy, sink, bands, out_i);
        }
        let cx = cubic_weights(sx - 0.5 - ix as f64);
        let cy = cubic_weights(sy - 0.5 - iy as f64);
        let direct = sink.direct_out::<O>();
        let split = !self.seq_accum && T::ALWAYS_FINITE && T::SIZE <= 4 && O::DATA_TYPE != DataType::F64;
        if !self.periodic_x {
            let stride = self.src.width;
            let base = self.index((ix - 1) as usize, (iy - 1) as usize);
            let span = 3 * stride + 4;
            for (b, o) in bands.iter_mut().enumerate() {
                let win = &self.src.bands[b][base..base + span];
                let v = if split { convolve_4x4(win, stride, cx, cy) } else { convolve_2d_seq(win, stride, &cx, &cy) };
                o[out_i] = if direct { O::warp_round_from(v) } else { sink.store(v, b) };
            }
            return true;
        }
        let cols: [usize; 4] = std::array::from_fn(|i| self.column(ix - 1 + i as i64) as usize);
        let rows: [usize; 4] = std::array::from_fn(|j| self.index(0, (iy - 1 + j as i64) as usize));
        for (b, o) in bands.iter_mut().enumerate() {
            let data = self.src.bands[b];
            let mut r = [0.0; 4];
            for j in 0..4 {
                let line = rows[j];
                r[j] = if split {
                    (T::to_f64(data[line + cols[0]]) * cx[0] + T::to_f64(data[line + cols[1]]) * cx[1])
                        + (T::to_f64(data[line + cols[2]]) * cx[2] + T::to_f64(data[line + cols[3]]) * cx[3])
                } else {
                    ((T::to_f64(data[line + cols[0]]) * cx[0] + T::to_f64(data[line + cols[1]]) * cx[1])
                        + T::to_f64(data[line + cols[2]]) * cx[2])
                        + T::to_f64(data[line + cols[3]]) * cx[3]
                };
            }
            let v = if split {
                (cy[0] * r[0] + cy[1] * r[1]) + (cy[2] * r[2] + cy[3] * r[3])
            } else {
                ((cy[0] * r[0] + cy[1] * r[1]) + cy[2] * r[2]) + cy[3] * r[3]
            };
            o[out_i] = if direct { O::warp_round_from(v) } else { sink.store(v, b) };
        }
        true
    }

    /// Unmasked multi-band [`Self::general`]: computes the tap bounds, separable weights and
    /// weight sum once per output pixel, then accumulates every band from those weights.
    #[inline]
    fn general_unmasked_with<O: WarpOut>(
        &self,
        sx: f64,
        sy: f64,
        sink: &Sink,
        bands: &mut [&mut [O]],
        out_i: usize,
        weight: impl Fn(f64) -> f64,
    ) -> bool {
        let Footprint { ix, iy, dx, dy, i0, i1, j0, j1 } = self.footprint(sx, sy);
        let nx = (i1 - i0 + 1).max(0) as usize;
        let ny = (j1 - j0 + 1).max(0) as usize;
        if nx == 0 || ny == 0 {
            return false;
        }
        if !T::ALWAYS_FINITE && !self.periodic_x {
            // A float source's footprints of bilinear and cubic below a scale of 1 (2, 4 or 6
            // taps), and of Lanczos, their sizes known so that their loops unroll: the weights
            // below, summed in `apply_unmasked_weights`' order.
            macro_rules! fixed {
                ($nx:literal, $ny:literal) => {{
                    let (mut wxs, mut wys) = ([0.0f64; $nx], [0.0f64; $ny]);
                    self.fill_weights(i0, dx, self.xscale, &mut wxs, &weight);
                    self.fill_weights(j0, dy, self.yscale, &mut wys, &weight);
                    return self.apply_float_weights(ix + i0, iy + j0, &wxs, &wys, sink, bands, out_i);
                }};
            }
            match (nx, ny) {
                (2, 4) => fixed!(2, 4),
                (4, 2) => fixed!(4, 2),
                (4, 4) => fixed!(4, 4),
                (4, 6) => fixed!(4, 6),
                (6, 4) => fixed!(6, 4),
                (6, 6) => fixed!(6, 6),
                _ => {}
            }
        }
        if !self.periodic_x && nx <= 8 && ny <= 8 {
            // Keep the common small footprint in 64-byte arrays (no 1 KB stack zeroing per pixel).
            let mut wxs = [0.0f64; 8];
            let mut wys = [0.0f64; 8];
            self.fill_weights(i0, dx, self.xscale, &mut wxs[..nx], &weight);
            self.fill_weights(j0, dy, self.yscale, &mut wys[..ny], &weight);
            return self.apply_unmasked_weights(ix + i0, iy + j0, &wxs[..nx], &wys[..ny], sink, bands, out_i);
        }
        if !self.periodic_x && nx <= 64 && ny <= 64 {
            let mut wxs = [0.0f64; 64];
            let mut wys = [0.0f64; 64];
            self.fill_weights(i0, dx, self.xscale, &mut wxs[..nx], &weight);
            self.fill_weights(j0, dy, self.yscale, &mut wys[..ny], &weight);
            return self.apply_unmasked_weights(ix + i0, iy + j0, &wxs[..nx], &wys[..ny], sink, bands, out_i);
        }
        let mut found = false;
        for (b, o) in bands.iter_mut().enumerate() {
            if let Some(v) = self.general_with(b, sx, sy, &weight) {
                o[out_i] = sink.store(v, b);
                found = true;
            }
        }
        found
    }

    /// [`Self::apply_unmasked_weights`] of a float source (whose taps are all kept and summed in
    /// order) over `NX` x `NY` taps: the same sums, in the same order.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn apply_float_weights<O: WarpOut, const NX: usize, const NY: usize>(
        &self,
        x0: i64,
        y0: i64,
        wxs: &[f64; NX],
        wys: &[f64; NY],
        sink: &Sink,
        bands: &mut [&mut [O]],
        out_i: usize,
    ) -> bool {
        debug_assert!(!T::ALWAYS_FINITE);
        let mut wx_sum = 0.0;
        for &wx in wxs {
            wx_sum += wx;
        }
        let mut wsum = 0.0;
        for &wy in wys {
            wsum += wx_sum * wy;
        }
        if wsum < 0.000001 {
            return false;
        }
        let normalize = !(0.99999..=1.00001).contains(&wsum);
        let stride = self.src.width;
        let base = self.index(x0 as usize, y0 as usize);
        let span = (NY - 1) * stride + NX;
        let direct = sink.direct_out::<O>();
        for (b, o) in bands.iter_mut().enumerate() {
            let acc = convolve_2d_seq_fixed(&self.src.bands[b][base..base + span], stride, wxs, wys);
            let v = if normalize { acc / wsum } else { acc };
            o[out_i] = if direct { O::warp_round_from(v) } else { sink.store(v, b) };
        }
        true
    }

    /// Convolves every band of an unmasked pixel from precomputed separable weights `wxs` and `wys`
    /// starting at window offset `(x0, y0)`, storing into column `out_i` of `bands`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn apply_unmasked_weights<O: WarpOut>(
        &self,
        x0: i64,
        y0: i64,
        wxs: &[f64],
        wys: &[f64],
        sink: &Sink,
        bands: &mut [&mut [O]],
        out_i: usize,
    ) -> bool {
        // For finite integer sources, leading/trailing zero-weight taps cannot affect the sum
        // (`finite * 0.0 == 0.0`), while float sources retain GDAL's NaN propagation.
        let (mut x_off, mut x_len) = (0usize, wxs.len());
        let (mut y_off, mut y_len) = (0usize, wys.len());
        if T::ALWAYS_FINITE {
            while x_len > 0 && wxs[x_off] == 0.0 {
                x_off += 1;
                x_len -= 1;
            }
            while x_len > 0 && wxs[x_off + x_len - 1] == 0.0 {
                x_len -= 1;
            }
            while y_len > 0 && wys[y_off] == 0.0 {
                y_off += 1;
                y_len -= 1;
            }
            while y_len > 0 && wys[y_off + y_len - 1] == 0.0 {
                y_len -= 1;
            }
            if x_len == 0 || y_len == 0 {
                return false;
            }
        }
        let ws_x = &wxs[x_off..x_off + x_len];
        let ws_y = &wys[y_off..y_off + y_len];
        let mut wx_sum = 0.0;
        for &wx in ws_x {
            wx_sum += wx;
        }
        let mut wsum = 0.0;
        for &wy in ws_y {
            wsum += wx_sum * wy;
        }
        if wsum < 0.000001 {
            return false;
        }
        let normalize = !(0.99999..=1.00001).contains(&wsum);
        let stride = self.src.width;
        let base = self.index(x0 as usize + x_off, y0 as usize + y_off);
        let span = (y_len - 1) * stride + x_len;
        let direct = sink.direct_out::<O>();
        // Use split accumulators only for bounded <= 32-bit integer sources writing directly to
        // non-f64 outputs (where >20 bits of spare f64 significand prevent overflow/cancellation);
        // float, 64-bit integer, and f64-output paths keep exact sequential order matching
        // `Kernel::general_with` and GDAL bit for bit.
        let split = !self.seq_accum && T::ALWAYS_FINITE && T::SIZE <= 4 && O::DATA_TYPE != DataType::F64;
        if !split {
            for (b, o) in bands.iter_mut().enumerate() {
                let win = &self.src.bands[b][base..base + span];
                let acc = convolve_2d_seq(win, stride, ws_x, ws_y);
                let v = if normalize { acc / wsum } else { acc };
                o[out_i] = if direct { O::warp_round_from(v) } else { sink.store(v, b) };
            }
            return true;
        }
        // Match the common downsampling tap sizes once outside the band loop so weights stay in
        // registers across all bands with zero per-band or per-row length dispatch.
        macro_rules! fixed_bands {
            ($conv:ident, $wx:expr, $wy:expr) => {{
                let wx = $wx;
                let wy = $wy;
                if direct {
                    for (b, o) in bands.iter_mut().enumerate() {
                        let acc = $conv(&self.src.bands[b][base..base + span], stride, wx, wy);
                        let v = if normalize { acc / wsum } else { acc };
                        o[out_i] = O::warp_round_from(v);
                    }
                } else {
                    for (b, o) in bands.iter_mut().enumerate() {
                        let acc = $conv(&self.src.bands[b][base..base + span], stride, wx, wy);
                        let v = if normalize { acc / wsum } else { acc };
                        o[out_i] = sink.store(v, b);
                    }
                }
                return true;
            }};
        }
        match (ws_x, ws_y) {
            (&[x0, x1, x2], &[y0, y1, y2]) => fixed_bands!(convolve_3x3, [x0, x1, x2], [y0, y1, y2]),
            (&[x0, x1, x2, x3], &[y0, y1, y2]) => fixed_bands!(convolve_4x3, [x0, x1, x2, x3], [y0, y1, y2]),
            (&[x0, x1, x2], &[y0, y1, y2, y3]) => fixed_bands!(convolve_3x4, [x0, x1, x2], [y0, y1, y2, y3]),
            (&[x0, x1, x2, x3], &[y0, y1, y2, y3]) => fixed_bands!(convolve_4x4, [x0, x1, x2, x3], [y0, y1, y2, y3]),
            _ => {
                for (b, o) in bands.iter_mut().enumerate() {
                    let win = &self.src.bands[b][base..base + span];
                    let acc = convolve_2d(win, stride, ws_x, ws_y);
                    let v = if normalize { acc / wsum } else { acc };
                    o[out_i] = if direct { O::warp_round_from(v) } else { sink.store(v, b) };
                }
                true
            }
        }
    }

    /// [`Self::bilinear`] returning `(value, density)` when `src.density` is present
    /// (GDAL 3.13.3's `GWKBilinearResample4Sample()` with `pafUnifiedSrcDensity`).
    fn bilinear_with_density(&self, b: usize, sx: f64, sy: f64) -> Option<(f64, f64)> {
        let (w, h) = (self.win.sw as i64, self.win.sh as i64);
        let ((ix, rx, last_x), (iy, ry, last_y)) = (bilinear_start(sx, !self.periodic_x), bilinear_start(sy, true));
        let band = self.src.bands[b];
        let mask = self.src.valid[b].as_ref();
        let density = self.src.density;
        let width = self.src.width as i64;
        let row0 = (self.win.sy as i64 + iy - self.src.origin.1 as i64) * width + self.win.sx as i64 - self.src.origin.0 as i64;
        let (mut acc, mut d_acc, mut div) = (0.0, 0.0, 0.0);
        for (dx, dy, m) in [(0, 0, rx * ry), (1, 0, (1.0 - rx) * ry), (0, 1, rx * (1.0 - ry)), (1, 1, (1.0 - rx) * (1.0 - ry))] {
            if dx > last_x || dy > last_y {
                continue;
            }
            let (x, y) = (self.column(ix + dx), iy + dy);
            if x >= 0 && x < w && y >= 0 && y < h {
                let i = (row0 + dy * width + x) as usize;
                if mask.is_none_or(|valid| valid[i]) {
                    let d = density.map_or(1.0f32, |d| d[i]);
                    if d < 1e-9 {
                        continue;
                    }
                    div += m;
                    acc += crate::pixel::Pixel::to_f64(band[i]) * m;
                    d_acc += d as f64 * m;
                }
            }
        }
        if div == 1.0 {
            Some((acc, d_acc))
        } else if div < 0.00001 {
            None
        } else {
            Some((acc / div, d_acc / div))
        }
    }

    /// [`Self::cubic`] returning `(value, density)` when `src.density` is present
    /// (GDAL 3.13.3's `GWKCubicResample4Sample()` with `pafUnifiedSrcDensity`).
    fn cubic_with_density(&self, b: usize, sx: f64, sy: f64) -> Option<(f64, f64)> {
        let ix = floor_i(sx - 0.5);
        let iy = (sy - 0.5) as i64;
        if (!self.periodic_x && (ix - 1 < 0 || ix + 2 >= self.win.sw as i64)) || iy - 1 < 0 || iy + 2 >= self.win.sh as i64 {
            return self.bilinear_with_density(b, sx, sy);
        }
        let cx = cubic_weights(sx - 0.5 - ix as f64);
        let mut rows = [0.0; 4];
        let mut d_rows = [0.0; 4];
        for j in 0..4 {
            let y = (iy - 1 + j as i64) as usize;
            let (mut acc, mut d_acc) = (0.0, 0.0);
            for (i, w) in cx.iter().enumerate() {
                let x = self.column(ix - 1 + i as i64) as usize;
                if !self.valid(b, x, y) {
                    return self.bilinear_with_density(b, sx, sy);
                }
                let d = self.density(x, y);
                if d < 1e-9 {
                    return self.bilinear_with_density(b, sx, sy);
                }
                acc += w * self.value(b, x, y);
                d_acc += w * d as f64;
            }
            rows[j] = acc;
            d_rows[j] = d_acc;
        }
        let cy = cubic_weights(sy - 0.5 - iy as f64);
        let v = cy[0] * rows[0] + cy[1] * rows[1] + cy[2] * rows[2] + cy[3] * rows[3];
        let d = cy[0] * d_rows[0] + cy[1] * d_rows[1] + cy[2] * d_rows[2] + cy[3] * d_rows[3];
        Some((v, d))
    }

    /// [`Self::general`] returning `(value, density)` when `src.density` is present
    /// (GDAL 3.13.3's `GWKResample()` with `pafUnifiedSrcDensity`).
    fn general_with_density(&self, b: usize, sx: f64, sy: f64) -> Option<(f64, f64)> {
        match self.method {
            Resampling::Bilinear => self.general_with_density_fn(b, sx, sy, |x| Resampling::Bilinear.weight(x)),
            Resampling::Cubic => self.general_with_density_fn(b, sx, sy, |x| Resampling::Cubic.weight(x)),
            method => self.general_with_density_fn(b, sx, sy, move |x| method.weight(x)),
        }
    }

    #[inline(always)]
    fn general_with_density_fn(&self, b: usize, sx: f64, sy: f64, weight: impl Fn(f64) -> f64) -> Option<(f64, f64)> {
        let footprint = self.footprint(sx, sy);
        if !self.enough_valid(b, &footprint) {
            return None;
        }
        let Footprint { ix, iy, dx, dy, i0, i1, j0, j1 } = footprint;
        let wfn = |d: f64, s: f64| if s < 1.0 { weight(d * s) } else { weight(d) };
        let lanczos = self.method == Resampling::Lanczos && self.gdal_lanczos;
        let mut wxs = [0.0f64; 64];
        let nx = (i1 - i0 + 1).max(0) as usize;
        let hoisted = nx <= wxs.len();
        if hoisted {
            self.fill_weights(i0, dx, self.xscale, &mut wxs[..nx], &weight);
        }
        let mut rows = lanczos.then(|| LanczosTaps::new(j0, dy, self.yscale));
        let (data, valid, density) = (self.src.bands[b], self.src.valid[b].as_deref(), self.src.density);
        let (mut acc, mut d_acc, mut wsum) = (0.0, 0.0, 0.0);
        for j in j0..j1 + 1 {
            let wy = match rows.as_mut() {
                Some(t) => t.next(),
                None => wfn(j as f64 - dy, self.yscale),
            };
            let line = self.index(0, (iy + j) as usize);
            let (mut la, mut lda, mut lw) = (0.0, 0.0, 0.0);
            // Past 64 columns, a Lanczos row's weights tap after tap, whichever are valid.
            let mut cols = (lanczos && !hoisted).then(|| LanczosTaps::new(i0, dx, self.xscale));
            for i in i0..i1 + 1 {
                let wl = cols.as_mut().map(LanczosTaps::next);
                let at = line + self.column(ix + i) as usize;
                if valid.is_some_and(|m| !m[at]) {
                    continue;
                }
                let d = density.map_or(1.0f32, |d| d[at]);
                if d < 1e-9 {
                    continue;
                }
                let wx = match wl {
                    Some(w) => w,
                    None if hoisted => wxs[(i - i0) as usize],
                    None => wfn(i as f64 - dx, self.xscale),
                };
                la += crate::pixel::Pixel::to_f64(data[at]) * wx;
                lda += d as f64 * wx;
                lw += wx;
            }
            acc += la * wy;
            d_acc += lda * wy;
            wsum += lw * wy;
        }
        if wsum < 0.000001 {
            return None;
        }
        if !(0.99999..=1.00001).contains(&wsum) { Some((acc / wsum, d_acc / wsum)) } else { Some((acc, d_acc)) }
    }
}

/// The taps of a separable kernel: columns `ix + i0..=ix + i1` and rows `iy + j0..=iy + j1` of the
/// window, for a sample `(dx, dy)` past the centre of pixel `(ix, iy)`.
struct Footprint {
    ix: i64,
    iy: i64,
    dx: f64,
    dy: f64,
    i0: i64,
    i1: i64,
    j0: i64,
    j1: i64,
}

/// Along one axis, a bilinear sample's first tap, that tap's weight, and the offset of its last tap.
/// Clamped at the source's first column or row, the sample takes that one only: the next one, of
/// weight zero, lies outside its footprint ([`WarpContext::tap_box`]) and is not read, so a
/// non-finite value there cannot reach it whatever window the chunk holds.
#[inline(always)]
fn bilinear_start(s: f64, clamp: bool) -> (i64, f64, i64) {
    let i = floor_i(s - 0.5);
    if i == -1 && clamp { (0, 1.0, 0) } else { (i, 1.5 - (s - i as f64), 1) }
}

/// The weights of the four taps around a cubic sample `x` past the second one.
#[inline(always)]
fn cubic_weights(x: f64) -> [f64; 4] {
    let half = 0.5 * x;
    let three = 3.0 * x;
    let half2 = half * x;
    [half * (-1.0 + x * (2.0 - x)), 1.0 + half2 * (-5.0 + three), half * (1.0 + x * (4.0 - three)), half2 * (-1.0 + x)]
}

/// Sequential left-to-right separable 2D convolution matching `Kernel::general_with` and GDAL's
/// exact floating-point addition order (for `f64` outputs, float sources, and 64-bit integers).
#[inline(always)]
fn convolve_2d_seq<T: crate::pixel::Pixel>(win: &[T], stride: usize, ws_x: &[f64], ws_y: &[f64]) -> f64 {
    let nx = ws_x.len();
    let mut acc = 0.0;
    let mut row = 0;
    for &wy in ws_y {
        let mut la = 0.0;
        for (t, &wx) in win[row..row + nx].iter().zip(ws_x) {
            la += T::to_f64(*t) * wx;
        }
        acc += la * wy;
        row += stride;
    }
    acc
}

/// [`convolve_2d_seq`] over `NX` x `NY` taps: the same additions in the same order.
#[inline(always)]
fn convolve_2d_seq_fixed<T: crate::pixel::Pixel, const NX: usize, const NY: usize>(
    win: &[T],
    stride: usize,
    ws_x: &[f64; NX],
    ws_y: &[f64; NY],
) -> f64 {
    let mut acc = 0.0;
    for (j, &wy) in ws_y.iter().enumerate() {
        let row = &win[j * stride..j * stride + NX];
        let mut la = 0.0;
        for (t, &wx) in row.iter().zip(ws_x) {
            la += T::to_f64(*t) * wx;
        }
        acc += la * wy;
    }
    acc
}

#[inline(always)]
fn dot3<T: crate::pixel::Pixel>(s: &[T], wx: [f64; 3]) -> f64 {
    (T::to_f64(s[0]) * wx[0] + T::to_f64(s[1]) * wx[1]) + T::to_f64(s[2]) * wx[2]
}

#[inline(always)]
fn dot4<T: crate::pixel::Pixel>(s: &[T], wx: [f64; 4]) -> f64 {
    (T::to_f64(s[0]) * wx[0] + T::to_f64(s[1]) * wx[1]) + (T::to_f64(s[2]) * wx[2] + T::to_f64(s[3]) * wx[3])
}

#[inline(always)]
fn convolve_3x3<T: crate::pixel::Pixel>(win: &[T], stride: usize, wx: [f64; 3], wy: [f64; 3]) -> f64 {
    (dot3(&win[..3], wx) * wy[0] + dot3(&win[stride..stride + 3], wx) * wy[1]) + dot3(&win[2 * stride..2 * stride + 3], wx) * wy[2]
}

#[inline(always)]
fn convolve_4x3<T: crate::pixel::Pixel>(win: &[T], stride: usize, wx: [f64; 4], wy: [f64; 3]) -> f64 {
    (dot4(&win[..4], wx) * wy[0] + dot4(&win[stride..stride + 4], wx) * wy[1]) + dot4(&win[2 * stride..2 * stride + 4], wx) * wy[2]
}

#[inline(always)]
fn convolve_3x4<T: crate::pixel::Pixel>(win: &[T], stride: usize, wx: [f64; 3], wy: [f64; 4]) -> f64 {
    (dot3(&win[..3], wx) * wy[0] + dot3(&win[stride..stride + 3], wx) * wy[1])
        + (dot3(&win[2 * stride..2 * stride + 3], wx) * wy[2] + dot3(&win[3 * stride..3 * stride + 3], wx) * wy[3])
}

#[inline(always)]
fn convolve_4x4<T: crate::pixel::Pixel>(win: &[T], stride: usize, wx: [f64; 4], wy: [f64; 4]) -> f64 {
    (dot4(&win[..4], wx) * wy[0] + dot4(&win[stride..stride + 4], wx) * wy[1])
        + (dot4(&win[2 * stride..2 * stride + 4], wx) * wy[2] + dot4(&win[3 * stride..3 * stride + 4], wx) * wy[3])
}

/// Weighted dot product of one source row slice with `ws` (same length), splitting the sum into
/// two independent FP accumulator chains and unrolling the common downsampling tap counts.
#[inline(always)]
fn dot_taps<T: crate::pixel::Pixel>(taps: &[T], ws: &[f64]) -> f64 {
    match (taps, ws) {
        ([t0, t1, t2], [w0, w1, w2]) => (T::to_f64(*t0) * *w0 + T::to_f64(*t1) * *w1) + T::to_f64(*t2) * *w2,
        ([t0, t1, t2, t3], [w0, w1, w2, w3]) => {
            (T::to_f64(*t0) * *w0 + T::to_f64(*t1) * *w1) + (T::to_f64(*t2) * *w2 + T::to_f64(*t3) * *w3)
        }
        ([t0, t1], [w0, w1]) => T::to_f64(*t0) * *w0 + T::to_f64(*t1) * *w1,
        ([t0], [w0]) => T::to_f64(*t0) * *w0,
        _ => {
            let (mut a0, mut a1) = (0.0, 0.0);
            let (t_pairs, t_rem) = taps.as_chunks::<2>();
            let (w_pairs, w_rem) = ws.as_chunks::<2>();
            for (&[t0, t1], &[w0, w1]) in t_pairs.iter().zip(w_pairs) {
                a0 += T::to_f64(t0) * w0;
                a1 += T::to_f64(t1) * w1;
            }
            let mut sum = a0 + a1;
            if let (&[t], &[w]) = (t_rem, w_rem) {
                sum += T::to_f64(t) * w;
            }
            sum
        }
    }
}

/// Separable 2D convolution of `win` (starting at tap `(0, 0)`, row stride `stride`) with column
/// weights `ws_x` and row weights `ws_y`, using split accumulator chains.
#[inline(always)]
fn convolve_2d<T: crate::pixel::Pixel>(win: &[T], stride: usize, ws_x: &[f64], ws_y: &[f64]) -> f64 {
    let nx = ws_x.len();
    match ws_y {
        [wy0, wy1, wy2] => {
            let r0 = dot_taps(&win[..nx], ws_x) * *wy0;
            let r1 = dot_taps(&win[stride..stride + nx], ws_x) * *wy1;
            let r2 = dot_taps(&win[2 * stride..2 * stride + nx], ws_x) * *wy2;
            (r0 + r1) + r2
        }
        [wy0, wy1, wy2, wy3] => {
            let r0 = dot_taps(&win[..nx], ws_x) * *wy0;
            let r1 = dot_taps(&win[stride..stride + nx], ws_x) * *wy1;
            let r2 = dot_taps(&win[2 * stride..2 * stride + nx], ws_x) * *wy2;
            let r3 = dot_taps(&win[3 * stride..3 * stride + nx], ws_x) * *wy3;
            (r0 + r1) + (r2 + r3)
        }
        [wy0, wy1] => {
            let r0 = dot_taps(&win[..nx], ws_x) * *wy0;
            let r1 = dot_taps(&win[stride..stride + nx], ws_x) * *wy1;
            r0 + r1
        }
        [wy0] => dot_taps(&win[..nx], ws_x) * *wy0,
        _ => {
            let (mut acc0, mut acc1) = (0.0, 0.0);
            let mut row = 0;
            let (wy_pairs, wy_rem) = ws_y.as_chunks::<2>();
            for &[wy0, wy1] in wy_pairs {
                acc0 += dot_taps(&win[row..row + nx], ws_x) * wy0;
                acc1 += dot_taps(&win[row + stride..row + stride + nx], ws_x) * wy1;
                row += 2 * stride;
            }
            let mut acc = acc0 + acc1;
            if let &[wy] = wy_rem {
                acc += dot_taps(&win[row..row + nx], ws_x) * wy;
            }
            acc
        }
    }
}

/// GDAL's view of a type for `GDALDataTypeUnion()`: its size in bits, whether it is signed
/// (`GDALDataTypeIsSigned()`: floats are), and whether it is floating.
fn type_traits(t: DataType) -> (u32, bool, bool) {
    use DataType::{F32, F64, I8, I16, I32, I64, U8, U16, U32, U64};
    match t {
        U8 => (8, false, false),
        I8 => (8, true, false),
        U16 => (16, false, false),
        I16 => (16, true, false),
        U32 => (32, false, false),
        I32 => (32, true, false),
        U64 => (64, false, false),
        I64 => (64, true, false),
        F32 => (32, true, true),
        F64 => (64, true, true),
    }
}

/// `GDALFindDataType()`: the smallest type of `bits` bits, signed or not, floating or not.
fn find_type(bits: u32, signed: bool, floating: bool) -> DataType {
    use DataType::{F32, F64, I8, I16, I32, I64, U8, U16, U32, U64};
    match (floating, signed) {
        (true, _) if bits <= 32 => F32,
        (true, _) => F64,
        (false, false) => match bits {
            0..=8 => U8,
            9..=16 => U16,
            17..=32 => U32,
            33..=64 => U64,
            _ => F64,
        },
        (false, true) => match bits {
            0..=8 => I8,
            9..=16 => I16,
            17..=32 => I32,
            33..=64 => I64,
            _ => F64,
        },
    }
}

/// `GDALDataTypeUnion()` (GDAL 3.12): the smallest type holding every value of both types; an
/// integer and a float need twice the integer's bits, an unsigned and a signed integer of as many
/// bits twice those bits (UInt16 and Int16: Int32; Int16 and Float32: Float32; Int32 and Float32:
/// Float64).
fn type_union(a: DataType, b: DataType) -> DataType {
    let ((ba, sa, fa), (bb, sb, fb)) = (type_traits(a), type_traits(b));
    let bits = if fa != fb {
        let (float_bits, int_bits) = if fa { (ba, bb) } else { (bb, ba) };
        float_bits.max(2 * int_bits)
    } else if sa != sb {
        if !sa && ba < bb {
            bb
        } else if !sb && bb < ba {
            ba
        } else {
            let (signed_bits, unsigned_bits) = if sa { (ba, bb) } else { (bb, ba) };
            signed_bits.max(2 * unsigned_bits)
        }
    } else {
        ba.max(bb)
    };
    find_type(bits, sa || sb, fa || fb)
}

/// `GDALIsValueExactAs()`: whether `v` converts to `t` and back unchanged (NaN to the floats).
fn is_value_exact_as(v: f64, t: DataType) -> bool {
    match t {
        DataType::F64 => true,
        DataType::F32 => v.is_nan() || ((v.is_infinite() || v.abs() <= f32::MAX as f64) && (v as f32) as f64 == v),
        _ => {
            let (lo, hi) = super::type_range(t);
            v >= lo && v <= hi && v.trunc() == v
        }
    }
}

/// `GDALDataTypeUnionWithValue()` (not complex): `t` when it holds `v` exactly, else its union
/// with the smallest type that does (`GDALFindDataTypeForValue()`).
fn type_union_with_value(t: DataType, v: f64) -> DataType {
    if is_value_exact_as(v, t) {
        return t;
    }
    let floating = v.round() != v || v > u64::MAX as f64 || v < i64::MIN as f64;
    let in_range = |t: DataType| {
        let (lo, hi) = super::type_range(t);
        v >= lo && v <= hi
    };
    // GetMinBitsForValue().
    let bits = if v.round() == v {
        if in_range(DataType::U8) || in_range(DataType::I8) {
            8
        } else if in_range(DataType::I16) || in_range(DataType::U16) {
            16
        } else if in_range(DataType::I32) || in_range(DataType::U32) {
            32
        } else {
            64
        }
    } else if (v as f32) as f64 == v {
        32
    } else {
        64
    };
    type_union(t, find_type(bits, floating || v < 0.0, floating))
}

/// The source nodata values GDAL's warper uses: none when no band's value is exactly a value of
/// the source's type (`GDALWarpResolveWorkingDataType()` drops them then).
fn usable_src_nodata(nodata: Vec<Option<f64>>, src_type: DataType) -> Vec<Option<f64>> {
    if nodata.iter().any(Option::is_some) && nodata.iter().all(|n| n.is_some_and(|v| !is_value_exact_as(v, src_type))) {
        return vec![None; nodata.len()];
    }
    nodata
}

/// `GDALWarpResolveWorkingDataType()` (which rasterio's warps and warped VRTs leave to resolve):
/// the type GDAL's kernels read, compute and store in, the union of the output's and the source's
/// types and of the types holding the source and output nodata values, band by band. GDAL 3.12
/// starts the union at Byte (an Int8 source works in Int16); GDAL 3.13 at the first of these
/// types, Byte only without bands. GDAL picks its kernels by it (see [`has_no_mask_kernel`]) and
/// moves values off the nodata value in it (see [`Sink::value`]).
fn working_type(
    version: KernelVersion,
    out_type: DataType,
    src_type: DataType,
    src_nodata: &[Option<f64>],
    dst_nodata: &[Option<f64>],
) -> DataType {
    let union = |w: Option<DataType>, t: DataType| w.map_or(t, |w| type_union(w, t));
    let mut w = (version == KernelVersion::Gdal312).then_some(DataType::U8);
    for (band, nd) in src_nodata.iter().enumerate() {
        let mut t = type_union(union(w, out_type), src_type);
        if let Some(v) = nd {
            t = type_union_with_value(t, *v);
        }
        if let Some(v) = dst_nodata.get(band).or(dst_nodata.last()).copied().flatten() {
            t = type_union_with_value(t, v);
        }
        w = Some(t);
    }
    w.unwrap_or(DataType::U8)
}

/// The data type of the bands of a warped VRT created without one, and the source nodata values
/// its warp uses: GDAL 3.12's `GDALCreateWarpedVRT()` resolves the warp's working type
/// (`GDALWarpResolveWorkingDataType()`) before the VRT exists, from the source's type and the
/// source and output nodata values, drops source nodata values that no band's type holds, and
/// creates the bands in that type. So a Byte source with an output nodata value of -1 gives an
/// Int16 VRT, one of 300 a UInt16 VRT, and an Int8 source an Int16 VRT with GDAL 3.12, whose
/// resolution starts at Byte, but an Int8 one with GDAL 3.13, whose resolution starts at the
/// source's type. `src_nodata` has one value (or `None`) per band; `dst_nodata` one per band or
/// one for all.
pub fn warped_vrt_type(
    version: KernelVersion,
    src_type: DataType,
    src_nodata: Vec<Option<f64>>,
    dst_nodata: &[Option<f64>],
) -> (DataType, Vec<Option<f64>>) {
    let src_nodata = usable_src_nodata(src_nodata, src_type);
    // No output yet: the union with the output's type is the union with the source's again.
    (working_type(version, src_type, src_type, &src_nodata, dst_nodata), src_nodata)
}

/// `GDALCopyWords()`'s conversion of a working-type value to the output type: to a float type a
/// cast; to an integer type NaN to 0, then rounded half up (unsigned types) or half away from zero
/// (signed types) in the working type's precision, clamped and truncated; between integer types
/// clamped.
fn copy_word(v: f64, from: DataType, to: DataType) -> f64 {
    if from == to {
        return v;
    }
    match to {
        DataType::F64 => v,
        DataType::F32 => v as f32 as f64,
        _ => {
            let (lo, hi) = super::type_range(to);
            let (_, signed, _) = type_traits(to);
            match from {
                DataType::F32 => {
                    let f = v as f32;
                    if f.is_nan() {
                        return 0.0;
                    }
                    let r = if signed && f < 0.0 { f - 0.5 } else { f + 0.5 };
                    (r.clamp(lo as f32, hi as f32) as f64).trunc()
                }
                DataType::F64 => {
                    if v.is_nan() {
                        return 0.0;
                    }
                    let r = if signed && v < 0.0 { v - 0.5 } else { v + 0.5 };
                    r.clamp(lo, hi).trunc()
                }
                _ => v.clamp(lo, hi),
            }
        }
    }
}

/// Whether `GDALWarpKernel::PerformWarp()` (GDAL 3.12) has a kernel for this working type and
/// resampling method that runs without any mask (`GWK*NoMasksOrDstDensityOnly*`): those kernels
/// store values as computed, the others through `AvoidNoData()`.
fn has_no_mask_kernel(t: DataType, r: Resampling) -> bool {
    use Resampling::{Bilinear, Cubic, CubicSpline, Nearest};
    match t {
        DataType::U8 | DataType::I16 | DataType::U16 => matches!(r, Nearest | Bilinear | Cubic | CubicSpline),
        // The Float64 kernels are not compiled in (`INSTANTIATE_FLOAT64_SSE2_IMPL` is not defined).
        DataType::F32 => matches!(r, Nearest | Bilinear | Cubic),
        _ => false,
    }
}

/// Whether GDAL 3.12 runs one of its kernels without any mask ([`has_no_mask_kernel`]) on a
/// kernel run: only without a source mask and without an output validity mask, which
/// `WarpRegionToBuffer()` makes from the output nodata value for several bands always, and for one
/// band when the run's part of the output starts with a nodata pixel (`holds_nodata`: with
/// `INIT_DEST` at that value, or among the values the output already holds).
fn runs_without_masks(t: DataType, r: Resampling, dst_nodata: Option<f64>, bands: usize, holds_nodata: bool, src_masked: bool) -> bool {
    let dst_masked = dst_nodata.is_some() && (bands > 1 || holds_nodata);
    !src_masked && !dst_masked && has_no_mask_kernel(t, r)
}

/// Whether warped values equal to the output nodata value are moved off it, as GDAL 3.12's
/// `AvoidNoData()` moves them (see [`off_nodata`]) in every kernel but those without any mask
/// ([`runs_without_masks`]), for an output that starts at `init` (the rule [`Storage::sink`]
/// applies).
#[cfg(test)]
fn avoids_nodata(t: DataType, r: Resampling, dst_nodata: Option<f64>, bands: usize, init: f64, src_masked: bool) -> bool {
    let holds_nodata = dst_nodata.is_some_and(|nd| is_nodata(warp_round(init, t), nd));
    dst_nodata.is_some() && !runs_without_masks(t, r, dst_nodata, bands, holds_nodata, src_masked)
}

// ─── A grid warped region by region, as GDAL's warped VRT ───────────────────────────────────────

/// Pixels borrowed from their owner, in one of the types of [`RasterData`]: the bands of a source
/// window that [`RegionWarp::warp`] reads where they are, `width * height` values per band, band
/// after band. A `&RasterData` converts to it without a copy.
#[derive(Clone, Copy, Debug)]
pub enum RasterDataRef<'a> {
    /// Unsigned 8-bit values.
    U8(&'a [u8]),
    /// Signed 8-bit values.
    I8(&'a [i8]),
    /// Unsigned 16-bit values.
    U16(&'a [u16]),
    /// Signed 16-bit values.
    I16(&'a [i16]),
    /// Unsigned 32-bit values.
    U32(&'a [u32]),
    /// Signed 32-bit values.
    I32(&'a [i32]),
    /// Unsigned 64-bit values.
    U64(&'a [u64]),
    /// Signed 64-bit values.
    I64(&'a [i64]),
    /// 32-bit floating-point values.
    F32(&'a [f32]),
    /// 64-bit floating-point values.
    F64(&'a [f64]),
}

/// Runs `$body` with `$v` bound to the borrowed pixels, a slice of their own type.
macro_rules! with_ref {
    ($data:expr, $v:ident => $body:expr) => {
        match $data {
            RasterDataRef::U8($v) => $body,
            RasterDataRef::I8($v) => $body,
            RasterDataRef::U16($v) => $body,
            RasterDataRef::I16($v) => $body,
            RasterDataRef::U32($v) => $body,
            RasterDataRef::I32($v) => $body,
            RasterDataRef::U64($v) => $body,
            RasterDataRef::I64($v) => $body,
            RasterDataRef::F32($v) => $body,
            RasterDataRef::F64($v) => $body,
        }
    };
}

impl<'a> From<&'a RasterData> for RasterDataRef<'a> {
    fn from(data: &'a RasterData) -> Self {
        match data {
            RasterData::U8(v) => Self::U8(v),
            RasterData::I8(v) => Self::I8(v),
            RasterData::U16(v) => Self::U16(v),
            RasterData::I16(v) => Self::I16(v),
            RasterData::U32(v) => Self::U32(v),
            RasterData::I32(v) => Self::I32(v),
            RasterData::U64(v) => Self::U64(v),
            RasterData::I64(v) => Self::I64(v),
            RasterData::F32(v) => Self::F32(v),
            RasterData::F64(v) => Self::F64(v),
        }
    }
}

impl RasterDataRef<'_> {
    /// The number of values.
    pub fn len(self) -> usize {
        with_ref!(self, v => v.len())
    }

    /// Whether there are no values.
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// The type of the values.
    pub fn data_type(self) -> DataType {
        match self {
            Self::U8(_) => DataType::U8,
            Self::I8(_) => DataType::I8,
            Self::U16(_) => DataType::U16,
            Self::I16(_) => DataType::I16,
            Self::U32(_) => DataType::U32,
            Self::I32(_) => DataType::I32,
            Self::U64(_) => DataType::U64,
            Self::I64(_) => DataType::I64,
            Self::F32(_) => DataType::F32,
            Self::F64(_) => DataType::F64,
        }
    }
}

/// A source level (a raster or one of its overviews) warped into a grid one region at a time, as
/// GDAL's warped VRT (`VRTWarpedDataset`) warps it: each region (a block, or a whole read) is one
/// `GDALWarpOperation::WarpRegionToBuffer()`, from the source window
/// `GDALWarpOperation::ComputeSourceWindow()` computes for it, with GDAL's approximate transformer
/// applied to the region's rows in the grid's pixel coordinates.
///
/// Validity follows GDAL 3.12's `WarpRegionToBuffer()` with the warp options rasterio's `WarpedVRT`
/// sets (`UNIFIED_SRC_NODATA=YES`): with source nodata values, a pixel is invalid where every band
/// is nodata, and no pixel is when a band has no nodata pixel in the window; without them, the
/// source's per-dataset mask, when one is given.
pub struct RegionWarp {
    t: GenImgProj,
    strict_coordinates: bool,
    src_w: usize,
    src_h: usize,
    resampling: Resampling,
    error_threshold: f64,
    out_type: DataType,
    src_nodata: Vec<Option<f64>>,
    dst_nodata: Option<f64>,
    translation: bool,
    kernel_version: KernelVersion,
    grid_invariant: bool,
    periodic_longitude: bool,
    sum_scale: f64,
    source_extra: Option<usize>,
    sample_all: bool,
    resolve_working_type: bool,
    /// The last source window [`RegionWarp::source_window`] computed, with the region and
    /// destination grid it was computed for, so that [`RegionWarp::warp`] reuses it instead of
    /// transforming the region's pixels again: one region at a time, the last one asked for.
    window_cache: std::sync::Mutex<Option<WindowCache>>,
}

/// A source window `(x, y, width, height, fill, raw_w, raw_h)`, as the context computes it.
type SourceWindow = (usize, usize, usize, usize, f64, f64, f64);

/// A cached [`RegionWarp::source_window`] result: the region, the destination geotransform, and
/// the full window `(x, y, width, height, _, raw_w, raw_h)` the context computes, and whether it
/// is a `WarpContext::sampled_source_window`.
struct WindowCache {
    region: (usize, usize, usize, usize),
    dst_gt: [f64; 6],
    full: SourceWindow,
    sampled: bool,
}

impl RegionWarp {
    /// Drops the cached source window, for the builders that change how windows are computed.
    fn clear_window_cache(&self) {
        *self.window_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Reproduces the resampling of another GDAL release than the configured one (see
    /// [`KernelVersion::configured`], read when the warp is created).
    pub fn with_kernel_version(mut self, kernel_version: KernelVersion) -> Self {
        self.clear_window_cache();
        self.kernel_version = kernel_version;
        self
    }

    /// Selects grid-invariant sampling, or GDAL's chunk-dependent reference sampling.
    pub fn with_grid_invariance(mut self, enabled: bool) -> Self {
        self.clear_window_cache();
        self.grid_invariant = enabled;
        self
    }

    /// Selects periodic columns for a source covering one turn of longitude (the default), or
    /// finite edges (see [`WarpOptions::periodic_longitude`]).
    pub fn with_periodic_longitude(mut self, enabled: bool) -> Self {
        self.clear_window_cache();
        self.periodic_longitude = enabled;
        self
    }

    /// Counts each source pixel of a `sum` for `scale` pixels of the full resolution: the source
    /// pixels a pixel of the level warped stands for, `(W / w) * (H / h)` for a `w` x `h` overview
    /// of a `W` x `H` raster. 1 by default. Must be positive and finite; [`Self::warp`]
    /// rejects invalid scales before allocating the output.
    pub fn with_sum_scale(mut self, scale: f64) -> Self {
        self.clear_window_cache();
        self.sum_scale = scale;
        self
    }

    /// Adds extra source pixels around each region's source window (`SOURCE_EXTRA`).
    pub fn with_source_extra(mut self, extra: Option<usize>) -> Self {
        self.clear_window_cache();
        self.source_extra = extra;
        self
    }

    /// Samples every point along each region's edges when computing its source window
    /// (`SAMPLE_STEPS=ALL`).
    pub fn with_sample_steps_all(mut self, enabled: bool) -> Self {
        self.clear_window_cache();
        self.sample_all = enabled;
        self
    }

    /// Applies coordinate operation options (`ALLOW_BALLPARK`, `ONLY_BEST`...) to the
    /// transformation between `src_srs` and `dst_srs`, the CRSs the warp was made with.
    ///
    /// # Errors
    /// When they leave no coordinate operation between the CRSs.
    pub fn with_transform_options(mut self, src_srs: &SpatialRef, dst_srs: &SpatialRef, options: &TransformOptions) -> Result<Self> {
        self.clear_window_cache();
        self.t.sum_batches.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
        self.t.ct = GenImgProj::coordinate_transformers(src_srs, dst_srs, options)?;
        self.strict_coordinates = self.t.ct.is_some() && (options.only_best || options.allow_ballpark == Some(false));
        Ok(self)
    }

    /// Resolves GDAL's working data type from the source and output types and nodata values,
    /// and keeps multi-band nodata avoidance chunk-independent, matching [`warp`].
    pub fn with_resolved_working_type(mut self, enabled: bool) -> Self {
        self.resolve_working_type = enabled;
        self
    }

    /// The full-resolution source pixels each pixel of the warped source stands for, `(W / w,
    /// H / h)` for a `w` x `h` overview of a `W` x `H` raster: a GCP- or RPC-georeferenced source
    /// scales its pixel coordinates by it before transforming, as the warp of an overview level
    /// does. 1 by default; only GCP- and RPC-georeferenced sources use it. Each must be positive
    /// and finite, whatever the source: [`Self::source_window`] gives `None` for an invalid scale and
    /// [`Self::warp`] rejects it before allocating the output.
    pub fn with_src_scale(mut self, scale: (f64, f64)) -> Self {
        // The sums' cached corners were transformed at the previous scale.
        self.t.sum_batches.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
        self.clear_window_cache();
        self.t.src_scale = scale;
        self
    }

    /// Re-targets the warp to another destination grid georeferenced by `gt`, keeping the source
    /// and its transformer, as GDAL 3.12's `GDALSetGenImgProjTransformerDstGeoTransform()`
    /// re-targets one:
    /// the source windows ([`RegionWarp::source_window`]) and warps ([`RegionWarp::warp`]) of
    /// regions of the new grid come out as a [`RegionWarp::new`] made with `gt` gives them.
    pub fn set_dst_gt(&mut self, gt: [f64; 6]) {
        self.t.set_dst_gt(gt);
        self.translation = self.t.src_gcp.is_none() && self.t.ct.is_none() && is_pixel_translation(&self.t.src_gt, &gt);
        self.clear_window_cache();
    }

    /// A warp of the bands of a source of `src_size` pixels, georeferenced by `src_gt` in
    /// `src_srs`, into a grid georeferenced by `dst_gt` in `dst_srs`. `src_nodata` has one value
    /// (or `None`) per band.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        src_size: (usize, usize),
        src_gt: [f64; 6],
        src_srs: &SpatialRef,
        dst_srs: &SpatialRef,
        dst_gt: [f64; 6],
        resampling: Resampling,
        error_threshold: f64,
        out_type: DataType,
        src_nodata: Vec<Option<f64>>,
        dst_nodata: Option<f64>,
    ) -> Result<Self> {
        if src_nodata.is_empty() {
            return Err(Error::InvalidArgument("no bands to warp".into()));
        }
        let mut t = GenImgProj::new(src_gt, src_srs, dst_srs)?;
        t.set_dst_gt(dst_gt);
        let translation = t.ct.is_none() && is_pixel_translation(&src_gt, &dst_gt);
        Ok(Self {
            t,
            strict_coordinates: false,
            src_w: src_size.0,
            src_h: src_size.1,
            resampling,
            error_threshold,
            out_type,
            src_nodata,
            dst_nodata,
            translation,
            kernel_version: KernelVersion::configured(),
            grid_invariant: grid_invariant_configured(),
            periodic_longitude: true,
            sum_scale: 1.0,
            source_extra: None,
            sample_all: false,
            resolve_working_type: false,
            window_cache: std::sync::Mutex::new(None),
        })
    }

    /// As [`RegionWarp::new`], for a source georeferenced by GCPs instead of a geotransform, as
    /// `GDALAutoCreateWarpedVRTEx()` warps a dataset that has GCPs and no geotransform.
    #[allow(clippy::too_many_arguments)]
    pub fn with_gcps(
        src_size: (usize, usize),
        gcps: super::gcp::GcpTransformer,
        src_srs: &SpatialRef,
        dst_srs: &SpatialRef,
        dst_gt: [f64; 6],
        resampling: Resampling,
        error_threshold: f64,
        out_type: DataType,
        src_nodata: Vec<Option<f64>>,
        dst_nodata: Option<f64>,
    ) -> Result<Self> {
        if src_nodata.is_empty() {
            return Err(Error::InvalidArgument("no bands to warp".into()));
        }
        let mut t = GenImgProj::with_gcps(src_srs, dst_srs, gcps)?;
        t.set_dst_gt(dst_gt);
        Ok(Self {
            t,
            strict_coordinates: false,
            src_w: src_size.0,
            src_h: src_size.1,
            resampling,
            error_threshold,
            out_type,
            src_nodata,
            dst_nodata,
            translation: false,
            kernel_version: KernelVersion::configured(),
            grid_invariant: grid_invariant_configured(),
            periodic_longitude: true,
            sum_scale: 1.0,
            source_extra: None,
            sample_all: false,
            resolve_working_type: false,
            window_cache: std::sync::Mutex::new(None),
        })
    }

    /// As [`RegionWarp::new`], for a source georeferenced by RPCs instead of a geotransform, as
    /// `GDALAutoCreateWarpedVRTEx()` warps a dataset that has RPCs and neither a geotransform nor
    /// GCPs: GDAL's RPC transformer (`GDALCreateGenImgProjTransformer2()` with `SRC_METHOD=RPC`)
    /// gives positions in `src_srs`, WGS 84 longitudes and latitudes unless the caller says
    /// otherwise (`SRC_SRS`).
    ///
    /// `rpc` may be shared: pass an `Arc<RpcTransformer>` to warp several regions or grids with
    /// one transformer (and one loaded DEM); a plain `RpcTransformer` is moved in and wrapped in
    /// an `Arc` here.
    #[allow(clippy::too_many_arguments)]
    pub fn with_rpc(
        src_size: (usize, usize),
        rpc: impl Into<std::sync::Arc<super::rpc::RpcTransformer>>,
        src_srs: &SpatialRef,
        dst_srs: &SpatialRef,
        dst_gt: [f64; 6],
        resampling: Resampling,
        error_threshold: f64,
        out_type: DataType,
        src_nodata: Vec<Option<f64>>,
        dst_nodata: Option<f64>,
    ) -> Result<Self> {
        if src_nodata.is_empty() {
            return Err(Error::InvalidArgument("no bands to warp".into()));
        }
        let mut t = GenImgProj::with_georef(src_srs, dst_srs, Georef::Rpc(rpc.into()), &Default::default())?;
        t.set_dst_gt(dst_gt);
        Ok(Self {
            t,
            strict_coordinates: false,
            src_w: src_size.0,
            src_h: src_size.1,
            resampling,
            error_threshold,
            out_type,
            src_nodata,
            dst_nodata,
            translation: false,
            kernel_version: KernelVersion::configured(),
            grid_invariant: grid_invariant_configured(),
            periodic_longitude: true,
            sum_scale: 1.0,
            source_extra: None,
            sample_all: false,
            resolve_working_type: false,
            window_cache: std::sync::Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn context(&self) -> WarpContext<'_> {
        self.context_for(&self.t, &self.src_nodata)
    }

    fn context_for<'a>(&self, t: &'a GenImgProj, src_nodata: &'a [Option<f64>]) -> WarpContext<'a> {
        WarpContext {
            t,
            approx: Approx { base: t, max_error: self.error_threshold, check_aliasing: self.grid_invariant },
            src_w: self.src_w,
            src_h: self.src_h,
            resampling: self.resampling,
            translation: self.translation,
            memory_limit: f64::INFINITY,
            resident: false,
            guessed: false,
            missed: std::sync::atomic::AtomicBool::new(false),
            bands: src_nodata.len(),
            out_bits: self.out_type.size_bytes() * 8,
            source_bits: self.out_type.size_bytes() * src_nodata.len() * 8,
            src_has_nodata: src_nodata.iter().any(Option::is_some),
            src_has_alpha: false,
            dst_has_alpha: false,
            // A warped VRT's validity is unified (rasterio's UNIFIED_SRC_NODATA=YES, see
            // `RegionWarp::validity`), through `unified_center`.
            global_validity: false,
            dst_has_nodata: self.dst_nodata.is_some(),
            cutline: false,
            unified_center: false,
            kernel_version: self.kernel_version,
            grid_invariant: self.grid_invariant,
            periodic_longitude: self.periodic_longitude,
            source_extra: self.source_extra,
            sample_all: self.sample_all,
            src_grid: std::sync::OnceLock::new(),
            poles: std::sync::OnceLock::new(),
            sum_scale: self.sum_scale,
            seq_accum: self.resolve_working_type,
            shared_window: None,
            whole_window_valid: std::sync::OnceLock::new(),
            area_tolerance: std::sync::OnceLock::new(),
        }
    }

    /// The source window `(x, y, width, height)` that a region `(x, y, width, height)` of the
    /// grid reads (GDAL's `ComputeSourceWindow()`, with room for the kernel). `None` when the
    /// region cannot be transformed (GDAL then leaves it at its initial value); an empty window
    /// when it falls outside the source or either region dimension is zero. A large region's
    /// window may hold a margin around what its kernels read: usually a few pixels, more where the
    /// output is much coarser or the transformation stretches it.
    pub fn source_window(&self, region: (usize, usize, usize, usize)) -> Option<(usize, usize, usize, usize)> {
        self.source_window_checked(region).ok().flatten()
    }

    /// Like [`Self::source_window`], returning strict coordinate-operation failures as errors.
    pub fn source_window_checked(&self, region: (usize, usize, usize, usize)) -> Result<Option<(usize, usize, usize, usize)>> {
        // An unusable source scale (see [`Self::with_src_scale`]) transforms nothing.
        if !self.t.src_scale_valid() {
            return Ok(None);
        }
        let strict = self.strict_coordinates.then(|| self.t.with_policy_capture());
        let context = self.context_for(strict.as_ref().unwrap_or(&self.t), &self.src_nodata);
        let full = self.source_window_full(&context, region)?;
        Ok(full.map(|((sx, sy, sw, sh, ..), _)| (sx, sy, sw, sh)))
    }

    /// The full source window `(x, y, width, height, _, raw_w, raw_h)` of `region`, from the
    /// cache of the last [`RegionWarp::source_window`] call when it was for this region under the
    /// current destination grid, else computed now (and cached). The flag tells whether it is a
    /// [`WarpContext::sampled_source_window`].
    fn source_window_full(&self, ctx: &WarpContext<'_>, region: (usize, usize, usize, usize)) -> Result<Option<(SourceWindow, bool)>> {
        let (dx, dy, dw, dh) = region;
        if dw == 0 || dh == 0 {
            // Public source_window accepts empty regions; warp returns before using their raw sizes.
            return Ok(Some(((0, 0, 0, 0, 0.0, 0.0, 0.0), false)));
        }
        {
            let cache = self.window_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = &*cache
                && c.region == region
                && c.dst_gt == self.t.dst_gt
            {
                return Ok(Some((c.full, c.sampled)));
            }
        }
        let sampled = ctx.sampled_source_window(dx, dy, dw, dh);
        let full = sampled.or_else(|| ctx.source_window(dx, dy, dw, dh));
        ctx.t.take_policy_error()?;
        let sampled = sampled.is_some();
        if let Some(full) = full {
            *self.window_cache.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(WindowCache { region, dst_gt: self.t.dst_gt, full, sampled });
        }
        Ok(full.map(|full| (full, sampled)))
    }

    /// Warps a region of the grid. `data` holds the bands of the source window
    /// [`RegionWarp::source_window`] gives for the region (`width * height` values each, in the
    /// source's type); `mask` (`width * height`, true where valid) is the source's per-dataset
    /// mask, used without nodata values. Pixels no valid source pixel reaches keep `init`, the
    /// value the output starts from (GDAL's `INIT_DEST`), which also decides, for one band with
    /// an output nodata value, whether GDAL makes an output validity mask (see
    /// `runs_without_masks`).
    ///
    /// With `padded_scale`, the kernel's scale is computed from the whole (padded) source window,
    /// as GDAL 3.12's `VRTWarpedDataset::IRasterIO()` has it: its call to
    /// `WarpRegionToBuffer()` resolves to the overload that takes the window's extra sizes as
    /// progress arguments, so the warp sees no extra size. Block reads
    /// (`VRTWarpedDataset::ProcessBlock()`) compute the scale from the unpadded window.
    ///
    /// `data` is read where it is, a `&RasterData` or pixels borrowed from another owner
    /// ([`RasterDataRef`]), without a copy: the window is held once.
    ///
    /// Returns the region's bands in the output type, and which of its pixels were warped.
    /// An empty region returns typed empty data and validity without inspecting source pixels.
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] when `window` is not the region's, or `data` or `mask` not of its
    /// size. [`Error::Unsupported`] when the window [`RegionWarp::source_window`] estimated for a
    /// large region misses a pixel the warp reads, which no smooth transformation should cause:
    /// without [grid invariance](RegionWarp::with_grid_invariance) the window is not estimated.
    pub fn warp<'a>(
        &self,
        region: (usize, usize, usize, usize),
        window: (usize, usize, usize, usize),
        data: impl Into<RasterDataRef<'a>>,
        mask: Option<&[bool]>,
        init: f64,
        padded_scale: bool,
    ) -> Result<(RasterData, Vec<bool>)> {
        self.warp_bands_with_progress(region, window, data, mask, &self.src_nodata, init, padded_scale, None, None)
    }

    /// As [`RegionWarp::warp`], with cooperative cancellation and optional intermediate row
    /// progress reporting in `(0.0, 1.0)`.
    #[allow(clippy::too_many_arguments)]
    pub fn warp_with_progress<'a>(
        &self,
        region: (usize, usize, usize, usize),
        window: (usize, usize, usize, usize),
        data: impl Into<RasterDataRef<'a>>,
        mask: Option<&[bool]>,
        init: f64,
        padded_scale: bool,
        cancel: Option<&Cancellation>,
        progress: Option<&ProgressCallback>,
    ) -> Result<(RasterData, Vec<bool>)> {
        self.warp_bands_with_progress(region, window, data, mask, &self.src_nodata, init, padded_scale, cancel, progress)
    }

    /// As [`RegionWarp::warp`], warping a subset of bands whose per-band source nodata values are
    /// given by `src_nodata` while reusing this warper's transformer and cached source window.
    ///
    /// Destination mask decisions (`runs_without_masks`) still use the full band count configured
    /// at construction (`self.src_nodata.len()`) so subset warps match full-band warps when bands
    /// are independent. Subset warps (`src_nodata.len() != self.src_nodata.len()`) reject unified
    /// masking or resolved-working-type mode combined with `dst_nodata`, where full-band warps
    /// apply `avoid_all_nodata` across every band and cannot be reproduced from a subset alone.
    #[allow(clippy::too_many_arguments)]
    pub fn warp_bands<'a>(
        &self,
        region: (usize, usize, usize, usize),
        window: (usize, usize, usize, usize),
        data: impl Into<RasterDataRef<'a>>,
        mask: Option<&[bool]>,
        src_nodata: &[Option<f64>],
        init: f64,
        padded_scale: bool,
    ) -> Result<(RasterData, Vec<bool>)> {
        self.warp_bands_with_progress(region, window, data, mask, src_nodata, init, padded_scale, None, None)
    }

    /// As [`RegionWarp::warp_bands`], with cooperative cancellation and optional intermediate row
    /// progress reporting.
    ///
    /// `cancel`, when given, is checked before allocating output buffers and across output rows;
    /// `progress`, when given, receives intermediate fractions in `(0.0, 1.0)` on the calling
    /// thread as row batches finish, and returning `false` cancels with [`Error::Cancelled`].
    #[allow(clippy::too_many_arguments)]
    pub fn warp_bands_with_progress<'a>(
        &self,
        region: (usize, usize, usize, usize),
        window: (usize, usize, usize, usize),
        data: impl Into<RasterDataRef<'a>>,
        mask: Option<&[bool]>,
        src_nodata: &[Option<f64>],
        init: f64,
        padded_scale: bool,
        cancel: Option<&Cancellation>,
        progress: Option<&ProgressCallback>,
    ) -> Result<(RasterData, Vec<bool>)> {
        let cancel = cancel.filter(|c| !c.is_empty());
        if let Some(c) = cancel {
            c.check()?;
        }
        let data = data.into();
        if src_nodata.is_empty() {
            return Err(Error::InvalidArgument("no bands to warp".into()));
        }
        if !(self.sum_scale.is_finite() && self.sum_scale > 0.0) {
            return Err(Error::InvalidArgument(format!("the sum scale must be a positive number, not {}", self.sum_scale)));
        }
        if !self.t.src_scale_valid() {
            let (scale_x, scale_y) = self.t.src_scale;
            return Err(Error::InvalidArgument(format!("the source scale must be positive and finite, not ({scale_x}, {scale_y})")));
        }
        let (dx, dy, dw, dh) = region;
        if dw == 0 || dh == 0 {
            return Ok((RasterData::new_filled(self.out_type, 0, 0.0), Vec::new()));
        }
        let bands = src_nodata.len();
        let n = dw * dh;
        let fill = warp_round(init, self.out_type);
        let mut out = RasterData::new_filled(self.out_type, n * bands, fill);
        let mut written = vec![false; n];
        let effective_nodata;
        let src_nodata = if self.resolve_working_type {
            effective_nodata = usable_src_nodata(src_nodata.to_vec(), data.data_type());
            effective_nodata.as_slice()
        } else {
            src_nodata
        };
        let strict = self.strict_coordinates.then(|| self.t.with_policy_capture());
        let mut ctx = self.context_for(strict.as_ref().unwrap_or(&self.t), src_nodata);
        let prog = progress.map(|cb| Progress::new(cb.clone()));
        let chunk_progress = prog.as_ref().map(|p| ChunkProgress { progress: p, base: 0.0, span: 1.0 });
        if let Some(((sx, sy, sw, sh, _, raw_w, raw_h), sampled)) = self.source_window_full(&ctx, region)?
            && sw > 0
            && sh > 0
        {
            if (sx, sy, sw, sh) != window {
                return Err(Error::InvalidArgument(format!("{window:?} is not the source window of the region {region:?}")));
            }
            let sn = sw * sh;
            if data.len() != sn * bands || mask.is_some_and(|m| m.len() != sn) {
                return Err(Error::InvalidArgument("the source window's pixels do not match its size".into()));
            }
            // Whether a band has nodata pixels decides how the whole region's values are moved off
            // the output nodata: those that only the margin of a sampled window holds do not count.
            // The windows of the region's first and last rows are inside its exact window, and are
            // looked at first: they mostly hold such a pixel when it does.
            let parts = [(dx, dy, dw, 1), (dx, dy + dh - 1, dw, 1), region];
            let exact: [std::cell::OnceCell<Option<SourceWindow>>; 3] = Default::default();
            let reads_invalid = |m: &[bool]| {
                m.contains(&false)
                    && (!sampled
                        || parts.iter().zip(&exact).any(|(&(x, y, w, h), exact)| {
                            exact.get_or_init(|| ctx.source_window(x, y, w, h)).is_some_and(|(x, y, w, h, ..)| {
                                let (left, right) = (x.max(sx), (x + w).min(sx + sw));
                                left < right
                                    && (y.max(sy)..(y + h).min(sy + sh))
                                        .any(|r| m[(r - sy) * sw + left - sx..(r - sy) * sw + right - sx].contains(&false))
                            })
                        }))
            };
            // As `reproject`, which gives none: a mask valid everywhere in the exact window is no mask.
            let mask = mask.filter(|m| !self.resolve_working_type || reads_invalid(m));
            let (valid, unified) = self.validity_for(data, sn, mask, src_nodata, reads_invalid);
            if bands != self.src_nodata.len() && self.dst_nodata.is_some() && (unified || self.resolve_working_type) {
                return Err(Error::InvalidArgument(
                    "subset band warps cannot combine coupled multi-band nodata avoidance with destination nodata".into(),
                ));
            }
            ctx.unified_center = unified;
            // The warp checks that a sampled window holds every source pixel it reads.
            ctx.guessed = sampled;
            let (raw_w, raw_h) = if padded_scale { (sw as f64, sh as f64) } else { (raw_w, raw_h) };
            let chunk = Chunk { dx, dy, dw, dh, sx, sy, sw, sh, raw_w, raw_h, frame: None };
            let (work_type, src_masked, holds_nodata, avoid_nodata, avoid_all_nodata) = if self.resolve_working_type {
                let work_type = working_type(self.kernel_version, self.out_type, data.data_type(), src_nodata, &[self.dst_nodata]);
                let src_masked = valid.iter().any(Option::is_some) || src_nodata.iter().any(Option::is_some);
                let holds_nodata = self.dst_nodata.is_some_and(|nd| is_nodata(warp_round(init, work_type), nd));
                let unified_multiband = bands > 1;
                (work_type, src_masked, holds_nodata, unified_multiband.then_some(false), unified_multiband)
            } else {
                let src_masked = valid.iter().any(Option::is_some);
                let holds_nodata = self.dst_nodata.is_some_and(|nd| is_nodata(warp_round(init, self.out_type), nd));
                // As `Warp::context`: GDAL 3.12.2 moves only a pixel whose every band is at nodata.
                // For a band subset without unified masking, keep the full band count's
                // `runs_without_masks` decision so subset warps match full-band warps.
                let avoid_nodata = if bands > 1 && unified {
                    Some(false)
                } else if bands != self.src_nodata.len() && self.dst_nodata.is_some() {
                    let no_masks = runs_without_masks(
                        self.out_type,
                        self.resampling,
                        self.dst_nodata,
                        self.src_nodata.len(),
                        holds_nodata,
                        src_masked,
                    );
                    Some(!no_masks)
                } else {
                    None
                };
                (self.out_type, src_masked, holds_nodata, avoid_nodata, bands > 1 && unified)
            };
            // A warped VRT's bands are of its working type (rasterio sets it to the VRT's type);
            // `reproject` resolves the working type from source, output, and nodata values.
            let storage = Storage {
                work_type,
                out_type: self.out_type,
                dst_nodata: vec![self.dst_nodata],
                resampling: self.resampling,
                bands,
                src_masked,
                avoid_nodata,
                avoid_all_nodata,
            };
            let mut sink = storage.sink(holds_nodata);
            // Nearest values of another type or working type are still rounded and clamped by `Sink::value`.
            sink.keeps_source_values &= data.data_type() == self.out_type && work_type == self.out_type;
            if data.data_type() == self.out_type && work_type == self.out_type {
                // Write directly into `out` in its own type, skipping an `f64` staging buffer and
                // second conversion pass.
                macro_rules! warp_same_type {
                    ($($variant:ident),*) => {
                        match (data, &mut out) {
                            $(
                                (RasterDataRef::$variant(v), RasterData::$variant(dst)) => {
                                    let typed: Vec<&[_]> = (0..bands).map(|b| &v[b * sn..(b + 1) * sn]).collect();
                                    let src = SrcData {
                                        bands: &typed,
                                        valid: &valid,
                                        density: None,
                                        alpha_valid: None,
                                        shared_valid: None,
                                        width: sw,
                                        origin: (sx, sy),
                                    };
                                    let rows = flat_chunk_rows(dst, &mut written, dw, dh, bands);
                                    ctx.warp_chunk(&chunk, &src, &sink, rows, cancel, chunk_progress)?;
                                }
                            )*
                            _ => unreachable!("source and output data types matched"),
                        }
                    };
                }
                warp_same_type!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
            } else {
                let mut staged: Vec<Vec<f64>> = vec![vec![fill; n]; bands];
                with_ref!(data, v => {
                    let typed: Vec<&[_]> = (0..bands).map(|b| &v[b * sn..(b + 1) * sn]).collect();
                    let src = SrcData {
                        bands: &typed,
                        valid: &valid,
                        density: None,
                        alpha_valid: None,
                        shared_valid: None,
                        width: sw,
                        origin: (sx, sy),
                    };
                    ctx.warp_chunk(
                        &chunk,
                        &src,
                        &sink,
                        chunk_rows(&mut staged, None, Some(&mut written), dw, &Chunk { dx: 0, dy: 0, ..chunk }),
                        cancel,
                        chunk_progress,
                    )
                })?;
                crate::pixel::with_data!(&mut out, v => {
                    for (b, band) in staged.iter().enumerate() {
                        for (o, x) in v[b * n..(b + 1) * n].iter_mut().zip(band) {
                            *o = *x as _;
                        }
                    }
                });
            }
            ctx.t.take_policy_error()?;
            if ctx.missed.load(Ordering::Relaxed) {
                return Err(Error::Unsupported(format!(
                    "the source window {window:?} of the region {region:?} misses source pixels it reads: \
                     warp with `grid_invariant=False` or `TERRIO_WARP_GRID=GDAL`, which read the exact window"
                )));
            }
            sink.finish();
        }
        Ok((out, written))
    }

    /// The validity of the window's pixels, band by band, as GDAL 3.12's `WarpRegionToBuffer()`
    /// builds it, and whether it is a unified mask (the same for every band, GDAL's
    /// `panUnifiedSrcValid`). With source nodata values: each band's `GDALWarpNoDataMasker()`
    /// mask; no mask when every band is valid everywhere; one band's mask as the unified mask;
    /// with several bands, as rasterio sets `UNIFIED_SRC_NODATA=YES`, only the unified mask,
    /// valid where any band is (so a band valid everywhere makes every pixel valid, and a band's
    /// own nodata values are warped where another band is valid). Without nodata values, `mask`.
    /// `reads_invalid` tells whether the region reads a pixel that a band's mask leaves out.
    fn validity_for(
        &self,
        data: RasterDataRef<'_>,
        sn: usize,
        mask: Option<&[bool]>,
        src_nodata: &[Option<f64>],
        reads_invalid: impl Fn(&[bool]) -> bool,
    ) -> (Vec<Option<Vec<bool>>>, bool) {
        let bands = src_nodata.len();
        if src_nodata.iter().all(Option::is_none) {
            return (vec![mask.map(<[bool]>::to_vec); bands], mask.is_some());
        }
        let per_band: Vec<Option<Vec<bool>>> = with_ref!(data, v => {
            (0..bands)
                .map(|b| {
                    let nd = src_nodata[b]?;
                    let m: Vec<bool> = v[b * sn..(b + 1) * sn].iter().map(|x| !is_nodata(crate::pixel::Pixel::to_f64(*x), nd)).collect();
                    // GDALWarpNoDataMasker(): a band without nodata pixels needs no mask.
                    reads_invalid(&m).then_some(m)
                })
                .collect()
        });
        let ext = self.resolve_working_type.then_some(mask).flatten();
        if per_band.iter().all(Option::is_none) {
            // Every band valid everywhere with respect to nodata.
            if let Some(ext) = ext
                && ext.iter().any(|v| !*v)
            {
                return (vec![Some(ext.to_vec()); bands], true);
            }
            return (per_band, false);
        }
        if bands == 1 {
            // A single band's mask is the unified mask.
            if let Some(ext) = ext {
                let mut combined = per_band[0].clone().unwrap_or_else(|| vec![true; sn]);
                for (u, &v) in combined.iter_mut().zip(ext) {
                    *u &= v;
                }
                return (vec![Some(combined)], true);
            }
            return (per_band, true);
        }
        // UNIFIED_SRC_NODATA: a pixel is valid when any band is (GDAL 3.12 allocates every band's
        // mask, so a band without nodata pixels is valid everywhere rather than left out).
        let mut unified = vec![false; sn];
        for m in &per_band {
            match m {
                Some(m) => unified.iter_mut().zip(m).for_each(|(u, v)| *u |= *v),
                None => unified.fill(true),
            }
        }
        if let Some(ext) = ext {
            for (u, &v) in unified.iter_mut().zip(ext) {
                *u &= v;
            }
            if unified.iter().all(|x| *x) {
                return (vec![None; bands], false);
            }
        }
        (vec![Some(unified); bands], true)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod overview_tests;

#[cfg(test)]
mod reach_tests;
