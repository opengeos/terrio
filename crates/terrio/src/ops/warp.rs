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
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

mod lookup;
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
    /// The output resolution `(x, y)`, both positive (`-tr`).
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
    ct: Option<(Transformer, Transformer)>,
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
        let ct = if same_crs(src_srs, dst_srs) {
            None
        } else {
            Some((
                Transformer::with_options(src_srs, dst_srs, options)?,
                Transformer::with_options(dst_srs, src_srs, options)?.with_reverse_degree_division(),
            ))
        };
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
            sum_batches: Default::default(),
        })
    }

    /// A transformer whose source is georeferenced by GCPs or RPCs.
    fn with_georef(src_srs: &SpatialRef, dst_srs: &SpatialRef, g: Georef) -> Result<Self> {
        let mut t = Self::new(IDENTITY, src_srs, dst_srs)?;
        t.src_gcp = Some(g);
        t.src_poles_srs = None;
        Ok(t)
    }

    /// A transformer whose source is georeferenced by GCPs.
    fn with_gcps(src_srs: &SpatialRef, dst_srs: &SpatialRef, gcps: super::gcp::GcpTransformer) -> Result<Self> {
        Self::with_georef(src_srs, dst_srs, Georef::Gcp(gcps))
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
        if let Some((fwd, inv)) = &self.ct {
            fwd.check_policy()?;
            inv.check_policy()?;
        }
        Ok(())
    }

    fn reproject(&self, dst_to_src: bool, x: f64, y: f64) -> Option<(f64, f64)> {
        let r = match &self.ct {
            None => Some((x, y)),
            Some((fwd, inv)) => (if dst_to_src { inv } else { fwd }).transform(x, y).ok(),
        };
        r.filter(|(a, b)| a.is_finite() && b.is_finite())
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
    if width == 0 || height == 0 {
        return Err(Error::InvalidArgument("the source raster is empty".into()));
    }
    let t = GenImgProj::new(gt, src, dst)?;
    let (gt, w, h, _) = suggested_warp_output(&t, width, height, src, dst, false)?;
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
    if width == 0 || height == 0 {
        return Err(Error::InvalidArgument("the source raster is empty".into()));
    }
    let g = super::gcp::GcpTransformer::new(gcps, method, order)?;
    let t = GenImgProj::with_gcps(src, dst, g)?;
    let (gt, w, h, _) = suggested_warp_output(&t, width, height, src, dst, false)?;
    Ok((gt, w, h))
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
    if width == 0 || height == 0 {
        return Err(Error::InvalidArgument("the source raster is empty".into()));
    }
    let r = super::rpc::RpcTransformer::new(rpc, options)?;
    let src = SpatialRef::from_epsg(4326)?;
    let t = GenImgProj::with_georef(&src, dst, Georef::Rpc(std::sync::Arc::new(r)))?;
    let (gt, w, h, _) = suggested_warp_output(&t, width, height, &src, dst, false)?;
    Ok((gt, w, h))
}

/// GDAL's `GDALSuggestedWarpOutput2()`: the extent of the transformed source and a square pixel
/// size that keeps the number of pixels along the diagonal. Returns the geotransform, the size and
/// the extent `[min_x, min_y, max_x, max_y]`.
///
/// `round_up` is GDAL's `GDAL_SWO_ROUND_UP_SIZE`, which `gdalwarp -r sum` passes so that the
/// output covers every source pixel: the size is `ceil(n - 1e-5)` rather than `n` rounded to the
/// nearest (GDAL 3.13.0).
fn suggested_warp_output(
    t: &GenImgProj,
    w: usize,
    h: usize,
    src_srs: &SpatialRef,
    dst_srs: &SpatialRef,
    round_up: bool,
) -> Result<([f64; 6], usize, usize, [f64; 4])> {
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
        return Ok((gt, w, h, ext));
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
    if let Some((fwd, inv)) = &t.ct {
        if dst_geographic && !src_srs.is_geographic() {
            geographic_deg = true;
            for sign in [-1.0f64, 1.0] {
                let lat = 90.0 * sign;
                if let Ok((px, py)) = inv.transform(0.0, lat)
                    && px.is_finite()
                    && py.is_finite()
                {
                    let (c, r) = t.geo_to_src(px, py).unwrap_or((f64::NAN, f64::NAN));
                    if (-1e-5..=wf + 1e-5).contains(&c)
                        && (-1e-5..=hf + 1e-5).contains(&r)
                        && let Ok((_, y2)) = fwd.transform(px, py)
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
            if let Ok(b) = super::transform_bounds(fwd, (gt[0].min(x1), gt[3].min(y1), gt[0].max(x1), gt[3].max(y1)), 2) {
                minx = minx.min(b.0);
                miny = miny.min(b.1);
                maxx = maxx.max(b.2);
                maxy = maxy.max(b.3);
            }
        }
    }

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
    if pixels == 0 || lines == 0 {
        return Err(Error::InvalidData("the computed output size is empty".into()));
    }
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
    for r in ratios {
        let try_x = psx - psx * r / pixels as f64;
        let ext = [minx, maxy - lines as f64 * psy, minx + pixels as f64 * try_x, maxy];
        if !border_is_out(ext, true, try_x, psy) {
            psx = try_x;
            break;
        }
    }
    for r in ratios {
        let try_y = psy - psy * r / lines as f64;
        let ext = [minx, maxy - lines as f64 * try_y, minx + pixels as f64 * psx, maxy];
        if !border_is_out(ext, false, psx, try_y) {
            psy = try_y;
            break;
        }
    }
    let new_maxx = minx + pixels as f64 * psx;
    if geographic_deg && ((maxx <= 180.0 && new_maxx > 180.0) || maxx == 180.0) {
        maxx = 180.0;
        psx = (maxx - minx) / pixels as f64;
    } else {
        maxx = new_maxx;
    }
    let new_miny = maxy - lines as f64 * psy;
    if geographic_deg && miny >= -90.0 && new_miny < -90.0 {
        miny = -90.0;
        psy = (maxy - miny) / lines as f64;
    } else {
        miny = new_miny;
    }
    Ok(([minx, psx, 0.0, maxy, 0.0, -psy], pixels, lines, [minx, miny, maxx, maxy]))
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

/// The output grid `gdalwarp` would create (`GDALWarpCreateOutput()`).
fn output_grid(sources: &[Source], dst_srs: &SpatialRef, o: &WarpOptions, te: Option<(f64, f64, f64, f64)>) -> Result<Grid> {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = te.unwrap_or((0.0, 0.0, 0.0, 0.0));
    let mut have_te = te.is_some();
    let (mut xres, mut yres) = o.resolution.unwrap_or((0.0, 0.0));
    let (force_w, force_h) = o.size.unwrap_or((0, 0));
    // An infinite, NaN or negative resolution clamps to a side of one pixel below. Zero is an unset one.
    if !(xres.is_finite() && yres.is_finite() && xres >= 0.0 && yres >= 0.0) {
        return Err(Error::InvalidArgument(format!("invalid output resolution: {xres} x {yres}")));
    }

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
    let mut res_from_te = f64::INFINITY;
    let mut unique: Option<GenImgProj> = None;
    for s in sources {
        let t = s.transformer(dst_srs)?;
        if te_without_res {
            res_from_te = res_from_te.min(resolution_from_target_extent(&t, &s.grid, (min_x, min_y, max_x, max_y)));
        }
        let (mut gt, mut ext) = ([0.0; 6], [0.0; 4]);
        if needs_suggested {
            let (g, _, _, e) = suggested_warp_output(&t, s.grid.width, s.grid.height, &s.srs, dst_srs, o.resampling == Resampling::Sum)?;
            (gt, ext) = (g, e);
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
        }
        if o.target_aligned_pixels {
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
            te = Some(cutline_extent(c, &srcs[0], &dst_srs, o.resolution.is_some())?);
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
                || (o.extent.is_some() && (o.resolution.is_some() || o.size.is_some_and(|(w, h)| w != 0 && h != 0)));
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
                let (natural, _, _, _) =
                    suggested_warp_output(&t, source.grid.width, source.grid.height, &source.srs, &self.dst_srs, false)?;
                1.0 / natural[1].abs()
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
    /// it is warped in, in order.
    fn context<'t>(
        &self,
        k: usize,
        t: &'t GenImgProj,
        o: &WarpOptions,
        source_bytes: Option<usize>,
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
            resident: source_bytes.is_none(),
            guessed: false,
            missed: std::sync::atomic::AtomicBool::new(false),
            bands: self.bands,
            out_bits: self.out_type.size_bytes() * 8,
            source_bits: source_bytes.map_or(self.out_type.size_bytes() * self.bands * 8, |bytes| bytes * 8),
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
            whole_window_valid: std::sync::OnceLock::new(),
        };
        ctx.guessed = !ctx.resident
            && ctx.grid_invariant
            && ctx.resampling != Resampling::Sum
            && !ctx.resampling.is_area_based()
            && ctx.source_extra.is_none()
            && ctx.global_longitude_turn().is_none();
        let mut chunks = Vec::new();
        if let Some((x, y, w, h)) = self.rpc_window(k, t, o) {
            ctx.collect_chunks(x, y, w, h, &mut chunks);
        }
        chunks.sort_by_key(|c| (c.dy, c.dx));
        // A chunk given the whole of a source in memory looks at all of it for invalid pixels (see
        // `warp_chunk`): for an output of few pixels, that costs more than the validity planes do.
        if ctx.resident && ctx.src_w * ctx.src_h / SCANNED_PER_OUTPUT_PIXEL > chunks.iter().map(|c| c.dw * c.dh).sum() {
            ctx.whole_window_valid = false.into();
        }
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
        (ctx, chunks, storage)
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
    warp_data_masked(p, sources, o, initial, storage, &[], None)
}

/// The pixels of a band of an output held in memory, whose `bands` together must fit the largest
/// allocation, `isize::MAX` bytes: two sides below `i32::MAX` can exceed it.
fn band_len(width: usize, height: usize, bands: usize, storage: DataType) -> Result<usize> {
    width
        .checked_mul(height)
        .filter(|n| n.checked_mul(bands).and_then(|n| n.checked_mul(storage.size_bytes())).is_some_and(|b| b <= isize::MAX as usize))
        .ok_or_else(|| Error::InvalidArgument(format!("output raster too large for memory: {width} x {height}, {bands} band(s)")))
}

fn warp_data_masked(
    p: &Plan<'_>,
    sources: &[&RasterDataset],
    o: &WarpOptions,
    initial: Option<&RasterData>,
    storage: DataType,
    masks: &[Option<Vec<bool>>],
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
    for (k, s) in p.srcs.iter().enumerate() {
        if let Some(c) = cancel {
            c.check()?;
        }
        let t = p.transformer(k)?;
        let (mut ctx, chunks, mut storage) = p.context(k, &t, o, None);
        t.check_policy()?;
        let nodata = p.src_nodata(k, o);
        let unified = o.unified_src_nodata.unwrap_or(matches!(o.src_nodata, Nodata::Values(_))) && bands > 1;
        let src_bands: Vec<super::BandView> = p.alpha.data_src.iter().map(|&sb| super::BandView::of(&sources[k].raster, sb)).collect();
        let sn = s.grid.width * s.grid.height;
        let (src_density, alpha_valid) = match p.alpha.src_alpha {
            Some(sa) => {
                let (d, av) =
                    build_src_density_data(&sources[k].raster.data, sa, sn, sources[k].raster.data_type, sources[k].band_sample_bits(sa));
                (d, Some(av))
            }
            None => (None, None),
        };
        let mut cut_mask = match &o.cutline {
            Some(c) => Some(cutline_mask(c, s, o.cutline_all_touched)?),
            None => None,
        };
        if let Some(mask) = masks.get(k).and_then(Option::as_ref) {
            cut_mask = combine_masks(cut_mask, Some(mask.clone()));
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
        crate::pixel::with_data!(&sources[k].raster.data, v => {
            let typed: Vec<&[_]> = p.alpha.data_src.iter().map(|&sb| &v[sb * sn..(sb + 1) * sn]).collect();
            let data = SrcData {
                bands: &typed,
                valid: &valid,
                density: src_density.as_deref(),
                alpha_valid: alpha_valid.as_deref(),
                shared_valid: combined.as_deref(),
                width: s.grid.width,
                origin: (0, 0),
            };
            warp_source(&ctx, &chunks, &data, &storage, target, cancel, src_progress)
        })?;
        t.check_policy()?;
        // A source warped whole reports the fraction of the sources warped.
        if let Some(prog) = &progress {
            prog.report((k + 1) as f64 / p.srcs.len() as f64)?;
        }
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
    let mut ds = output_dataset(grid, out, out_bands, p.dst_nodata, &p.dst_srs)?;
    ds.raster.metadata = p.srcs[0].ds.raster.metadata.iter().filter(|(k, _)| k == "AREA_OR_POINT").cloned().collect();
    ds.band_nodata = p.dst_nodata_all.clone();
    inherit_band_metadata(&mut ds, &p.datasets(), &p.alpha, o);
    Ok(ds)
}

/// Copies the first source's color metadata and every source's band descriptions and units.
fn inherit_band_metadata(out: &mut RasterDataset, srcs: &[&RasterDataset], alpha: &AlphaLayout, o: &WarpOptions) {
    inherit_color_metadata(out, srcs[0], alpha, o);
    inherit_band_descriptions_and_units(out, srcs);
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

/// Copies band descriptions and units, as `gdalwarp` does without `-nomd` (reference: GDAL
/// 3.13.3, `ProcessMetadata`): from the first source when it has as many bands as the output,
/// then cleared where a later source with as many bands differs or has none. The comparison is
/// case-insensitive, as GDAL's `EQUAL(pszSrcInfo, pszDstInfo)` in `apps/gdalwarp_lib.cpp`.
fn inherit_band_descriptions_and_units(out: &mut RasterDataset, srcs: &[&RasterDataset]) {
    let n = out.band_count();
    let mut srcs = srcs.iter().copied();
    let Some(first) = srcs.next().filter(|s| s.band_count() == n) else { return };
    let info = |ds: &RasterDataset, b: usize| {
        let m = ds.band_metadata.get(b);
        let keep = |v: Option<&String>| v.filter(|v| !v.is_empty()).cloned();
        (keep(m.and_then(|m| m.description.as_ref())), keep(m.and_then(|m| m.unit.as_ref())))
    };
    let mut bands: Vec<_> = (0..n).map(|b| info(first, b)).collect();
    for src in srcs.filter(|s| s.band_count() == n) {
        for (b, (desc, unit)) in bands.iter_mut().enumerate() {
            let (d, u) = info(src, b);
            let same = |a: &Option<String>, b: &Option<String>| matches!((a, b), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b));
            if !same(desc, &d) {
                *desc = None;
            }
            if !same(unit, &u) {
                *unit = None;
            }
        }
    }
    if bands.iter().all(|(d, u)| d.is_none() && u.is_none()) {
        return;
    }
    if out.band_metadata.len() < n {
        out.band_metadata.resize_with(n, Default::default);
    }
    for (m, (desc, unit)) in out.band_metadata.iter_mut().zip(bands) {
        m.description = desc;
        m.unit = unit;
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
    let src_bands = header.band_count();
    if let Some(bands) = selection {
        header.band_nodata = bands.iter().map(|b| header.band_nodata(*b)).collect();
        header.has_nodata = header.band_nodata[0].is_some();
        header.raster.nodata = header.band_nodata[0].unwrap_or(-9999.);
        header.raster.bands = bands.len();
        header.raster.data = RasterData::new_filled(header.raster.data_type, 0, 0.);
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
    let (mut ctx, chunks, mut storage) = p.context(0, &t, o, Some(src_bytes));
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
    let mut ds = output_dataset(grid, out, out_bands, p.dst_nodata, &p.dst_srs)?;
    ds.raster.metadata = p.srcs[0].ds.raster.metadata.iter().filter(|(k, _)| k == "AREA_OR_POINT").cloned().collect();
    ds.band_nodata = p.dst_nodata_all.clone();
    // The table belongs to the source's first band: another selected band keeps none.
    if selection.is_none_or(|bands| bands[0] == 1) {
        inherit_color_metadata(&mut ds, p.srcs[0].ds, &p.alpha, o);
    }
    // Unlike the whole-source warps, a subset of bands copies no descriptions or units: GDAL copies
    // them by index only when the source and output band counts are equal. That index is the
    // output band's, not the selected source band's: like `gdalwarp -srcband 2 -srcband 1`
    // (GDAL 3.13.3 `apps/gdalwarp_lib.cpp`, "copy band-level metadata and other info"), a
    // reordered or repeated selection labels output band i with source band i's description.
    // The selected sources keep the whole source's band_metadata while their band_count is the
    // selection's, so the inner count check always passes here: the outer check, comparing the
    // selection with the source's own band count, is what excludes a subset.
    if selection.is_none_or(|bands| bands.len() == src_bands) {
        inherit_band_descriptions_and_units(&mut ds, &p.datasets());
    }
    Ok(ds)
}

/// Warps multiple lazy rasters, selecting a stored source resolution for each one.
/// The target grid is computed from full-resolution headers before selection.
/// Single sources (including cutlines) use windowed reads; mosaics load only the
/// selected source levels into memory before rendering.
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
/// A single source (including with a cutline) is read by chunk. Multiple sources
/// currently load the selected source levels before compositing; the target grid is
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
            return warp_data_masked(&p, datasets, o, None, p.out_type, &[], dst_alpha_bits).map(Some);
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
    if o.resampling == Resampling::Sum {
        // Every source is read whole.
        let need = info.iter().enumerate().fold(0u64, |need, (k, s)| {
            let (grid, raster) = (p.srcs[k].grid, &s.raster.raster);
            need.saturating_add(sum_estimate(grid.width as u64 * grid.height as u64, raster.data_type.size_bytes() * raster.bands))
        });
        check_sum_budget(need)?;
    }
    if let Some(c) = &o.cancel {
        c.check()?;
    }
    let mut data = Vec::with_capacity(sources.len());
    let mut masks = Vec::with_capacity(sources.len());
    for (k, source) in sources.iter_mut().enumerate() {
        if let Some(c) = &o.cancel {
            c.check()?;
        }
        let (overview, grid) = (overviews[k], p.srcs[k].grid);
        data.push(source.read_window(crate::Window::full(grid.width, grid.height), &crate::WindowOptions { overview, bands: Vec::new() })?);
        masks.push(source_mask(*source, crate::Window::full(grid.width, grid.height), overview)?);
    }
    let refs: Vec<_> = data.iter().collect();
    warp_data_masked(&p, &refs, o, None, p.out_type, &masks, dst_alpha_bits)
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

/// The warped raster of `grid`, holding `out`, whatever its geotransform.
fn output_dataset(grid: Grid, out: RasterData, bands: usize, nodata: Option<f64>, srs: &SpatialRef) -> Result<RasterDataset> {
    let (stored, gt) = stored_grid(grid);
    let mut ds = super::build_raster_data(stored, out, bands, nodata, srs)?;
    if let Some(gt) = gt {
        ds.set_geo_transform(gt);
    }
    Ok(ds)
}

/// `grid` with a north-up geotransform, as rasters are built, and its own geotransform when it
/// is not north-up (a rotated [`WarpOptions::dst_transform`]), to set on the output after.
fn stored_grid(grid: Grid) -> (Grid, Option<[f64; 6]>) {
    if crate::is_north_up(&grid.geo_transform) {
        (grid, None)
    } else {
        (Grid { geo_transform: [0.0, 1.0, 0.0, grid.height as f64, 0.0, -1.0], ..grid }, Some(grid.geo_transform))
    }
}

/// Warps rasters as [`warp`] does and writes the output to `path`. A single source without a
/// cutline is read a chunk at a time (the source window each chunk of the output needs), and a
/// GeoTIFF output written as its rows are done: neither is held whole. Otherwise (and when
/// `path` is the source) the sources are read whole. Without `o.gcps` and `o.rpc`, a first source
/// with no geotransform is georeferenced by its GCPs (else its RPCs), as `gdalwarp` does.
///
/// ```no_run
/// use terrio::ops::warp::{WarpOptions, warp_to_path};
///
/// let o = WarpOptions { dst_srs: Some(terrio::crs::SpatialRef::parse("EPSG:3857")?), ..Default::default() };
/// warp_to_path(&["dem.tif".to_string()], &o, "dem_3857.tif", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn warp_to_path(paths: &[String], o: &WarpOptions, path: &str, options: &crate::RasterWriteOptions) -> Result<()> {
    if options.driver == Some(crate::formats::RasterDriver::VRT)
        || (options.driver.is_none() && crate::formats::extension(path).as_deref() == Some("vrt"))
    {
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
    let (mut ctx, chunks, mut storage) = p.context(0, &t, o, Some(src_bytes));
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
    let (stored, gt) = stored_grid(grid);
    let mut header = super::raster_header(stored, out_type, out_bands, p.dst_nodata, &p.dst_srs)?;
    header.raster.metadata = p.srcs[0].ds.raster.metadata.iter().filter(|(k, _)| k == "AREA_OR_POINT").cloned().collect();
    header.band_nodata = p.dst_nodata_all.clone();
    inherit_band_metadata(&mut header, &p.datasets(), &p.alpha, o);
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
        let data = crate::pixel::map_data!(&*rows, v => (0..out_bands).flat_map(|b| v[b * total..b * total + n].iter().copied()).collect());
        crate::pixel::with_data!(rows, v => {
            *v = (0..out_bands).flat_map(|b| v[b * total + n..(b + 1) * total].iter().copied()).collect();
        });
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
            // The chunk's part of the output, as `f64`: the output's initial value (the chunks of
            // a source don't overlap), warped.
            let mut staged: Vec<Vec<f64>> = fill_data.iter().map(|fill| vec![*fill; c.dw * c.dh]).collect();
            let mut staged_density: Option<Vec<f32>> = alpha_layout.dst_alpha.map(|_| vec![0.0f32; c.dw * c.dh]);
            let sink = storage.sink(storage.first_nodata().is_some_and(|nd| is_nodata(warp_round(nd, storage.work_type), nd)));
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
                    let (mut window, mut mask) = (*window, mask);
                    loop {
                        if let Some(c) = cancel {
                            c.check()?;
                        }
                        ctx.missed.store(false, std::sync::atomic::Ordering::Relaxed);
                        let part = chunk_rows(&mut staged, staged_density.as_deref_mut(), None, c.dw, &Chunk { dx: 0, dy: 0, ..c });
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
                        crate::pixel::with_data!(&window.raster.data, v => {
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
                            ctx.warp_chunk(&c, &data, &sink, part, cancel, chunk_progress)
                        })?;
                        let Some(exact) = ctx.exact_chunk(&c) else { break };
                        // Warped again from the initial value, without the first attempt's warnings.
                        c = exact;
                        staged.iter_mut().zip(&fill_data).for_each(|(band, fill)| band.fill(*fill));
                        if let Some(dd) = &mut staged_density {
                            dd.fill(0.0);
                        }
                        sink.nudged.store(false, Ordering::Relaxed);
                        sink.moved_all.store(false, Ordering::Relaxed);
                        (window, mask) = read_window(&c)?;
                    }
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
    inherit_band_metadata(&mut header, &[source], &p.alpha, o);
    Ok(header)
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

/// `o`, with the GCPs of the raster at `path` (opened as `ds`) when `o` has neither GCPs nor RPCs
/// and the raster has no geotransform; else with its RPCs, as GDAL picks a geotransform, then
/// GCPs, then RPCs.
pub fn with_file_gcps<'a>(o: &'a WarpOptions, path: &str, ds: &RasterDataset) -> Result<std::borrow::Cow<'a, WarpOptions>> {
    let default_gt = [0.0, 1.0, 0.0, ds.raster.rows as f64, 0.0, -1.0];
    if o.geoloc
        || o.geolocation.is_some()
        || ds.geolocation.is_some()
        || !o.gcps.is_empty()
        || o.rpc.is_some()
        || o.homography.is_some()
        || o.src_transform.is_some()
        || ds.affine.is_some()
        || ds.geo_transform() != default_gt
    {
        return Ok(std::borrow::Cow::Borrowed(o));
    }
    let gcps = crate::read_gcps(path)?;
    if gcps.is_empty() {
        if let Some(rpc) = super::rpc::read_rpc(path)? {
            return Ok(std::borrow::Cow::Owned(WarpOptions { rpc: Some(rpc), ..o.clone() }));
        }
        return Ok(std::borrow::Cow::Borrowed(o));
    }
    Ok(std::borrow::Cow::Owned(WarpOptions { gcps, ..o.clone() }))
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
    bands.iter().zip(nodata).map(|(b, nd)| combine(nd.map(|nd| crate::par::map_range(b.len(), |i| !is_nodata(b.get(i), nd))))).collect()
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

/// The transformed extent of a cutline, as `gdalwarp -crop_to_cutline` computes it, except that
/// cross-CRS cutline rings are densified in the cutline CRS targeting roughly one source pixel
/// per segment so the envelope captures curved projection edges (which can differ by a row on
/// sparse polygons compared with GDAL 3.13.3's `-crop_to_cutline`).
fn cutline_extent(c: &Cutline, s: &Source, dst_srs: &SpatialRef, has_res: bool) -> Result<(f64, f64, f64, f64)> {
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
    if to_dst.is_none() && !has_res {
        // No reprojection: snap inwards on the source's pixel boundaries.
        let gt = s.grid.geo_transform;
        const REL: f64 = 1e-3;
        x0 = gt[0] + ((x0 - gt[0]) / gt[1] - REL).ceil() * gt[1];
        y0 = gt[3] + ((y0 - gt[3]) / gt[5] + REL).floor() * gt[5];
        x1 = gt[0] + ((x1 - gt[0]) / gt[1] + REL).floor() * gt[1];
        y1 = gt[3] + ((y1 - gt[3]) / gt[5] - REL).ceil() * gt[5];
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
}

/// Scales from four transformed unit-square corners in GDAL's 00, 10, 01, 11 order.
fn square_scales(p: [(f64, f64); 4]) -> Option<(f64, f64)> {
    let edge = |a: usize, b: usize| (p[b].0 - p[a].0, p[b].1 - p[a].1);
    let length2 = |v: (f64, f64)| v.0 * v.0 + v.1 * v.1;
    let (v01, v23) = (edge(0, 1), edge(2, 3));
    let (a, b, c, d) = (length2(v01), length2(v23), length2(edge(0, 2)), length2(edge(1, 3)));
    let (x, y) =
        if v01.1.abs() < 0.35 * v01.0 && v23.1.abs() < 0.35 * v23.0 && (a - b).abs() < 0.1 * a.abs() && (c - d).abs() < 0.1 * c.abs() {
            ((a * b).sqrt().sqrt(), (c * d).sqrt().sqrt())
        } else {
            let poly = [p[0], p[1], p[3], p[2]];
            let mut area = 0.0;
            for i in 0..4 {
                area += poly[i].0 * (poly[(i + 1) % 4].1 - poly[(i + 3) % 4].1);
            }
            let side = (0.5 * area.abs()).sqrt();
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
/// `false` means "compute them". It repeats `square_scales`' choice between GDAL 3.13.3's
/// transformed-square formulas (the edge tests and their 0.35 and 0.1 thresholds): the two must
/// change together, and [`short_edges`]' bound with them.
fn square_scales_above_half(p: [(f64, f64); 4]) -> bool {
    let edge = |a: usize, b: usize| (p[b].0 - p[a].0, p[b].1 - p[a].1);
    let length2 = |v: (f64, f64)| v.0 * v.0 + v.1 * v.1;
    let (v01, v23) = (edge(0, 1), edge(2, 3));
    let (a, b, c, d) = (length2(v01), length2(v23), length2(edge(0, 2)), length2(edge(1, 3)));
    if v01.1.abs() < 0.35 * v01.0 && v23.1.abs() < 0.35 * v23.0 && (a - b).abs() < 0.1 * a.abs() && (c - d).abs() < 0.1 * c.abs() {
        // sqrt(sqrt(15.9)) < 1.9969: each scale, its inverse, is above 0.5008.
        a * b < 15.9 && c * d < 15.9
    } else {
        let poly = [p[0], p[1], p[3], p[2]];
        let mut area = 0.0;
        for i in 0..4 {
            area += poly[i].0 * (poly[(i + 1) % 4].1 - poly[(i + 3) % 4].1);
        }
        // sqrt(0.5 * 7.9) < 1.988: the scale is above 0.503.
        area.abs() < 7.9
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
    /// Whether a window of the whole source holds no invalid pixel (see `WarpContext::warp_chunk`),
    /// found once per context, which warps one source: a source in memory on a grid-invariant grid
    /// gives every chunk all of it.
    whole_window_valid: std::sync::OnceLock<bool>,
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
            Some(nd) => staged.iter().take(1).any(|band| band.iter().any(|v| is_nodata(*v, nd))),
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
        if self.direct_out::<O>() { O::warp_round_from(v) } else { O::from_sink(self.value(v, band)) }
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
        let stable_window = self.grid_invariant && self.resampling != Resampling::Sum && !self.uses_angular_area();
        if stable_window && self.resident {
            // The whole source is in memory and stable kernels are clipped only at its edges: its
            // whole extent bounds every kernel, as `source_window` would find pixel by pixel, and
            // a pixel that maps outside it is skipped as there. The values are the same.
            let (w, h) = (self.src_w as f64, self.src_h as f64);
            out.push(Chunk { dx, dy, dw, dh, sx: 0, sy: 0, sw: self.src_w, sh: self.src_h, raw_w: w, raw_h: h });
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
            out.push(Chunk { dx, dy, dw, dh, sx, sy, sw, sh, raw_w, raw_h });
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
        let c = Chunk { dx, dy, dw, dh, sx: 0, sy: 0, sw: self.src_w, sh: self.src_h, raw_w: self.src_w as f64, raw_h: self.src_h as f64 };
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

    /// GDAL 3.13 samples transformed unit squares on a 10 by 10 destination grid.
    fn local_scales(&self, c: &Chunk) -> (f64, f64) {
        let (nx, ny) = (c.dw.min(10), c.dh.min(10));
        let mut xs = Vec::with_capacity(nx * ny * 4);
        let mut ys = Vec::with_capacity(nx * ny * 4);
        let position = |i: usize, n: usize, size: usize, offset: usize| {
            offset as f64 + if n == 1 { 0.0 } else { i as f64 * size as f64 / (n - 1) as f64 - if i == n - 1 { 1.0 } else { 0.0 } }
        };
        for iy in 0..ny {
            let y = position(iy, ny, c.dh, c.dy);
            for ix in 0..nx {
                let x = position(ix, nx, c.dw, c.dx);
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
                    let centre = (position(pixel % nx, nx, c.dw, c.dx) + 0.5, position(pixel / nx, ny, c.dh, c.dy) + 0.5);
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

    /// The kernel scales of output row `dy`'s pixels from column `dx`, from its `top` and `bottom`
    /// [`Self::corner_row`]s.
    fn scales_between(&self, dx: usize, dy: usize, width: usize, top: &CornerRow, bottom: &CornerRow) -> Vec<(f64, f64)> {
        let turn = self.longitude_turn();
        if self.kernel_version == KernelVersion::Gdal312 {
            return self.axis_range_scales_between(turn, dx, dy, width, top, bottom);
        }
        (0..width)
            .map(|i| {
                if !(top.ok[i] && top.ok[i + 1] && bottom.ok[i] && bottom.ok[i + 1]) {
                    return (1.0, 1.0);
                }
                self.footprint_scales(
                    turn,
                    [(top.x[i], top.y[i]), (top.x[i + 1], top.y[i + 1]), (bottom.x[i], bottom.y[i]), (bottom.x[i + 1], bottom.y[i + 1])],
                    Some(((dx + i) as f64 + 0.5, dy as f64 + 0.5)),
                )
            })
            .collect()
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
        let whole = (c.sx, c.sy, c.sw, c.sh) == (0, 0, self.src_w, self.src_h) && src.origin == (0, 0) && src.width == self.src_w;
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
                        .then(|| self.scales_between(c.dx, c.dy + row, c.dw, &top, &bottom))
                        .filter(|scales| {
                            !(unit_rows && scales.iter().all(|&(x, y)| (x, y) == (1.0, 1.0) || (four_tap && self.is_four_tap(x, y))))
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
            let scales = per_pixel_scales.then(|| self.pixel_scales_row(c.dx, c.dy + row, c.dw));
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
        scales: Option<Vec<(f64, f64)>>,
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
                        self.warp_row_with(c, k, sink, row, None, out, false, |k, _, _, fx, fy, bands, i| {
                            k.bilinear_unmasked(fx, fy, sink, bands, i)
                        });
                    } else if scales.is_none() {
                        self.warp_row_with(c, k, sink, row, None, out, false, |k, _, _, fx, fy, bands, i| {
                            k.general_unmasked_with(fx, fy, sink, bands, i, |x| Resampling::Bilinear.weight(x))
                        });
                    } else {
                        self.warp_row_with(c, k, sink, row, scales, out, false, |k, _, _, fx, fy, bands, i| {
                            if self.is_four_tap(k.xscale, k.yscale) {
                                k.bilinear_unmasked(fx, fy, sink, bands, i)
                            } else {
                                k.general_unmasked_with(fx, fy, sink, bands, i, |x| Resampling::Bilinear.weight(x))
                            }
                        });
                    }
                }
                Resampling::Cubic => {
                    self.warp_row_with(c, k, sink, row, scales, out, false, |k, _, _, fx, fy, bands, i| {
                        if self.is_four_tap(k.xscale, k.yscale) {
                            k.cubic_unmasked(fx, fy, sink, bands, i)
                        } else {
                            k.general_unmasked_with(fx, fy, sink, bands, i, |x| Resampling::Cubic.weight(x))
                        }
                    });
                }
                method => {
                    self.warp_row_with(c, k, sink, row, scales, out, false, |k, _, _, fx, fy, bands, i| {
                        k.general_unmasked_with(fx, fy, sink, bands, i, move |x| method.weight(x))
                    });
                }
            }
        } else {
            self.warp_row_with(c, k, sink, row, scales, out, false, |k, _, _, fx, fy, bands, i| {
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
            true,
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
        scales: Option<Vec<(f64, f64)>>,
        out: &mut RowOut<'_, O>,
        nearest: bool,
        sample_pixel: impl Fn(&Kernel<T>, usize, usize, f64, f64, &mut [&mut [O]], usize) -> bool,
    ) {
        // Include stored masks/cutlines as well as nodata, but skip the all-band
        // hot-loop check when this chunk has no validity planes.
        let global_validity = self.global_validity && k.src.valid.iter().any(Option::is_some);
        // With one band, the unified check below already tests the band's own validity.
        let all_bands = global_validity && !(self.unified_center && self.bands == 1);
        let mut xs = vec![0.0; c.dw];
        let mut ys = vec![0.0; c.dw];
        let mut ok = vec![false; c.dw];
        let (sxo, syo, sw, sh) = (c.sx as f64, c.sy as f64, c.sw as f64, c.sh as f64);
        let wrap = self.source_wrap();
        let bounds = if self.grid_invariant { (0, 0, self.src_w, self.src_h) } else { (c.sx, c.sy, c.sw, c.sh) };
        {
            let y = row as f64 + 0.5 + c.dy as f64;
            for (i, x) in xs.iter_mut().enumerate() {
                *x = i as f64 + 0.5 + c.dx as f64;
            }
            ys.iter_mut().for_each(|v| *v = y);
            self.transform_row(&mut xs, &mut ys, &mut ok);
            // Within a guessed window, a point this far from its sides reads nothing outside it
            // ([`Self::tap_box`]): only the others are checked.
            let margin = if self.guessed {
                let least = scales.iter().flatten().fold(1.0f64, |least, s| least.min(s.0).min(s.1));
                (self.resampling.radius() as f64 / least).ceil() + 2.0
            } else {
                0.0
            };
            // Without masks or per-pixel outputs besides the bands, a point inside the window on
            // the first try needs none of the general loop's checks: `source_point` would return
            // it unchanged (no retry, no longitude shift) and no validity test applies, so it is
            // sampled here as the general loop samples it, with its own scales where it has them.
            // `warp_chunk` takes the validity planes from most windows without invalid pixels (not
            // from those of area-based methods, nor those with a negative zero): without planes,
            // `unified_center` tests nothing. Nearest, whose loop is short, also tests the centre's
            // validity and records the written pixels here.
            let lean = !all_bands
                && (nearest || !self.unified_center || k.src.valid.iter().all(Option::is_none))
                && k.src.shared_valid.is_none()
                && k.src.alpha_valid.is_none()
                && (nearest || out.written.is_none())
                && !sink.avoid_all_nodata
                && out.dst_density.is_none()
                && !wrap.global;
            #[cfg(test)]
            let lean = lean && !GENERAL_ROWS.load(Ordering::Relaxed);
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
                        if nearest && self.unified_center && !k.valid(0, ix, iy) {
                            continue;
                        }
                        let k = if let (Some(scales), Some(local)) = (&scales, &mut local) {
                            local.rescale(scales[i].0, scales[i].1);
                            &*local
                        } else {
                            k
                        };
                        let found = sample_pixel(k, ix, iy, px - sxo, py - syo, &mut out.bands, i);
                        if nearest
                            && found
                            && let Some(w) = &mut out.written
                        {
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
        scales: Option<Vec<(f64, f64)>>,
        out: &mut RowOut<'_, O>,
        nearest: bool,
        sample: impl Fn(&Kernel<T>, usize, usize, usize, f64, f64) -> Option<(f64, f64)>,
    ) {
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
                const EPS: f64 = 1e-10;
                let meets = |lo: f64, hi: f64, size: f64| lo < size - EPS && (hi > EPS || (hi - lo <= EPS && lo > -EPS));
                let (fy0, fy1) = (ay - syo, by - syo);
                if !meets(fy0, fy1, sh) {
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
                    if !meets(fx0, fx1, sw) {
                        continue;
                    }
                    let (xmin, xmax) = (fx0.max(0.0), fx1.min(sw));
                    let ix0 = (xmin + EPS).floor().max(0.0) as usize;
                    let mut ix1 = ((xmax - EPS).ceil().max(0.0) as usize).min(c.sw);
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
                let iy0 = (ymin + EPS).floor().max(0.0) as usize;
                let mut iy1 = ((ymax - EPS).ceil().max(0.0) as usize).min(c.sh);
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
        // Match the existing area-kernel boundary tolerance. Equivalent longitude
        // numberings must not create vanishing overlaps in a neighboring source cell.
        let snap = |v: f64| if (v - v.round()).abs() <= 1e-10 { v.round() } else { v };
        let mut parts = moves.into_iter().flatten().filter_map(|shift| {
            let (left, right) = self.footprint_clip(shift, moves[0].unwrap());
            let points = std::array::from_fn(|j| (snap(xs[j] + shift - c.sx as f64), snap(polygon[j].1 - c.sy as f64)));
            let clip = (left - c.sx as f64, right - c.sx as f64);
            if split_pole {
                SumFootprint::new_angular_clipped(points, c.sw, c.sh, clip)
            } else {
                SumFootprint::new_clipped(std::array::from_fn(|j| points[2 * j]), c.sw, c.sh, clip)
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
        // In the pixels of the chunk's source window.
        let mut parts = moves.into_iter().flatten().filter_map(|s| {
            let (left, right) = self.footprint_clip(s, moves[0].unwrap());
            SumFootprint::new_clipped(std::array::from_fn(|j| (xs[j] + s - sxo, ys[j] - syo)), c.sw, c.sh, (left - sxo, right - sxo))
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
    fn new_angular_clipped(q: [(f64, f64); 8], sw: usize, sh: usize, clip: (f64, f64)) -> Option<Self> {
        let (x0, x1, y0, y1) =
            q.iter().fold((f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY), |(x0, x1, y0, y1), &(x, y)| {
                (x0.min(x), x1.max(x), y0.min(y), y1.max(y))
            });
        let mut footprint = Self::new_clipped([(x0, y0), (x1, y0), (x1, y1), (x0, y1)], sw, sh, clip)?;
        let (cols, rows) = (footprint.cols, footprint.rows);
        let mut edges = QuadEdges::new(&q.map(|(x, y)| (x - cols.0 as f64, y - rows.0 as f64)), cols.1 - cols.0, rows.1 - rows.0);
        for edge in edges.edges.iter_mut().flatten() {
            edge.lo = edge.lo.max(footprint.x.0 - cols.0 as f64);
            edge.hi = edge.hi.min(footprint.x.1 - cols.0 as f64);
        }
        footprint.shares = Shares::Angular(Box::new(edges));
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
                    if weight > 0.0 && k.valid(band, x, y) {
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
        Self::new_clipped(q, sw, sh, (0.0, sw as f64))
    }

    /// Clips the quadrilateral to the placement's owned columns before computing pixel shares.
    fn new_clipped(q: [(f64, f64); 4], sw: usize, sh: usize, clip: (f64, f64)) -> Option<Self> {
        let (x0, x1) = q.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p.0), hi.max(p.0)));
        let unclipped = x0 >= clip.0 && x1 <= clip.1;
        let (x0, x1) = (x0.max(clip.0), x1.min(clip.1));
        if x0 >= x1 {
            return None;
        }
        let (y0, y1) = q.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p.1), hi.max(p.1)));
        let (swf, shf) = (sw as f64, sh as f64);
        // The window's pixels within the quadrilateral's bounds.
        let cols = (floor_i(x0.clamp(0.0, swf)) as usize, (ceil_i(x1.clamp(0.0, swf)) as usize).min(sw));
        let rows = (floor_i(y0.clamp(0.0, shf)) as usize, (ceil_i(y1.clamp(0.0, shf)) as usize).min(sh));
        if cols.0 >= cols.1 || rows.0 >= rows.1 {
            return None;
        }
        let (nx, ny) = (cols.1 - cols.0, rows.1 - rows.0);
        let rectangle = (q[0].1 == q[1].1 && q[2].1 == q[3].1 && q[0].0 == q[3].0 && q[1].0 == q[2].0)
            || (q[0].0 == q[1].0 && q[2].0 == q[3].0 && q[0].1 == q[3].1 && q[1].1 == q[2].1);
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
        Some(Self { x: (x0, x1), y: (y0, y1), cols, rows, shares, next: None })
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
    /// `k` holds), times its share, to its band's sum in `sums`, recording that one was added:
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
                    for (x, shares) in [(self.cols.0, &areas[j * nx..(j + 1) * nx]), (next.cols.0, &others[j * mx..(j + 1) * mx])] {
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
                                acc.any = true;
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
                            acc.any = true;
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

/// A row of output pixel corners on the source grid, and whether each could be transformed.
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
        let mut ix = floor_i(sx - 0.5);
        let mut iy = floor_i(sy - 0.5);
        let mut rx = 1.5 - (sx - ix as f64);
        let mut ry = 1.5 - (sy - iy as f64);
        // Clamped at the source's first column or row, the sample takes that one only: the next
        // one, of weight zero, lies outside its footprint ([`WarpContext::tap_box`]) and is not read,
        // so a non-finite value there cannot reach it whatever window the chunk holds.
        let (mut last_x, mut last_y) = (1, 1);
        if ix == -1 && !self.periodic_x {
            ix = 0;
            rx = 1.0;
            last_x = 0;
        }
        if iy == -1 {
            iy = 0;
            ry = 1.0;
            last_y = 0;
        }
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
        let weights = |x: f64| {
            let half = 0.5 * x;
            let three = 3.0 * x;
            let half2 = half * x;
            [half * (-1.0 + x * (2.0 - x)), 1.0 + half2 * (-5.0 + three), half * (1.0 + x * (4.0 - three)), half2 * (-1.0 + x)]
        };
        let cx = weights(sx - 0.5 - ix as f64);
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
        let cy = weights(sy - 0.5 - iy as f64);
        Some(cy[0] * rows[0] + cy[1] * rows[1] + cy[2] * rows[2] + cy[3] * rows[3])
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
        let ((xr, yr), (init_x, init_y)) = (self.reach, self.init);
        let ix = floor_i(sx - 0.5);
        let iy = floor_i(sy - 0.5);
        let dx = sx - 0.5 - ix as f64;
        let dy = sy - 0.5 - iy as f64;
        let (w, h) = (self.win.sw as i64, self.win.sh as i64);
        let (mut j0, mut j1) = (init_y, yr);
        if iy + j0 < 0 {
            j0 = -iy;
        }
        if iy + j1 >= h {
            j1 = h - iy - 1;
        }
        let (mut i0, mut i1) = (init_x, xr);
        if !self.periodic_x && ix + i0 < 0 {
            i0 = -ix;
        }
        if !self.periodic_x && ix + i1 >= w {
            i1 = w - ix - 1;
        }
        let masked = self.src.valid[b].is_some();
        if self.method == Resampling::Lanczos {
            // GWKResampleOptimizedLanczos(): only taps within the kernel's support, and no value
            // when fewer than half of them are valid.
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
            if masked && !self.has_alpha {
                let mut count = 0;
                for j in j0..=j1 {
                    for i in i0..=i1 {
                        if self.valid(b, self.column(ix + i) as usize, (iy + j) as usize) {
                            count += 1;
                        }
                    }
                }
                if count < (j1 - j0 + 1) * (i1 - i0 + 1) / 2 {
                    return None;
                }
            }
        }
        let wfn = |d: f64, s: f64| if s < 1.0 { weight(d * s) } else { weight(d) };
        let lanczos = self.method == Resampling::Lanczos && self.gdal_lanczos;
        // The column weights are the same on every row: computed once (the same values, summed
        // in the same order, so the same result).
        let mut wxs = [0.0f64; 64];
        let nx = (i1 - i0 + 1).max(0) as usize;
        let hoisted = nx <= wxs.len();
        if hoisted && lanczos {
            LanczosTaps::fill(i0, dx, self.xscale, &mut wxs[..nx]);
        } else if hoisted {
            // Counted loops: inclusive ranges compile to slow iterators here.
            for (n, w) in wxs[..nx].iter_mut().enumerate() {
                *w = wfn((i0 + n as i64) as f64 - dx, self.xscale);
            }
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
                o[out_i] = if direct { O::warp_round_from(v) } else { O::from_sink(sink.value(v, b)) };
            }
            return true;
        }
        let mut ix = floor_i(xa);
        let mut iy = floor_i(ya);
        let mut rx = 1.5 - (sx - ix as f64);
        let mut ry = 1.5 - (sy - iy as f64);
        let (mut last_x, mut last_y) = (1, 1);
        if ix == -1 && !self.periodic_x {
            ix = 0;
            rx = 1.0;
            last_x = 0;
        }
        if iy == -1 {
            iy = 0;
            ry = 1.0;
            last_y = 0;
        }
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
            o[out_i] = if direct { O::warp_round_from(v) } else { O::from_sink(sink.value(v, b)) };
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
        let weights = |x: f64| {
            let half = 0.5 * x;
            let three = 3.0 * x;
            let half2 = half * x;
            [half * (-1.0 + x * (2.0 - x)), 1.0 + half2 * (-5.0 + three), half * (1.0 + x * (4.0 - three)), half2 * (-1.0 + x)]
        };
        let cx = weights(sx - 0.5 - ix as f64);
        let cy = weights(sy - 0.5 - iy as f64);
        let direct = sink.direct_out::<O>();
        let split = !self.seq_accum && T::ALWAYS_FINITE && T::SIZE <= 4 && O::DATA_TYPE != DataType::F64;
        if !self.periodic_x {
            let stride = self.src.width;
            let base = self.index((ix - 1) as usize, (iy - 1) as usize);
            let span = 3 * stride + 4;
            for (b, o) in bands.iter_mut().enumerate() {
                let win = &self.src.bands[b][base..base + span];
                let v = if split { convolve_4x4(win, stride, cx, cy) } else { convolve_2d_seq(win, stride, &cx, &cy) };
                o[out_i] = if direct { O::warp_round_from(v) } else { O::from_sink(sink.value(v, b)) };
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
            o[out_i] = if direct { O::warp_round_from(v) } else { O::from_sink(sink.value(v, b)) };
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
        let ((xr, yr), (init_x, init_y)) = (self.reach, self.init);
        let ix = floor_i(sx - 0.5);
        let iy = floor_i(sy - 0.5);
        let dx = sx - 0.5 - ix as f64;
        let dy = sy - 0.5 - iy as f64;
        let (w, h) = (self.win.sw as i64, self.win.sh as i64);
        let (mut j0, mut j1) = (init_y, yr);
        if iy + j0 < 0 {
            j0 = -iy;
        }
        if iy + j1 >= h {
            j1 = h - iy - 1;
        }
        let (mut i0, mut i1) = (init_x, xr);
        if !self.periodic_x && ix + i0 < 0 {
            i0 = -ix;
        }
        if !self.periodic_x && ix + i1 >= w {
            i1 = w - ix - 1;
        }
        if self.method == Resampling::Lanczos {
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
        let nx = (i1 - i0 + 1).max(0) as usize;
        let ny = (j1 - j0 + 1).max(0) as usize;
        if nx == 0 || ny == 0 {
            return false;
        }
        let wfn = |d: f64, s: f64| if s < 1.0 { weight(d * s) } else { weight(d) };
        if !T::ALWAYS_FINITE && !self.periodic_x {
            // A float source's footprints of bilinear and cubic below a scale of 1 (2, 4 or 6
            // taps), and of Lanczos, their sizes known so that their loops unroll: the weights
            // below, summed in `apply_unmasked_weights`' order.
            macro_rules! fixed {
                ($nx:literal, $ny:literal) => {{
                    let (mut wxs, mut wys) = ([0.0f64; $nx], [0.0f64; $ny]);
                    if self.method == Resampling::Lanczos && self.gdal_lanczos {
                        LanczosTaps::fill(i0, dx, self.xscale, &mut wxs);
                        LanczosTaps::fill(j0, dy, self.yscale, &mut wys);
                    } else {
                        for (n, w) in wxs.iter_mut().enumerate() {
                            *w = wfn((i0 + n as i64) as f64 - dx, self.xscale);
                        }
                        for (n, w) in wys.iter_mut().enumerate() {
                            *w = wfn((j0 + n as i64) as f64 - dy, self.yscale);
                        }
                    }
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
            if self.method == Resampling::Lanczos && self.gdal_lanczos {
                LanczosTaps::fill(i0, dx, self.xscale, &mut wxs[..nx]);
                LanczosTaps::fill(j0, dy, self.yscale, &mut wys[..ny]);
            } else {
                for (n, w) in wxs[..nx].iter_mut().enumerate() {
                    *w = wfn((i0 + n as i64) as f64 - dx, self.xscale);
                }
                for (n, w) in wys[..ny].iter_mut().enumerate() {
                    *w = wfn((j0 + n as i64) as f64 - dy, self.yscale);
                }
            }
            return self.apply_unmasked_weights(ix + i0, iy + j0, &wxs[..nx], &wys[..ny], sink, bands, out_i);
        }
        if !self.periodic_x && nx <= 64 && ny <= 64 {
            let mut wxs = [0.0f64; 64];
            let mut wys = [0.0f64; 64];
            if self.method == Resampling::Lanczos && self.gdal_lanczos {
                LanczosTaps::fill(i0, dx, self.xscale, &mut wxs[..nx]);
                LanczosTaps::fill(j0, dy, self.yscale, &mut wys[..ny]);
            } else {
                for (n, w) in wxs[..nx].iter_mut().enumerate() {
                    *w = wfn((i0 + n as i64) as f64 - dx, self.xscale);
                }
                for (n, w) in wys[..ny].iter_mut().enumerate() {
                    *w = wfn((j0 + n as i64) as f64 - dy, self.yscale);
                }
            }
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
            o[out_i] = if direct { O::warp_round_from(v) } else { O::from_sink(sink.value(v, b)) };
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
                o[out_i] = if direct { O::warp_round_from(v) } else { O::from_sink(sink.value(v, b)) };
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
                        o[out_i] = O::from_sink(sink.value(v, b));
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
                    o[out_i] = if direct { O::warp_round_from(v) } else { O::from_sink(sink.value(v, b)) };
                }
                true
            }
        }
    }

    /// [`Self::bilinear`] returning `(value, density)` when `src.density` is present
    /// (GDAL 3.13.3's `GWKBilinearResample4Sample()` with `pafUnifiedSrcDensity`).
    fn bilinear_with_density(&self, b: usize, sx: f64, sy: f64) -> Option<(f64, f64)> {
        let (w, h) = (self.win.sw as i64, self.win.sh as i64);
        let mut ix = floor_i(sx - 0.5);
        let mut iy = floor_i(sy - 0.5);
        let mut rx = 1.5 - (sx - ix as f64);
        let mut ry = 1.5 - (sy - iy as f64);
        let (mut last_x, mut last_y) = (1, 1);
        if ix == -1 && !self.periodic_x {
            ix = 0;
            rx = 1.0;
            last_x = 0;
        }
        if iy == -1 {
            iy = 0;
            ry = 1.0;
            last_y = 0;
        }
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
        let weights = |x: f64| {
            let half = 0.5 * x;
            let three = 3.0 * x;
            let half2 = half * x;
            [half * (-1.0 + x * (2.0 - x)), 1.0 + half2 * (-5.0 + three), half * (1.0 + x * (4.0 - three)), half2 * (-1.0 + x)]
        };
        let cx = weights(sx - 0.5 - ix as f64);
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
        let cy = weights(sy - 0.5 - iy as f64);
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
        let ((xr, yr), (init_x, init_y)) = (self.reach, self.init);
        let ix = floor_i(sx - 0.5);
        let iy = floor_i(sy - 0.5);
        let dx = sx - 0.5 - ix as f64;
        let dy = sy - 0.5 - iy as f64;
        let (w, h) = (self.win.sw as i64, self.win.sh as i64);
        let (mut j0, mut j1) = (init_y, yr);
        if iy + j0 < 0 {
            j0 = -iy;
        }
        if iy + j1 >= h {
            j1 = h - iy - 1;
        }
        let (mut i0, mut i1) = (init_x, xr);
        if !self.periodic_x && ix + i0 < 0 {
            i0 = -ix;
        }
        if !self.periodic_x && ix + i1 >= w {
            i1 = w - ix - 1;
        }
        let masked = self.src.valid[b].is_some();
        if self.method == Resampling::Lanczos {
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
            if masked && !self.has_alpha {
                let mut count = 0;
                for j in j0..=j1 {
                    for i in i0..=i1 {
                        if self.valid(b, self.column(ix + i) as usize, (iy + j) as usize) {
                            count += 1;
                        }
                    }
                }
                if count < (j1 - j0 + 1) * (i1 - i0 + 1) / 2 {
                    return None;
                }
            }
        }
        let wfn = |d: f64, s: f64| if s < 1.0 { weight(d * s) } else { weight(d) };
        let lanczos = self.method == Resampling::Lanczos && self.gdal_lanczos;
        let mut wxs = [0.0f64; 64];
        let nx = (i1 - i0 + 1).max(0) as usize;
        let hoisted = nx <= wxs.len();
        if hoisted && lanczos {
            LanczosTaps::fill(i0, dx, self.xscale, &mut wxs[..nx]);
        } else if hoisted {
            for (n, w) in wxs[..nx].iter_mut().enumerate() {
                *w = wfn((i0 + n as i64) as f64 - dx, self.xscale);
            }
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
        let mut t = GenImgProj::with_georef(src_srs, dst_srs, Georef::Rpc(rpc.into()))?;
        t.set_dst_gt(dst_gt);
        Ok(Self {
            t,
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

    fn context(&self) -> WarpContext<'_> {
        self.context_for(&self.src_nodata)
    }

    fn context_for(&self, src_nodata: &[Option<f64>]) -> WarpContext<'_> {
        WarpContext {
            t: &self.t,
            approx: Approx { base: &self.t, max_error: self.error_threshold, check_aliasing: self.grid_invariant },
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
            whole_window_valid: std::sync::OnceLock::new(),
        }
    }

    /// The source window `(x, y, width, height)` that a region `(x, y, width, height)` of the
    /// grid reads (GDAL's `ComputeSourceWindow()`, with room for the kernel). `None` when the
    /// region cannot be transformed (GDAL then leaves it at its initial value); an empty window
    /// when it falls outside the source or either region dimension is zero. A large region's
    /// window may hold a margin around what its kernels read: usually a few pixels, more where the
    /// output is much coarser or the transformation stretches it.
    pub fn source_window(&self, region: (usize, usize, usize, usize)) -> Option<(usize, usize, usize, usize)> {
        // An unusable source scale (see [`Self::with_src_scale`]) transforms nothing.
        if !self.t.src_scale_valid() {
            return None;
        }
        let full = self.source_window_full(&self.context(), region);
        full.map(|((sx, sy, sw, sh, ..), _)| (sx, sy, sw, sh))
    }

    /// The full source window `(x, y, width, height, _, raw_w, raw_h)` of `region`, from the
    /// cache of the last [`RegionWarp::source_window`] call when it was for this region under the
    /// current destination grid, else computed now (and cached). The flag tells whether it is a
    /// [`WarpContext::sampled_source_window`].
    fn source_window_full(&self, ctx: &WarpContext<'_>, region: (usize, usize, usize, usize)) -> Option<(SourceWindow, bool)> {
        let (dx, dy, dw, dh) = region;
        if dw == 0 || dh == 0 {
            // Public source_window accepts empty regions; warp returns before using their raw sizes.
            return Some(((0, 0, 0, 0, 0.0, 0.0, 0.0), false));
        }
        {
            let cache = self.window_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = &*cache
                && c.region == region
                && c.dst_gt == self.t.dst_gt
            {
                return Some((c.full, c.sampled));
            }
        }
        let sampled = ctx.sampled_source_window(dx, dy, dw, dh);
        let (full, sampled) = (sampled.or_else(|| ctx.source_window(dx, dy, dw, dh))?, sampled.is_some());
        *self.window_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(WindowCache { region, dst_gt: self.t.dst_gt, full, sampled });
        Some((full, sampled))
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
        let mut ctx = self.context_for(src_nodata);
        let prog = progress.map(|cb| Progress::new(cb.clone()));
        let chunk_progress = prog.as_ref().map(|p| ChunkProgress { progress: p, base: 0.0, span: 1.0 });
        if let Some(((sx, sy, sw, sh, _, raw_w, raw_h), sampled)) = self.source_window_full(&ctx, region)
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
            let chunk = Chunk { dx, dy, dw, dh, sx, sy, sw, sh, raw_w, raw_h };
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
mod tests {
    use super::*;
    use crate::raster::{Raster, RasterConfig};

    /// Held by the tests that switch `KEEP_VALID_PLANES`, so that none clears it for another.
    static KEEP_PLANES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Runs `warp` with `KEEP_VALID_PLANES` set, and clears it also when `warp` panics.
    fn keeping_planes<R>(warp: impl FnOnce() -> R) -> R {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                KEEP_VALID_PLANES.store(false, Ordering::Relaxed);
            }
        }
        let _clear = Clear;
        KEEP_VALID_PLANES.store(true, Ordering::Relaxed);
        warp()
    }

    /// RPCs of a 120 x 100 image near (10.0 E, 45.0 N), whose columns move with the height.
    fn test_rpc() -> super::super::rpc::Rpc {
        let mut items: Vec<(String, String)> = [
            ("LINE_OFF", "50"),
            ("SAMP_OFF", "60"),
            ("LAT_OFF", "45"),
            ("LONG_OFF", "10"),
            ("HEIGHT_OFF", "500"),
            ("LINE_SCALE", "50"),
            ("SAMP_SCALE", "60"),
            ("LAT_SCALE", "0.05"),
            ("LONG_SCALE", "0.06"),
            ("HEIGHT_SCALE", "1000"),
            ("LINE_NUM_COEFF", "0 0.004 -1 0.05 0.002 0 0 0 -0.01 0 0 0 0 0 0 0 0 0 0 0"),
            ("SAMP_NUM_COEFF", "0 1 0.02 0.08 0.01 0 0 0.005 0 0 0 0 0 0 0 0 0 0 0 0"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        for k in ["LINE_DEN_COEFF", "SAMP_DEN_COEFF"] {
            items.push((k.into(), "1 0.001 -0.002 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0".into()));
        }
        super::super::rpc::Rpc::from_metadata(&items).unwrap()
    }

    /// Warped by RPCs (nearest), each output pixel holds the source pixel its centre maps to
    /// through the RPCs; a file with RPCs and no geotransform is warped by them as `gdalwarp`
    /// does; the RPC output window keeps pixels beyond the footprint empty.
    #[test]
    fn warps_by_rpcs() {
        let rpc = test_rpc();
        let mut src = raster(120, 100, [0.0, 1.0, 0.0, 100.0, 0.0, -1.0], 4326, |c, r| (c + 1000 * r) as f64 + 1.0);
        src.has_nodata = false;
        let ro = super::super::rpc::RpcOptions { height: Some(800.0), ..Default::default() };
        let o = WarpOptions {
            rpc: Some(rpc.clone()),
            rpc_options: ro.clone(),
            error_threshold: 0.0,
            dst_nodata: Nodata::Values(vec![0.0]),
            ..Default::default()
        };
        let out = warp(&[&src], &o).unwrap();
        let t = super::super::rpc::RpcTransformer::new(&rpc, &ro).unwrap();
        let gt = out.geo_transform();
        let (w, h) = (out.raster.cols, out.raster.rows);
        assert!((100..160).contains(&w) && (80..130).contains(&h), "{w} x {h}");
        let mut checked = 0;
        for r in (0..h).step_by(7) {
            for c in (0..w).step_by(5) {
                let (x, y) = apply_gt(&gt, c as f64 + 0.5, r as f64 + 0.5);
                let (p, l) = t.to_pixel(x, y, 0.0).unwrap();
                let v = out.raster.get(0, r as isize, c as isize);
                if p >= 0.0 && l >= 0.0 && p < 120.0 && l < 100.0 {
                    assert_eq!(v, (p.floor() + 1000.0 * l.floor()) + 1.0, "{c} {r}");
                    checked += 1;
                } else {
                    assert_eq!(v, 0.0);
                }
            }
        }
        assert!(checked > 100);

        // A GeoTIFF carrying the RPCs, without a geotransform.
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("rpc.tif");
        let wo = crate::RasterWriteOptions { rpc: rpc.to_tiff_tag(), ..Default::default() };
        crate::write_raster_dataset(&src, input.to_str().unwrap(), &wo).unwrap();
        let back = super::super::rpc::read_rpc(input.to_str().unwrap()).unwrap().unwrap();
        assert_eq!(back.samp_num_coeff, rpc.samp_num_coeff);
        let file_o = WarpOptions { rpc: None, ..o.clone() };
        let path = dir.path().join("out.tif");
        warp_to_path(&[input.to_str().unwrap().to_string()], &file_o, path.to_str().unwrap(), &Default::default()).unwrap();
        let written = crate::open_raster(path.to_str().unwrap()).unwrap();
        assert_eq!(written.raster.data.to_f64_vec(), out.raster.data.to_f64_vec());

        // A larger output: only the window around the footprint is warped with the RPC window.
        let big = WarpOptions { extent: Some((9.8, 44.8, 10.2, 45.2)), resolution: Some((0.001, 0.001)), ..o.clone() };
        let all = warp(&[&src], &big).unwrap();
        let windowed = warp(&[&src], &WarpOptions { rpc_output_window: true, ..big }).unwrap();
        let (a, b) = (all.raster.data.to_f64_vec(), windowed.raster.data.to_f64_vec());
        assert!(b.iter().filter(|v| **v != 0.0).count() > 1000);
        assert!(a.iter().zip(&b).all(|(x, y)| y == x || *y == 0.0));
    }

    /// Reference: GDAL 3.13.
    /// Checks the local transformed-square scales.
    #[test]
    fn square_scales_follow_local_geometry() {
        assert_eq!(square_scales([(0.0, 0.0), (2.0, 0.0), (0.0, 4.0), (2.0, 4.0)]), Some((0.5, 0.25)));
        let rotated = square_scales([(0.0, 0.0), (2.0, 2.0), (-2.0, 2.0), (0.0, 4.0)]).unwrap();
        assert!((rotated.0 - 1.0 / 8.0_f64.sqrt()).abs() < 1e-15);
        assert_eq!(rotated.0, rotated.1);
        assert!(square_scales([(0.0, 0.0); 4]).is_none());
        // The shortcut never claims "above half" where square_scales gives a scale at or below it.
        for k in 0..20_000 {
            let f = |i: u32| ((k as u32).wrapping_mul(2_654_435_761).rotate_left(i) % 1000) as f64 / 250.0 - 2.0;
            let p = [(0.0, 0.0), (f(1).abs() + 0.01, f(2) * 0.3), (f(3) * 0.3, f(4).abs() + 0.01), (f(5).abs(), f(6).abs())];
            if square_scales_above_half(p) {
                let (x, y) = square_scales(p).unwrap_or((1.0, 1.0));
                assert!(x > 0.5 && y > 0.5, "{p:?}: {x} {y}");
            }
        }
    }

    #[test]
    fn strict_warp_keeps_projection_domain_failures_as_nodata() {
        let source = raster(36, 36, [-20_000_000.0, 40_000_000.0 / 36.0, 0.0, 20_000_000.0, 0.0, -40_000_000.0 / 36.0], 3857, |_, _| 7.0);
        let options = WarpOptions {
            dst_srs: Some(SpatialRef::parse("EPSG:4326").unwrap()),
            extent: Some((-10.0, 80.0, 10.0, 100.0)),
            size: Some((32, 32)),
            transform_options: TransformOptions { allow_ballpark: Some(false), only_best: true, ..Default::default() },
            error_threshold: 0.0,
            ..Default::default()
        };
        let out = warp(&[&source], &options).unwrap();
        let values = super::super::band_f64(&out.raster, 0);
        assert_eq!(values.iter().filter(|v| **v == 7.0).count(), 256);
        assert_eq!(values.iter().filter(|v| **v != 7.0).count(), 768);
    }

    /// Reference: GDAL 3.13.3 `ProcessMetadata` copies band descriptions and units by index only
    /// when the source and output band counts are equal.
    #[test]
    fn band_selection_copies_descriptions_and_units_by_index_only_when_counts_are_equal() {
        let cfg = RasterConfig {
            cols: 8,
            rows: 8,
            bands: 2,
            x_min: -1.5,
            y_min: 52.1,
            cell_size: 0.05,
            cell_size_y: Some(0.05),
            nodata: -9999.0,
            data_type: DataType::F32,
            crs: crate::raster::CrsInfo::from_epsg(4326),
            metadata: vec![],
        };
        let mut source = RasterDataset::new(Raster::from_data(cfg, vec![1.0; 128]).unwrap(), false);
        source.band_metadata = ["red", "nir"]
            .map(|d| crate::BandMetadata { description: Some(d.into()), unit: Some("m".into()), ..Default::default() })
            .to_vec();
        let mut lazy = crate::LazyRaster::from(source);
        let options = WarpOptions { dst_srs: Some(SpatialRef::parse("EPSG:3857").unwrap()), ..Default::default() };
        let mut info = |bands: &[usize]| {
            let out = warp_lazy_bands_working(&mut lazy, bands, &options, None, false, None, None).unwrap();
            (0..out.band_count())
                .map(|b| out.band_metadata.get(b).map_or((None, None), |m| (m.description.clone(), m.unit.clone())))
                .collect::<Vec<_>>()
        };
        let named = |d: &str| (Some(d.to_string()), Some("m".to_string()));
        assert_eq!(info(&[1, 2]), vec![named("red"), named("nir")]);
        // Fewer output bands than source bands: nothing is copied, whichever band is selected.
        assert_eq!(info(&[1]), vec![(None, None)]);
        assert_eq!(info(&[2]), vec![(None, None)]);
        // Equal counts copy by index, not by the selected band, as GDAL 3.11.4's
        // `gdalwarp -srcband 2 -srcband 1` and `-srcband 1 -srcband 1` label their outputs.
        assert_eq!(info(&[2, 1]), vec![named("red"), named("nir")]);
        assert_eq!(info(&[1, 1]), vec![named("red"), named("nir")]);
    }

    #[test]
    fn point_metadata_survives_memory_and_lazy_warp() {
        let mut source = raster(8, 8, [10.0, 0.01, 0.0, 47.0, 0.0, -0.01], 4326, |x, y| (x + y) as f64);
        source.raster.metadata.push(("AREA_OR_POINT".into(), "Point".into()));
        source.raster.metadata.push(("STATISTICS_MINIMUM".into(), "-999".into()));
        let options = WarpOptions { dst_srs: Some(SpatialRef::parse("EPSG:3857").unwrap()), ..Default::default() };
        let out = warp(&[&source], &options).unwrap();
        assert!(out.raster.metadata.iter().any(|(k, v)| k == "AREA_OR_POINT" && v == "Point"));
        assert!(!out.raster.metadata.iter().any(|(k, _)| k == "STATISTICS_MINIMUM"));
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.tif");
        let output = dir.path().join("out.tif");
        crate::write_raster_dataset(&source, input.to_str().unwrap(), &Default::default()).unwrap();
        let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
        assert!(lazy.header().raster.metadata.iter().any(|(k, _)| k == "STATISTICS_MINIMUM"));
        let window = lazy.read_window(crate::Window::new(1, 1, 4, 4), &Default::default()).unwrap();
        assert!(window.raster.metadata.iter().any(|(k, v)| k == "AREA_OR_POINT" && v == "Point"));
        assert!(!window.raster.metadata.iter().any(|(k, _)| k == "STATISTICS_MINIMUM"));
        warp_to_path(&[input.to_str().unwrap().into()], &options, output.to_str().unwrap(), &Default::default()).unwrap();
        let out = crate::open_raster(output.to_str().unwrap()).unwrap();
        assert!(out.raster.metadata.iter().any(|(k, v)| k == "AREA_OR_POINT" && v == "Point"));
        assert!(!out.raster.metadata.iter().any(|(k, _)| k == "STATISTICS_MINIMUM"));
    }

    /// A paletted source (ESA WorldCover's layout, #1189) keeps its color table through every warp
    /// path, as `gdalwarp` copies it; an output type a GeoTIFF palette cannot hold drops it.
    #[test]
    fn color_table_survives_memory_lazy_and_streamed_warp() {
        let mut source = typed_raster(DataType::U8, 8, 8, [-1.5, 0.05, 0.0, 52.5, 0.0, -0.05], 4326, |x, y| ((x + y) % 3 + 1) as f64);
        let table = vec![[0, 0, 0, 255], [0, 100, 0, 255], [255, 187, 34, 255], [250, 0, 0, 255]];
        source.color_table = table.clone();
        let options = WarpOptions { dst_srs: Some(SpatialRef::parse("EPSG:27700").unwrap()), ..Default::default() };
        let out = warp(&[&source], &options).unwrap();
        assert_eq!(out.color_table, table);
        assert_eq!(out.band_color_interp(1), "Palette");
        let float = WarpOptions { output_type: Some(DataType::F32), ..options.clone() };
        assert!(warp(&[&source], &float).unwrap().color_table.is_empty());
        // Two bands keep no table: a GeoTIFF palette is one band, so `inherit_color_table` skips them.
        let cfg = RasterConfig {
            cols: 8,
            rows: 8,
            bands: 2,
            x_min: -1.5,
            y_min: 52.1,
            cell_size: 0.05,
            cell_size_y: Some(0.05),
            nodata: -9999.0,
            data_type: DataType::U8,
            crs: crate::raster::CrsInfo::from_epsg(4326),
            metadata: vec![],
        };
        let mut two_bands = RasterDataset::new(Raster::from_data(cfg, vec![1.0; 128]).unwrap(), false);
        two_bands.color_table = table.clone();
        assert!(warp(&[&two_bands], &options).unwrap().color_table.is_empty());
        // A selected band other than the first does not take the first band's table.
        let mut two_lazy = crate::LazyRaster::from(two_bands);
        let first = warp_lazy_bands_working(&mut two_lazy, &[1], &options, None, false, None, None).unwrap();
        assert_eq!(first.color_table, table);
        let second = warp_lazy_bands_working(&mut two_lazy, &[2], &options, None, false, None, None).unwrap();
        assert!(second.color_table.is_empty());
        let _ = crate::warnings::take();
        let bilinear = WarpOptions { resampling: Resampling::Bilinear, ..options.clone() };
        assert_eq!(warp(&[&source], &bilinear).unwrap().color_table, table);
        assert!(crate::warnings::take().iter().any(|w| w.contains("color table")));

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.tif");
        let output = dir.path().join("out.tif");
        crate::write_raster_dataset(&source, input.to_str().unwrap(), &Default::default()).unwrap();
        let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
        // A GeoTIFF ColorMap holds 2^bits entries: the reopened table is the source's, padded to 256.
        let lazy_table = warp_lazy(&mut lazy, &options).unwrap().color_table;
        assert_eq!((lazy_table.len(), &lazy_table[..4]), (256, &table[..]));
        warp_to_path(&[input.to_str().unwrap().into()], &options, output.to_str().unwrap(), &Default::default()).unwrap();
        let out = crate::open_raster(output.to_str().unwrap()).unwrap();
        assert_eq!((out.color_table.len(), &out.color_table[..4]), (256, &table[..]));
        assert_eq!(out.band_color_interp(1), "Palette");
    }

    fn raster(cols: usize, rows: usize, gt: [f64; 6], epsg: u32, f: impl Fn(usize, usize) -> f64) -> RasterDataset {
        typed_raster(DataType::F32, cols, rows, gt, epsg, f)
    }

    /// [`raster`], of `data_type` pixels.
    fn typed_raster(
        data_type: DataType,
        cols: usize,
        rows: usize,
        gt: [f64; 6],
        epsg: u32,
        f: impl Fn(usize, usize) -> f64,
    ) -> RasterDataset {
        let cfg = RasterConfig {
            cols,
            rows,
            bands: 1,
            x_min: gt[0],
            y_min: gt[3] + gt[5] * rows as f64,
            cell_size: gt[1],
            cell_size_y: Some(-gt[5]),
            nodata: -9999.0,
            data_type,
            crs: crate::raster::CrsInfo::from_epsg(epsg),
            metadata: vec![],
        };
        let data = (0..rows).flat_map(|r| (0..cols).map(move |c| (r, c))).map(|(r, c)| f(c, r)).collect();
        RasterDataset::new(Raster::from_data(cfg, data).unwrap(), false)
    }

    /// Area methods into a longitude and latitude grid centred on 180° (41 columns of 40/41° from
    /// 20° W of it), from a source of 1° pixels from 160° E to 180° holding their column number
    /// plus one, in degrees, radians and grads, in both samplings, whole and in chunks: the column
    /// across 180° takes the source inside it, west of 180° (the source's last column, 20), and
    /// the column east of it, beyond the source, is left alone; the stable sampling plans to read
    /// that last column for it. From the same pixels from 180° to 160° W, in the stable sampling,
    /// the column across 180° takes the source's first column (1), and the column west of it is
    /// left alone. A coarse pixel 300° wide, whose centre lies between its corners, keeps them and
    /// takes the whole source; so does one in the source's own CRS, whose footprint crosses no cut.
    #[test]
    fn an_area_pixel_across_180_takes_the_source_inside_it_and_a_coarse_one_keeps_its_corners() {
        let methods = [
            (Resampling::Average, 10.5),
            (Resampling::Rms, 143.5_f64.sqrt()),
            (Resampling::Mode, 1.0),
            (Resampling::Min, 1.0),
            (Resampling::Max, 20.0),
            (Resampling::Med, 10.0),
            (Resampling::Q1, 5.0),
            (Resampling::Q3, 15.0),
        ];
        let regional = raster(20, 4, [160., 1., 0., 2., 0., -1.], 4326, |c, _| c as f64 + 1.);
        let eastern = raster(20, 4, [-180., 1., 0., 2., 0., -1.], 4326, |c, _| c as f64 + 1.);
        let coarse = raster(20, 4, [-10., 1., 0., 2., 0., -1.], 4326, |c, _| c as f64 + 1.);
        for (resampling, expected) in methods {
            for (grid_invariant, memory_limit) in [(true, 1024.), (true, 64. * 1024. * 1024.), (false, 1024.), (false, 64. * 1024. * 1024.)]
            {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                    dst_transform: Some([-20., 40. / 41., 0., 2., 0., -1.]),
                    size: Some((41, 4)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    error_threshold: 0.,
                    memory_limit,
                    resampling,
                    grid_invariant,
                    ..Default::default()
                };
                let label = format!("{resampling:?}, grid_invariant {grid_invariant}, {memory_limit} bytes");
                let out = warp(&[&regional], &o).unwrap().raster.data.to_f64_vec();
                assert_ne!(out[41 + 19], -999., "{label}");
                assert!((out[41 + 20] - 20.).abs() < 1e-9, "{label}: {}", out[41 + 20]);
                assert_eq!(out[41 + 21], -999., "{label}");
                for (unit, radians, degrees) in [("radian", 1.0, 180.0 / std::f64::consts::PI), ("grad", std::f64::consts::PI / 200.0, 0.9)]
                {
                    let wkt = format!(
                        r#"GEOGCS["WGS84 {unit}",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["{unit}",{radians}]]"#
                    );
                    let srs = SpatialRef::parse(&wkt).unwrap();
                    assert!((srs.longitude_period().unwrap() * degrees - 360.0).abs() < 1e-9);
                    let mut source = regional.clone();
                    source.set_geo_transform([160. / degrees, 1. / degrees, 0., 2. / degrees, 0., -1. / degrees]);
                    source.raster.crs = srs.to_crs_info();
                    let out = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
                    assert_ne!(out[41 + 19], -999., "{unit}, {label}");
                    assert!((out[41 + 20] - 20.).abs() < 1e-9, "{unit}, {label}: {}", out[41 + 20]);
                    assert_eq!(out[41 + 21], -999., "{unit}, {label}");
                }
                // In the chunk-dependent sampling, a chunk's window is bounded by points sampled
                // along its edges, and for this grid in one chunk it leaves out this source's first
                // two columns, so that columns 20 and 21 stay empty, as they did before.
                if grid_invariant {
                    let out = warp(&[&eastern], &o).unwrap().raster.data.to_f64_vec();
                    assert_eq!(out[41 + 19], -999., "from 180°, {label}");
                    assert!((out[41 + 20] - 1.).abs() < 1e-9, "from 180°, {label}: {}", out[41 + 20]);
                    assert_ne!(out[41 + 21], -999., "from 180°, {label}");
                }
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=1 +no_defs").unwrap()),
                    dst_transform: Some([-151., 300., 0., 2., 0., -4.]),
                    size: Some((1, 1)),
                    ..o
                };
                let out = warp(&[&coarse], &o).unwrap().raster.data.to_f64_vec();
                assert!((out[0] - expected).abs() < 1e-9, "{label}: {} vs {expected}", out[0]);
                // A same-CRS affine footprint has no normalized longitude discontinuity,
                // even when both halves span more than 180 degrees.
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    dst_transform: Some([-200., 400., 0., 2., 0., -4.]),
                    ..o
                };
                let out = warp(&[&coarse], &o).unwrap().raster.data.to_f64_vec();
                assert!((out[0] - expected).abs() < 1e-9, "continuous {label}: {}", out[0]);
            }
        }
        // In the stable sampling, a region holding only the column across 180° reads the source's
        // last column, where the column's footprint lies, and no other.
        let grid = SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap();
        let region = RegionWarp::new(
            (20, 4),
            [160., 1., 0., 2., 0., -1.],
            &SpatialRef::from_epsg(4326).unwrap(),
            &grid,
            [-20., 40. / 41., 0., 2., 0., -1.],
            Resampling::Average,
            0.,
            DataType::F64,
            vec![None],
            None,
        )
        .unwrap()
        .with_grid_invariance(true);
        assert_eq!(region.source_window((20, 0, 1, 4)), Some((19, 0, 1, 4)));
    }

    /// The width of the world in metres, in CRSs where x follows longitude alone, wherever they cut
    /// it, and none in others.
    #[test]
    fn the_width_of_the_world_is_known_of_a_cylindrical_source() {
        let width = |srs: &str| {
            let (src, dst) = (SpatialRef::parse(srs).unwrap(), SpatialRef::from_epsg(4326).unwrap());
            GenImgProj::new(IDENTITY, &src, &dst).unwrap().src_world_width()
        };
        let equator = std::f64::consts::TAU * 6_378_137.0;
        for srs in ["EPSG:3857", "EPSG:3832", "EPSG:32662", "+proj=mill +R=6378137", "+proj=eqc +datum=WGS84 +lon_0=77"] {
            assert!(width(srs).is_some_and(|w| (w - equator).abs() < 1e-3), "{srs}: {:?}", width(srs));
        }
        for srs in ["EPSG:32660", "EPSG:3031", "EPSG:3035", "ESRI:54009", "+proj=sinu +datum=WGS84", "EPSG:4267"] {
            assert_eq!(width(srs), None, "{srs}");
        }
    }

    /// Web Mercator sources into pixels of 7.3 x 7.3 of theirs across 180°, in a Mercator centred
    /// there: every area method and `sum` gives what it does from the same source stored in that
    /// CRS, in which 180° is no edge, in both samplings, whole and in chunks. The sources hold the
    /// whole world (400 columns), or twice that, or the 50 columns west or east of 180°, or end
    /// 10 before it, or hold 20 columns beside 180° under pixels of 73, or 4 inside a pixel of 20.
    #[test]
    fn an_area_pixel_across_180_takes_the_web_mercator_source_inside_it() {
        let edge = 20_037_508.342789244;
        let cell = edge / 200.0;
        let centred =
            SpatialRef::parse("+proj=merc +a=6378137 +b=6378137 +lat_ts=0 +lon_0=180 +x_0=0 +y_0=0 +k=1 +units=m +nadgrids=@null +no_defs")
                .unwrap();
        let value = |c: usize, r: usize| ((c * 37 + r * 101) % 211) as f64;
        for (first, columns, pixel) in [
            (0, 400, 7.3),
            (0, 800, 7.3),
            (350, 50, 7.3),
            (0, 50, 7.3),
            (340, 50, 7.3),
            (10, 50, 7.3),
            (380, 20, 73.0),
            (0, 20, 73.0),
            (3, 4, 20.0),
            (393, 4, 20.0),
        ] {
            let before = if pixel > 30.0 { 2 } else { 5 };
            let gt = |x: f64| [x, cell, 0.0, 20.0 * cell, 0.0, -cell];
            let source = raster(columns, 40, gt(-edge + first as f64 * cell), 3857, |c, r| value((first + c) % 400, r));
            // In the centred CRS the world's column 200 comes first.
            let mut twin = match columns {
                400.. => raster(400, 40, gt(-edge), 3857, |c, r| value((c + 200) % 400, r)),
                _ => raster(columns, 40, gt((first as f64 - if first >= 200 { 400.0 } else { 0.0 }) * cell), 3857, |c, r| {
                    value(first + c, r)
                }),
            };
            twin.raster.crs = centred.to_crs_info();
            for resampling in [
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
                for (shift, grid_invariant, memory_limit, error_threshold) in [
                    (0.1, true, 1.0, 0.0),
                    (0.4, true, 67_108_864.0, 0.125),
                    (0.8, true, 1.0, 0.125),
                    (0.1, false, 67_108_864.0, 0.0),
                    (0.4, false, 1.0, 0.0),
                    (0.8, false, 67_108_864.0, 0.125),
                ] {
                    let o = WarpOptions {
                        dst_srs: Some(centred.clone()),
                        dst_transform: Some([-(before as f64 + shift) * pixel * cell, pixel * cell, 0.0, 16.0 * cell, 0.0, -7.3 * cell]),
                        size: Some((2 * before + 1, 4)),
                        output_type: Some(DataType::F64),
                        dst_nodata: Nodata::Values(vec![-1.0]),
                        error_threshold,
                        memory_limit,
                        resampling,
                        grid_invariant,
                        ..Default::default()
                    };
                    let want = warp(&[&twin], &o).unwrap().raster.data.to_f64_vec();
                    let got = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
                    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                        assert!(
                            (g - w).abs() <= 1e-6 * w.abs(),
                            "{resampling:?}, columns {first} + {columns}, {shift}, grid_invariant {grid_invariant}, {memory_limit} bytes, \
                             threshold {error_threshold}: pixel {i} holds {g}, not {w}"
                        );
                    }
                }
            }
        }
        // Columns stored past the edge of the world (10 to 19) are left out of the pixel that
        // starts one column east of 180°, small or wide, and taken by the one across it.
        let past = raster(20, 40, [edge - 10.0 * cell, cell, 0.0, 20.0 * cell, 0.0, -cell], 3857, |c, _| c as f64);
        for (pixel, across) in [(2.0, 9.5), (73.0, 5.0)] {
            let o = WarpOptions {
                dst_srs: Some(centred.clone()),
                dst_transform: Some([(1.0 - 2.0 * pixel) * cell, pixel * cell, 0.0, 16.0 * cell, 0.0, -7.3 * cell]),
                size: Some((3, 4)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-1.0]),
                error_threshold: 0.0,
                resampling: Resampling::Average,
                ..Default::default()
            };
            let out = warp(&[&past], &o).unwrap().raster.data.to_f64_vec();
            assert!((out[1] - across).abs() < 1e-6, "{pixel}: {}", out[1]);
            assert_eq!(out[2], -1.0, "{pixel}");
        }
        // Of the 50 columns west of 180°, the pixel across it reads the last three.
        let region = RegionWarp::new(
            (50, 40),
            [edge - 50.0 * cell, cell, 0.0, 20.0 * cell, 0.0, -cell],
            &SpatialRef::from_epsg(3857).unwrap(),
            &centred,
            [-5.4 * 7.3 * cell, 7.3 * cell, 0.0, 16.0 * cell, 0.0, -7.3 * cell],
            Resampling::Average,
            0.0,
            DataType::F64,
            vec![None],
            None,
        )
        .unwrap()
        .with_grid_invariance(true);
        let (x, _, w, _) = region.source_window((5, 0, 1, 4)).unwrap();
        assert_eq!((x, w), (47, 3));
    }

    /// A UTM grid of 20 m pixels across 180°, whose rows it crosses askew, takes nothing from Web
    /// Mercator sources of 20 m pixels that end 5 of them before 180°, on either side, there.
    #[test]
    fn an_area_pixel_across_180_in_utm_leaves_a_web_mercator_source_beside_it_alone() {
        let edge = 20_037_508.342789244;
        let (w, h) = (40, 60);
        let (utm, degrees, mercator) =
            (SpatialRef::from_epsg(32660).unwrap(), SpatialRef::from_epsg(4326).unwrap(), SpatialRef::from_epsg(3857).unwrap());
        let (x, y) = Transformer::new(&degrees, &utm).unwrap().transform(180.0, -17.0).unwrap();
        let grid = [x - 400.0, 20.0, 0.0, y + 600.0, 0.0, -20.0];
        let back = Transformer::new(&utm, &degrees).unwrap();
        let east = |c: usize, r: usize| back.transform(grid[0] + c as f64 * 20.0, grid[3] - r as f64 * 20.0).unwrap().0 < 0.0;
        let top = Transformer::new(&degrees, &mercator).unwrap().transform(180.0, -17.0).unwrap().1 + 2000.0;
        for left in [edge - 205.0 * 20.0, -edge + 5.0 * 20.0] {
            let ds = raster(200, 200, [left, 20.0, 0.0, top, 0.0, -20.0], 3857, |c, _| c as f64 + 1.0);
            for resampling in [Resampling::Average, Resampling::Max, Resampling::Mode, Resampling::Med, Resampling::Sum] {
                for (grid_invariant, memory_limit, error_threshold) in [(true, 1.0, 0.0), (true, 67_108_864.0, 0.125), (false, 1.0, 0.125)]
                {
                    let o = WarpOptions {
                        dst_srs: Some(utm.clone()),
                        dst_transform: Some(grid),
                        size: Some((w, h)),
                        output_type: Some(DataType::F64),
                        dst_nodata: Nodata::Values(vec![-1.0]),
                        error_threshold,
                        memory_limit,
                        resampling,
                        grid_invariant,
                        ..Default::default()
                    };
                    let out = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
                    assert!(out.iter().any(|v| *v != -1.0), "{resampling:?}, from {left}: the source is beside the grid");
                    for (i, v) in out.iter().enumerate() {
                        let (c, r) = (i % w, i / w);
                        let sides = [east(c, r), east(c + 1, r), east(c, r + 1), east(c + 1, r + 1)];
                        assert!(
                            *v == -1.0 || sides.iter().all(|s| *s == sides[0]),
                            "{resampling:?}, from {left}, {memory_limit} bytes: pixel {c}, {r} holds {v}"
                        );
                    }
                }
            }
        }
    }

    /// A sum into a longitude and latitude grid centred on 180° (555 x 139 pixels from 20° W to
    /// 20° E of it, and from 5° N to 5° S), from a source of ones of 0.05° pixels from 160° E to
    /// 180° (#764), in both samplings, whole and in chunks: the column across 180° holds the area,
    /// in source pixels, of its part west of 180°, and the columns west of it their whole area.
    /// From ones from 180° to 160° W, it holds the area of its part east of 180°, and the columns
    /// east of it their whole area.
    #[test]
    fn a_sum_across_180_adds_the_source_inside_it() {
        let ones = raster(400, 200, [160., 0.05, 0., 5., 0., -0.05], 4326, |_, _| 1.);
        let eastern = raster(400, 200, [-180., 0.05, 0., 5., 0., -0.05], 4326, |_, _| 1.);
        let (width, height) = (40. / 555., 10. / 139.);
        // Column 277 is centred on 180°: each of its halves lies on one of the sources.
        let west = -(-20. + 277. * width);
        let (whole, part) = (width / 0.05 * height / 0.05, west / 0.05 * height / 0.05);
        for (grid_invariant, memory_limit) in [(true, 2e5), (true, 64. * 1024. * 1024.), (false, 2e5), (false, 64. * 1024. * 1024.)] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                dst_transform: Some([-20., width, 0., 5., 0., -height]),
                size: Some((555, 139)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                memory_limit,
                resampling: Resampling::Sum,
                grid_invariant,
                ..Default::default()
            };
            let out = warp(&[&ones], &o).unwrap().raster.data.to_f64_vec();
            let row = &out[69 * 555..70 * 555];
            let label = format!("grid_invariant {grid_invariant}, {memory_limit} bytes");
            assert!(
                (row[276] - whole).abs() < 1e-9 && (row[277] - part).abs() < 1e-9,
                "{label}: {:?}, not {whole} and {part}",
                &row[275..279]
            );
            assert_eq!(row[278], -999., "{label}");
            let out = warp(&[&eastern], &o).unwrap().raster.data.to_f64_vec();
            let row = &out[69 * 555..70 * 555];
            assert!(
                (row[278] - whole).abs() < 1e-9 && (row[277] - part).abs() < 1e-9,
                "from 180°, {label}: {:?}, not {part} and {whole}",
                &row[276..280]
            );
            assert_eq!(row[276], -999., "from 180°, {label}");
        }
    }

    /// A `sum` adds the parts of a footprint across 180° a row at a time, its part on the source's
    /// first columns, then its part on the last ones, each from the left, so that its pixel is the
    /// same, bit for bit, read whole and in strips of two heights, in both samplings: a pixel 4°
    /// wide centred on 180° and 100° high, over a source of every longitude in Float64 pixels of
    /// 1° x 0.5°, whose sum rounds, so that added in another order, it differs.
    #[test]
    fn a_sum_across_180_adds_its_parts_row_after_row_whatever_its_strips() {
        let dir = tempfile::tempdir().unwrap();
        let value = |c: usize, r: usize| ((c * 7 + r * 13) % 251) as f64 * 0.1 + 0.37;
        let ds = typed_raster(DataType::F64, 360, 200, [-180., 1., 0., 50., 0., -0.5], 4326, value);
        let path = dir.path().join("world.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
        // The source's columns 0 and 1, west of 178° W, and 358 and 359, east of 178° E.
        let expected = (0..200).flat_map(|r| [0, 1, 358, 359].map(|c| value(c, r))).fold(0.0, |sum, v| sum + v);
        for grid_invariant in [true, false] {
            let warped = |memory_limit| {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                    dst_transform: Some([-2., 4., 0., 50., 0., -100.]),
                    size: Some((1, 1)),
                    output_type: Some(DataType::F64),
                    resampling: Resampling::Sum,
                    memory_limit,
                    grid_invariant,
                    ..Default::default()
                };
                let mut lazy = crate::open_raster_lazy(&path).unwrap();
                let mut counted = Counted { raster: &mut lazy, reads: Vec::new() };
                let out = warp_sources(&mut [&mut counted], &o).unwrap();
                (out.raster.data.to_f64_vec()[0], counted.reads.len())
            };
            let (whole, reads) = warped(64. * 1024. * 1024.);
            assert_eq!(reads, 1, "grid_invariant {grid_invariant}: the whole window at once");
            assert!((whole - expected).abs() < 1e-9 * expected, "grid_invariant {grid_invariant}: {whole}, not {expected}");
            for memory_limit in [100_000., 20_000.] {
                let (strips, reads) = warped(memory_limit);
                let label = format!("grid_invariant {grid_invariant}, {memory_limit} bytes");
                assert!(reads > 1, "{label}: {reads} reads");
                assert_eq!(strips.to_bits(), whole.to_bits(), "{label}: {strips}, not {whole}");
            }
        }
    }

    /// A wider-than-turn source supplies both parts once, in memory and from bounded strips.
    /// The expected areas are analytic; GDAL 3.12.1 is the comparison reference.
    #[test]
    fn wider_source_placements_cover_the_missing_area_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let value = |c: usize, r: usize| {
            let edge = match c {
                0 => 2.0,
                1 => 4.0,
                359 => 8.0,
                360 => 1000.0,
                _ => 1.0,
            };
            edge + r as f64 * 0.01
        };
        let source = typed_raster(DataType::F64, 361, 200, [-180.5, 1., 0., 10., 0., -0.05], 4326, value);
        let path = dir.path().join("wide.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&source, &path, &Default::default()).unwrap();
        let expected = (0..200).fold(0.0, |s, r| s + value(0, r) + value(1, r) + 0.5 * value(359, r));
        for grid_invariant in [true, false] {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180").unwrap()),
                dst_transform: Some([-1., 2.5, 0., 10., 0., -10.]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                resampling: Resampling::Sum,
                grid_invariant,
                ..Default::default()
            };
            let whole = warp(&[&source], &options).unwrap().raster.data.to_f64_vec()[0];
            assert!((whole - expected).abs() < 1e-9, "{grid_invariant}: {whole} != {expected}");
            for memory_limit in [64e6, 100_000., 20_000.] {
                let mut lazy = crate::open_raster_lazy(&path).unwrap();
                let mut counted = Counted { raster: &mut lazy, reads: Vec::new() };
                let out = warp_sources(&mut [&mut counted], &WarpOptions { memory_limit, ..options.clone() }).unwrap();
                let got = out.raster.data.to_f64_vec()[0];
                assert_eq!(got.to_bits(), whole.to_bits(), "{grid_invariant}, {memory_limit}: {got} != {whole}");
                if memory_limit < 1e6 {
                    assert!(counted.reads.len() > 1, "must exercise strips");
                }
            }
        }
    }

    /// A three-turn file retains bounded strip reads under a 256 KiB planning budget.
    #[test]
    fn multi_turn_sum_planning_keeps_bounded_strips() {
        let dir = tempfile::tempdir().unwrap();
        let source = typed_raster(DataType::U16, 10_801, 512, [-180.05, 0.1, 0., 25.6, 0., -0.1], 4326, |col, row| {
            if (3599..=3601).contains(&col) { 1.0 } else { (1 + (col * 37 + row * 19) % 60000) as f64 }
        });
        let path = dir.path().join("three-turns.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&source, &path, &Default::default()).unwrap();
        for grid_invariant in [true, false] {
            for memory_limit in [64e6, 262_144.] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180").unwrap()),
                    dst_transform: Some([-0.1, 0.2, 0., 5., 0., -10.]),
                    size: Some((1, 1)),
                    output_type: Some(DataType::F64),
                    resampling: Resampling::Sum,
                    grid_invariant,
                    memory_limit,
                    ..Default::default()
                };
                let start = std::time::Instant::now();
                let mut reader = crate::open_raster_lazy(&path).unwrap();
                let mut counted = Counted { raster: &mut reader, reads: Vec::new() };
                let result = warp_sources(&mut [&mut counted], &options).unwrap();
                let value = result.raster.data.to_f64_vec()[0];
                assert!((value - 200.0).abs() < 1e-8, "{grid_invariant}: {value}");
                let bytes: usize = counted.reads.iter().map(|(_, pixels)| pixels * 2).sum();
                assert!(bytes < 10_801 * 512, "read less than half of the source's UInt16 pixel bytes");
                if memory_limit < 1e6 {
                    assert!(counted.reads.len() > 1, "must read in strips");
                } else {
                    assert_eq!(counted.reads.len(), 1);
                }
                eprintln!(
                    "multi-turn reads: invariant={grid_invariant}, budget={memory_limit}, reads={}, decoded_bytes={bytes}, elapsed={:?}",
                    counted.reads.len(),
                    start.elapsed()
                );
            }
        }
    }

    /// Vertical placement clips retain the exact area of tilted quadrilaterals in every row.
    #[test]
    fn clipped_sum_footprints_keep_fractional_column_areas() {
        let q = [(0.1, 0.2), (3.8, 0.6), (3.3, 4.7), (0.6, 4.1)];
        for clip in [(0.0, 2.25), (1.75, 4.0)] {
            let footprint = SumFootprint::new_clipped(q, 4, 5, clip).unwrap();
            let mut areas = Vec::new();
            footprint.shares(footprint.rows, &mut areas);
            // Independently clip the polygon at each vertical boundary, then use the
            // pixel-clipping oracle shared by the other exact-area tests.
            let mut polygon = q.to_vec();
            for (boundary, sign) in [(clip.0, 1.0), (clip.1, -1.0)] {
                let mut clipped = Vec::new();
                for i in 0..polygon.len() {
                    let (a, b) = (polygon[i], polygon[(i + 1) % polygon.len()]);
                    let (da, db) = ((a.0 - boundary) * sign, (b.0 - boundary) * sign);
                    if da >= 0.0 {
                        clipped.push(a);
                    }
                    if (da >= 0.0) != (db >= 0.0) {
                        let t = da / (da - db);
                        clipped.push((boundary, a.1 + t * (b.1 - a.1)));
                    }
                }
                polygon = clipped;
            }
            let nx = footprint.cols.1 - footprint.cols.0;
            for row in footprint.rows.0..footprint.rows.1 {
                let mut strip = Vec::new();
                footprint.shares((row, row + 1), &mut strip);
                assert_eq!(strip, areas[(row - footprint.rows.0) * nx..(row + 1 - footprint.rows.0) * nx]);
                for (i, col) in (footprint.cols.0..footprint.cols.1).enumerate() {
                    assert!((strip[i] - clipped_area(&polygon, col as f64, row as f64)).abs() < 1e-12);
                }
            }
        }
    }

    /// Full-turn longitude seams are interior; regional right edges remain excluded.
    #[test]
    fn global_point_seams_wrap_but_regional_right_edges_do_not() {
        let world = raster(360, 180, [-180., 1., 0., 90., 0., -1.], 4326, |_, _| 1.);
        let east = raster(180, 180, [0., 1., 0., 90., 0., -1.], 4326, |_, _| 1.);
        for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64e6), (false, 2048.), (false, 64e6)] {
            for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic] {
                for (crs, transform) in [
                    ("+proj=longlat +datum=WGS84 +lon_0=180", [-10.5, 1., 0., 60., 0., -1.]),
                    ("EPSG:3995", [-262_500., 25_000., 0., 1_250_000., 0., -25_000.]),
                ] {
                    let options = WarpOptions {
                        dst_srs: Some(SpatialRef::parse(crs).unwrap()),
                        dst_transform: Some(transform),
                        size: Some((21, 2)),
                        output_type: Some(DataType::F64),
                        dst_nodata: Nodata::Values(vec![-999.]),
                        resampling,
                        grid_invariant,
                        memory_limit,
                        ..Default::default()
                    };
                    let out = warp(&[&world], &options).unwrap().raster.data.to_f64_vec();
                    assert!(
                        out.iter().all(|value| (*value - 1.).abs() < 1e-10),
                        "{crs}, {resampling:?}, invariant={grid_invariant}: {out:?}"
                    );
                    let regional = warp(&[&east], &options).unwrap().raster.data.to_f64_vec();
                    assert_eq!(regional[10], -999., "regional edge: {crs}, {resampling:?}, invariant={grid_invariant}");
                }
            }
        }
    }

    /// Without `periodic_longitude`, a full-turn source's stored edge is an edge: interpolation
    /// does not blend the two edge columns of a field that is not continuous there.
    #[test]
    fn finite_longitude_edges_keep_interpolation_inside_the_stored_columns() {
        // Each pixel holds its centre longitude: -179.5 and 179.5 meet at the stored edge.
        let world = raster(360, 180, [-180., 1., 0., 90., 0., -1.], 4326, |x, _| x as f64 - 179.5);
        let turn = |d: f64| ((d + 180.).rem_euclid(360.) - 180.).abs();
        for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64e6), (false, 2048.), (false, 64e6)] {
            for (crs, transform) in [
                ("+proj=longlat +datum=WGS84 +lon_0=180", [-10.5, 1., 0., 60., 0., -1.]),
                ("EPSG:3995", [-262_500., 25_000., 0., 1_250_000., 0., -25_000.]),
            ] {
                let run = |resampling, periodic_longitude| {
                    let options = WarpOptions {
                        dst_srs: Some(SpatialRef::parse(crs).unwrap()),
                        dst_transform: Some(transform),
                        size: Some((21, 2)),
                        output_type: Some(DataType::F64),
                        dst_nodata: Nodata::Values(vec![-999.]),
                        resampling,
                        grid_invariant,
                        periodic_longitude,
                        memory_limit,
                        ..Default::default()
                    };
                    warp(&[&world], &options).unwrap().raster.data.to_f64_vec()
                };
                let nearest = run(Resampling::Nearest, false);
                assert_eq!(nearest, run(Resampling::Nearest, true), "{crs}: nearest reads the same pixels either way");
                assert!(nearest.iter().all(|v| *v != -999.), "{crs}: {nearest:?}");
                for resampling in [Resampling::Bilinear, Resampling::Cubic] {
                    let label = format!("{crs}, {resampling:?}, invariant={grid_invariant}");
                    let worst = |values: &[f64]| values.iter().zip(&nearest).map(|(v, n)| turn(v - n)).fold(0., f64::max);
                    let finite = run(resampling, false);
                    assert!(finite.iter().all(|v| *v != -999.), "{label}: {finite:?}");
                    // Each value stays on its own side of the edge. GDAL's chunk-dependent grid
                    // filters a window across the edge over more columns, on that side only.
                    assert!(finite.iter().zip(&nearest).all(|(v, n)| v.signum() == n.signum() && v.abs() > 160.), "{label}: {finite:?}");
                    if grid_invariant {
                        assert!(worst(&finite) <= 1., "{label}: {finite:?} against {nearest:?}");
                    }
                    assert!(worst(&run(resampling, true)) > 90., "{label}: the periodic default blends the edge columns");
                }
            }
        }
    }

    /// A footprint across the stored edge covers both edge columns: area methods and `sum`
    /// count both whatever `periodic_longitude` is, so that `sum` loses nothing.
    #[test]
    fn area_methods_count_both_stored_edges_with_finite_longitude_edges() {
        // Columns 359 and 0 hold 2 and 4; the others 1.
        let world = raster(360, 180, [0., 1., 0., 90., 0., -1.], 4326, |x, _| match x {
            359 => 2.,
            0 => 4.,
            _ => 1.,
        });
        // One output pixel from 0.25 W to 0.75 E: a quarter of column 359 and three of column 0.
        let run = |resampling, periodic_longitude| {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180").unwrap()),
                dst_transform: Some([179.75, 1., 0., 60., 0., -1.]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                resampling,
                periodic_longitude,
                ..Default::default()
            };
            warp(&[&world], &options).unwrap().raster.data.to_f64_vec()[0]
        };
        for (resampling, expected) in [(Resampling::Average, 3.5), (Resampling::Sum, 3.5), (Resampling::Max, 4.), (Resampling::Min, 2.)] {
            for periodic_longitude in [true, false] {
                let value = run(resampling, periodic_longitude);
                assert!((value - expected).abs() < 1e-9, "{resampling:?}, periodic {periodic_longitude}: {value}");
            }
        }
    }

    #[test]
    fn global_longitude_storage_fills_the_same_grid_and_area_footprints() {
        let sources: Vec<_> = [0., -180.]
            .into_iter()
            .map(|west| {
                raster(360, 20, [west, 1., 0., 10., 0., -1.], 4326, |column, _| match (west as i32 + column as i32).rem_euclid(360) {
                    359 => 2.,
                    0 => 4.,
                    _ => 1.,
                })
            })
            .collect();
        for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64e6), (false, 2048.), (false, 64e6)] {
            for resampling in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
                for centre in [-0.2, 0., 0.2] {
                    let options = WarpOptions {
                        dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                        dst_transform: Some([centre - 0.05, 0.1, 0., 1., 0., -1.]),
                        size: Some((1, 1)),
                        output_type: Some(DataType::F64),
                        dst_nodata: Nodata::Values(vec![-999.]),
                        resampling,
                        grid_invariant,
                        memory_limit,
                        ..Default::default()
                    };
                    let expected = warp(&[&sources[1]], &options).unwrap().raster.data.to_f64_vec()[0];
                    let actual = warp(&[&sources[0]], &options).unwrap().raster.data.to_f64_vec()[0];
                    assert!(
                        (actual - expected).abs() < 1e-9,
                        "{resampling:?}, centre={centre}, invariant={grid_invariant}: {actual}, expected {expected}"
                    );
                }
            }
            for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Average, Resampling::Sum] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    dst_transform: Some([-180., 1., 0., 10., 0., -1.]),
                    size: Some((360, 20)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling,
                    grid_invariant,
                    memory_limit,
                    ..Default::default()
                };
                let expected = warp(&[&sources[1]], &options).unwrap().raster.data.to_f64_vec();
                let actual = warp(&[&sources[0]], &options).unwrap().raster.data.to_f64_vec();
                assert_eq!(actual, expected, "{resampling:?}, invariant={grid_invariant}");
                assert!((actual.iter().sum::<f64>() - 7280.).abs() < 1e-8);
            }
            for (resampling, expected) in [(Resampling::Sum, 1.8), (Resampling::Average, 3.6)] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    dst_transform: Some([-0.1, 0.5, 0., 1., 0., -1.]),
                    size: Some((1, 1)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling,
                    grid_invariant,
                    memory_limit,
                    ..Default::default()
                };
                let actual = warp(&[&sources[0]], &options).unwrap().raster.data.to_f64_vec()[0];
                assert!((actual - expected).abs() < 1e-10, "{resampling:?}, invariant={grid_invariant}: {actual}");
            }
        }
    }

    #[test]
    fn global_period_uses_angular_units_and_reversed_columns() {
        for (epsg, width, west, stride, destination, offset) in [(4326, 360, 180., -1., -180., 0), (4807, 400, 0., 1., -200., 200)] {
            let source = raster(width, 2, [west, stride, 0., 1., 0., -1.], epsg, |column, _| {
                if stride < 0. { width as f64 - column as f64 - 0.5 } else { column as f64 + 0.5 }
            });
            for grid_invariant in [true, false] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(epsg).unwrap()),
                    dst_transform: Some([destination, 1., 0., 1., 0., -1.]),
                    size: Some((width, 2)),
                    resampling: Resampling::Nearest,
                    grid_invariant,
                    ..Default::default()
                };
                let actual = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
                let expected: Vec<_> = (0..width * 2).map(|index| ((index + offset) % width) as f64 + 0.5).collect();
                assert_eq!(actual, expected, "EPSG:{epsg}, invariant={grid_invariant}");
            }
        }
    }

    /// A 64 x 64 window of UPS North (EPSG:5041), of pixels of 128,443.43 m from 8,220 km to
    /// 16,441 km above the pole, 45° of longitude wide west or east of the 180° meridian, which runs
    /// up from the pole along x = 2,000,000 m, and `gap` metres from it (across it when negative),
    /// warped from `source` in the chunk-dependent sampling with the 3.12 kernel scales and exact
    /// transformations. The west window's points sampled on the meridian resolve to 180° E.
    fn ups_north_window(source: &RasterDataset, west: bool, gap: f64, resampling: Resampling, periodic_longitude: bool) -> Vec<f64> {
        let s = 8_220_379.675126;
        let options = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(5041).unwrap()),
            dst_transform: Some([if west { 2e6 - gap - s } else { 2e6 + gap }, s / 64., 0., 2e6 + 2. * s, 0., -s / 64.]),
            size: Some((64, 64)),
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-999.]),
            resampling,
            grid_invariant: false,
            kernel_version: KernelVersion::Gdal312,
            periodic_longitude,
            error_threshold: 0.,
            ..Default::default()
        };
        warp(&[source], &options).unwrap().raster.data.to_f64_vec()
    }

    /// Bilinear and cubic warps of a world source of 1° pixels symmetric about the 180° meridian,
    /// stored from 180° W or from 0°, and of a regional one from 120° E to 120° W, into the windows
    /// of [`ups_north_window`] on either side of that meridian. The west window's samples on the
    /// meridian cross the source's longitude cut. Windows touching the meridian, and windows
    /// reaching 1 km across it, give mirrored values. A column of ones at 179.5° W, of the world
    /// source or of the regional one, reaches the same three columns of the west window reaching
    /// 1 km across the meridian as of the window 1 m short of it, whose samples do not cross the
    /// cut, with a largest weight within 0.01.
    #[test]
    fn chunk_dependent_windows_mirrored_across_the_180th_meridian_get_mirrored_kernels() {
        // Stored from 180° W, column `c` of the world source mirrors column 359 - c; column `c` of
        // the regional one mirrors column 119 - c.
        for (origin, width) in [(-180., 360), (0., 360), (120., 120)] {
            let shift = if origin == 0. { 180 } else { 0 };
            let source = raster(width, 180, [origin, 1., 0., 90., 0., -1.], 4326, |c, r| {
                let c = (c + shift) % width;
                ((c.min(width - 1 - c) * 7 + r * 13) % 17) as f64
            });
            for resampling in [Resampling::Bilinear, Resampling::Cubic] {
                for gap in [0., -1000.] {
                    let (w, e) =
                        (ups_north_window(&source, true, gap, resampling, true), ups_north_window(&source, false, gap, resampling, true));
                    for (row, (w, e)) in w.chunks(64).zip(e.chunks(64)).enumerate() {
                        for (column, (a, b)) in w.iter().rev().zip(e).enumerate() {
                            assert!(
                                *b != -999. && (a - b).abs() < 1e-9,
                                "stored from {origin}°, {resampling:?}, {gap} m: row {row}, column {column}: {a} mirrored, {b}"
                            );
                        }
                    }
                }
            }
        }
        for (origin, width, column) in [(-180., 360, 0), (120., 120, 60)] {
            let impulse = raster(width, 180, [origin, 1., 0., 90., 0., -1.], 4326, |c, _| if c == column { 1. } else { 0. });
            let row = |gap: f64| ups_north_window(&impulse, true, gap, Resampling::Bilinear, true)[32 * 64..33 * 64].to_vec();
            let (across, short) = (row(-1000.), row(1.));
            assert!(across.iter().chain(&short).all(|v| *v >= 0.), "stored from {origin}°: across: {across:?}, short of it: {short:?}");
            let reached = |row: &[f64]| (0..64).filter(|&i| row[i] > 0.).collect::<Vec<_>>();
            let largest = |row: &[f64]| row.iter().fold(0_f64, |a, b| a.max(*b));
            assert_eq!(reached(&short).len(), 3, "stored from {origin}°: short of it: {short:?}");
            assert_eq!(reached(&across), reached(&short), "stored from {origin}°: across: {across:?}, short of it: {short:?}");
            assert!((largest(&across) - largest(&short)).abs() < 0.01, "stored from {origin}°: across: {across:?}, short of it: {short:?}");
        }
    }

    /// Without `periodic_longitude`, a source covering one turn has the stored edges of a regional
    /// source, which interpolation does not cross: the samples of the west window of
    /// [`ups_north_window`] touching the 180° meridian, or reaching 1 km across it, reach both
    /// stored edges, and its kernel scale keeps the columns between them. A column of ones at
    /// 179.5° W then reaches more columns of that window than of the window 1 m short of the
    /// meridian, whose samples do not cross the cut.
    #[test]
    fn chunk_dependent_windows_across_the_180th_meridian_keep_the_stored_span_without_periodic_longitude() {
        let impulse = raster(360, 180, [-180., 1., 0., 90., 0., -1.], 4326, |c, _| if c == 0 { 1. } else { 0. });
        let reached = |gap: f64| {
            ups_north_window(&impulse, true, gap, Resampling::Bilinear, false)[32 * 64..33 * 64].iter().filter(|v| **v > 0.).count()
        };
        let short = reached(1.);
        assert_eq!(short, 3, "1 m short of the meridian");
        for gap in [0., -1000.] {
            assert!(reached(gap) > short, "{gap} m from the meridian: {} columns, {short} 1 m short of it", reached(gap));
        }
    }

    /// The source columns behind the 3.12 kernel scale (`raw_w`) of the west window of
    /// [`ups_north_window`] from regional sources of 1° pixels. Touching the 180° meridian, or
    /// reaching 1 mm or 1 km across it, the window takes the arc its samples span across the
    /// meridian, placed in the stored columns a turn away, rounded and cut at the stored edges as
    /// the window 1 m short of the meridian has its samples' columns. From 120° E to 160° W, the
    /// east edge leaves 20 of the arc's 45 columns (21 from 1 km across the meridian, whose samples
    /// reach into the column west of 180°): both scales upsample, so values do not show the cut.
    /// From 160° W to 180° E, with a gap from 180° to 160° W, the arc keeps its 45 columns, until
    /// from 1 km across the meridian it reaches both stored edges and keeps the 340 columns between
    /// them.
    #[test]
    fn a_regional_chunk_across_the_180th_meridian_places_its_arc_in_the_stored_columns() {
        let s = 8_220_379.675126;
        let raw_w = |west: f64, width: usize, gap: f64| {
            RegionWarp::new(
                (width, 180),
                [west, 1., 0., 90., 0., -1.],
                &SpatialRef::from_epsg(4326).unwrap(),
                &SpatialRef::from_epsg(5041).unwrap(),
                [2e6 - gap - s, s / 64., 0., 2e6 + 2. * s, 0., -s / 64.],
                Resampling::Bilinear,
                0.,
                DataType::F64,
                vec![None],
                None,
            )
            .unwrap()
            .with_grid_invariance(false)
            .context()
            .source_window(0, 0, 64, 64)
            .unwrap()
            .5
        };
        let [short, touching, hair, across] = [1., 0., -0.001, -1000.].map(|gap| raw_w(120., 80, gap));
        assert_eq!((short, touching, hair, across), (20., 20., 20., 21.), "from 120° E to 160° W");
        let [short, touching, across] = [1., 0., -1000.].map(|gap| raw_w(-160., 340, gap));
        assert!((short - 45.).abs() < 1e-3 && touching == 45. && across == 340., "from 160° W to 180° E: {short}, {touching}, {across}");
    }

    /// GDAL 3.12's window-ratio kernel spans the stored columns when a single destination pixel
    /// covers a full turn. Sampling its two endpoints must give the same scale as dense sampling.
    #[test]
    fn a_whole_turn_pixel_keeps_its_kernel_span_with_endpoint_sampling() {
        let srs = SpatialRef::from_epsg(4326).unwrap();
        for (west, width, step) in
            [(120., 120, 1.), (100., 100, 1.), (-180., 360, 1.), (100.1, 1000, 0.1), (-179.9, 3600, 0.1), (-1.0000002e-7, 1000, 1e-7)]
        {
            let rw = RegionWarp::new(
                (width, 100),
                [west, step, 0., 5., 0., -0.1],
                &srs,
                &srs,
                [0., 360., 0., 5., 0., -5.],
                Resampling::Bilinear,
                0.,
                DataType::F64,
                vec![None],
                None,
            )
            .unwrap()
            .with_grid_invariance(false)
            .with_kernel_version(KernelVersion::Gdal312);
            for all in [false, true] {
                let mut ctx = rw.context();
                ctx.sample_all = all;
                // At least five perimeter samples are required before a window is planned.
                let (sx, sy, sw, sh, _, raw_w, raw_h) = ctx.source_window(0, 0, 1, 2).unwrap();
                assert!((raw_w - width as f64).abs() < 1e-9, "source {west} + {width}, all {all}: {raw_w}");
                let scales = ctx.scales(&Chunk { dx: 0, dy: 0, dw: 1, dh: 2, sx, sy, sw, sh, raw_w, raw_h });
                assert!((scales.0 - 1. / width as f64).abs() < 1e-14, "source {west} + {width}, all {all}: {scales:?}");
            }
        }
    }

    /// A regional source's east-side gap produces an empty window. Both sampling policies
    /// skip a destination wholly outside the source before planning its kernel scale.
    #[test]
    fn a_window_beyond_the_regional_east_edge_is_empty() {
        let srs = SpatialRef::from_epsg(4326).unwrap();
        let rw = RegionWarp::new(
            (120, 10),
            [120., 1., 0., 5., 0., -1.],
            &srs,
            &srs,
            [250., 10., 0., 5., 0., -5.],
            Resampling::Bilinear,
            0.,
            DataType::F64,
            vec![None],
            None,
        )
        .unwrap()
        .with_grid_invariance(false);
        for all in [false, true] {
            let mut ctx = rw.context();
            ctx.sample_all = all;
            let (_, _, width, height, ..) = ctx.source_window(0, 0, 1, 2).unwrap();
            assert_eq!((width, height), (0, 0), "all {all}");
        }
    }

    /// Full-turn area footprints take both stored edges, including a cut at zero longitude.
    /// Regional and wider-than-one-turn sources retain their existing placement rules.
    #[test]
    fn a_pixel_across_180_takes_a_source_of_every_longitude_on_both_sides() {
        let world = raster(360, 10, [-180., 1., 0., 5., 0., -1.], 4326, |c, _| match c {
            359 => 2.,
            0 => 4.,
            _ => 1.,
        });
        let side = 20. / 81.;
        let methods = [
            (Resampling::Sum, (2. + 4.) * side * 0.5),
            (Resampling::Average, 3.),
            (Resampling::Rms, 10_f64.sqrt()),
            (Resampling::Min, 2.),
            (Resampling::Max, 4.),
            (Resampling::Mode, f64::NAN),
            (Resampling::Med, f64::NAN),
            (Resampling::Q1, f64::NAN),
            (Resampling::Q3, f64::NAN),
        ];
        for (resampling, expected) in methods {
            for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64. * 1024. * 1024.), (false, 2048.), (false, 64. * 1024. * 1024.)]
            {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                    dst_transform: Some([-20., 40. / 81., 0., 5., 0., -0.5]),
                    size: Some((81, 20)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    memory_limit,
                    resampling,
                    grid_invariant,
                    ..Default::default()
                };
                let out = warp(&[&world], &o).unwrap().raster.data.to_f64_vec();
                let label = format!("{resampling:?}, grid_invariant {grid_invariant}, {memory_limit} bytes");
                let v = out[5 * 81 + 40];
                if expected.is_nan() {
                    assert!(v == 2. || v == 4., "{label}: {v}");
                } else {
                    assert!((v - expected).abs() < 1e-9, "{label}: {v}, not {expected}");
                }
            }
        }
        // Pixels 179° and 181° wide centred on 180°, from a source holding the absolute value of
        // the longitude of its pixels' centres: the average of |longitude| from 90.5° to 180°, and
        // from 0° to 89.5°.
        let lon = raster(360, 10, [-180., 1., 0., 5., 0., -1.], 4326, |c, _| (c as f64 - 179.5).abs());
        for grid_invariant in [true, false] {
            for (wide, mean) in [(179., (90.5 + 180.) / 2.), (181., 89.5 / 2.)] {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                    dst_transform: Some([-wide / 2., wide, 0., 5., 0., -10.]),
                    size: Some((1, 1)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling: Resampling::Average,
                    grid_invariant,
                    ..Default::default()
                };
                let v = warp(&[&lon], &o).unwrap().raster.data.to_f64_vec()[0];
                assert!((v - mean).abs() < 0.01, "{wide}° wide, grid_invariant {grid_invariant}: {v}, not {mean}");
            }
        }
        let east = raster(360, 10, [0., 1., 0., 5., 0., -1.], 4326, |c, _| match c {
            359 => 2.,
            0 => 4.,
            _ => 1.,
        });
        for (resampling, expected) in [(Resampling::Sum, (2. + 4.) * side * 0.5), (Resampling::Average, 3.)] {
            for grid_invariant in [true, false] {
                // Column 40 of 81 columns of 40/81° from 20° W, in a grid centred on 90° E, is
                // centred on 0°.
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=90 +no_defs").unwrap()),
                    dst_transform: Some([-110., 40. / 81., 0., 5., 0., -0.5]),
                    size: Some((81, 20)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling,
                    grid_invariant,
                    ..Default::default()
                };
                let v = warp(&[&east], &o).unwrap().raster.data.to_f64_vec()[5 * 81 + 40];
                assert!((v - expected).abs() < 1e-9, "from 0°, {resampling:?}, grid_invariant {grid_invariant}: {v}, not {expected}");
            }
        }
        // A source of 361 columns from 180.5° W holds the longitudes beside 180° twice, in its
        // first and last columns: the column across 180° adds its area of ones once.
        let wider = raster(361, 10, [-180.5, 1., 0., 5., 0., -1.], 4326, |_, _| 1.);
        for grid_invariant in [true, false] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                dst_transform: Some([-20., 40. / 81., 0., 5., 0., -0.5]),
                size: Some((81, 20)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                resampling: Resampling::Sum,
                grid_invariant,
                ..Default::default()
            };
            let v = warp(&[&wider], &o).unwrap().raster.data.to_f64_vec()[5 * 81 + 40];
            assert!((v - 2. * side * 0.5).abs() < 1e-9, "361 columns, grid_invariant {grid_invariant}: {v}, not {}", 2. * side * 0.5);
        }
        // From one of 361 columns from 179° W, a pixel from 179.95° E to 179.55° W, whose centre
        // lies at 179.8° W, is made continuous west of the source's first column: a turn east, on
        // the source's last columns, it takes 0.5 of a column of ones by 10 rows.
        let wider = raster(361, 10, [-179., 1., 0., 5., 0., -1.], 4326, |_, _| 1.);
        for (resampling, expected) in [(Resampling::Sum, 5.), (Resampling::Average, 1.)] {
            for grid_invariant in [true, false] {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                    dst_transform: Some([-0.05, 0.5, 0., 5., 0., -10.]),
                    size: Some((1, 1)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling,
                    grid_invariant,
                    ..Default::default()
                };
                let v = warp(&[&wider], &o).unwrap().raster.data.to_f64_vec()[0];
                let label = format!("361 columns from 179° W, {resampling:?}, grid_invariant {grid_invariant}");
                assert!((v - expected).abs() < 1e-9, "{label}: {v}, not {expected}");
            }
        }
        // From one of 361 columns from 180.5° W, which holds the longitudes from 179.5° E to
        // 179.5° W twice, a pixel 1.4° wide from 179.5° E, or one to 179.5° W, lies on the source
        // whole at one move and 1.0° of it at the other: it adds 1.4 columns of ones by 10 rows.
        let wider = raster(361, 10, [-180.5, 1., 0., 5., 0., -1.], 4326, |_, _| 1.);
        for west in [-0.5, -0.9] {
            for grid_invariant in [true, false] {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                    dst_transform: Some([west, 1.4, 0., 5., 0., -10.]),
                    size: Some((1, 1)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling: Resampling::Sum,
                    grid_invariant,
                    ..Default::default()
                };
                let v = warp(&[&wider], &o).unwrap().raster.data.to_f64_vec()[0];
                let label = format!("361 columns from 180.5° W, a pixel from {west}° of 180°, grid_invariant {grid_invariant}");
                assert!((v - 14.).abs() < 1e-9, "{label}: {v}, not 14");
            }
        }
    }

    /// The column across 180° of a longitude and latitude grid centred on 180° (81 columns of
    /// 0.5°, 5 rows of 2° from 5° N), over a source of every longitude in 1° pixels holding 2 in its
    /// last column, west of 180°, 4 in its first, east of it, and 1 elsewhere, covering 0.1° of the
    /// one and 0.4° of the other, then 0.4° and 0.1°, in both samplings, whole and in chunks:
    /// `average`, `rms` and `mode` weigh each side by the width the pixel covers of it, and `sum`
    /// adds the area it covers of each. `min`, `max`, `med`, `q1` and `q3`, which take the values
    /// of the source pixels whatever their weights (the quantiles by count), give the same for both.
    #[test]
    fn a_pixel_across_180_weighs_each_side_by_the_width_it_covers() {
        let world = raster(360, 10, [-180., 1., 0., 5., 0., -1.], 4326, |c, _| match c {
            359 => 2.,
            0 => 4.,
            _ => 1.,
        });
        for (west, east) in [(0.1_f64, 0.4_f64), (0.4, 0.1)] {
            let methods = [
                (Resampling::Average, (2. * west + 4. * east) / (west + east)),
                (Resampling::Rms, ((4. * west + 16. * east) / (west + east)).sqrt()),
                (Resampling::Mode, if west > east { 2. } else { 4. }),
                // Two source rows.
                (Resampling::Sum, 2. * (2. * west + 4. * east)),
                (Resampling::Min, 2.),
                (Resampling::Max, 4.),
                (Resampling::Med, 2.),
                (Resampling::Q1, 2.),
                (Resampling::Q3, 4.),
            ];
            for (resampling, expected) in methods {
                for (grid_invariant, memory_limit) in
                    [(true, 2048.), (true, 64. * 1024. * 1024.), (false, 2048.), (false, 64. * 1024. * 1024.)]
                {
                    // Column 40 spans from `west`° west of 180° to `east`° east of it.
                    let o = WarpOptions {
                        dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                        dst_transform: Some([-20. - west, 0.5, 0., 5., 0., -2.]),
                        size: Some((81, 5)),
                        output_type: Some(DataType::F64),
                        dst_nodata: Nodata::Values(vec![-999.]),
                        memory_limit,
                        resampling,
                        grid_invariant,
                        ..Default::default()
                    };
                    let v = warp(&[&world], &o).unwrap().raster.data.to_f64_vec()[81 + 40];
                    let label =
                        format!("{west}° west, {east}° east, {resampling:?}, grid_invariant {grid_invariant}, {memory_limit} bytes");
                    assert!((v - expected).abs() < 1e-9, "{label}: {v}, not {expected}");
                }
            }
        }
    }

    /// A coarse pixel whose centre lies between its corners keeps them, even where one of them lies
    /// more than half a turn from the centre: the one pixel of a sinusoidal grid on a sphere from
    /// 3° west to 16° east of 0° at the equator, and from 89° N to the equator, whose corners lie
    /// at 171.9° W (top left, at 89° N) and 16° E (bottom right) and whose centre lies at 9.1° E,
    /// takes the source between its corners, around 0°, in both samplings.
    #[test]
    fn a_coarse_pixel_whose_centre_lies_between_its_corners_keeps_them() {
        let lon = raster(360, 180, [-180., 1., 0., 90., 0., -1.], 4326, |c, _| c as f64 + 0.5 - 180.);
        let degree = 6_371_000. * std::f64::consts::PI / 180.;
        for grid_invariant in [true, false] {
            for (resampling, expected) in [(Resampling::Min, -171.5), (Resampling::Max, 15.5)] {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=sinu +lon_0=0 +R=6371000 +units=m +no_defs").unwrap()),
                    dst_transform: Some([-3. * degree, 19. * degree, 0., 89. * degree, 0., -89. * degree]),
                    size: Some((1, 1)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling,
                    grid_invariant,
                    ..Default::default()
                };
                let v = warp(&[&lon], &o).unwrap().raster.data.to_f64_vec()[0];
                assert_eq!(v, expected, "{resampling:?}, grid_invariant {grid_invariant}");
            }
        }
    }

    /// A source warped a chunk at a time, read by windows and written as its rows are done (as a
    /// GeoTIFF, and in another format), is the warp of the whole source.
    #[test]
    fn chunks_read_by_windows_give_the_whole_warp() {
        let dir = tempfile::tempdir().unwrap();
        let mut ds = raster(37, 29, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        ds.has_nodata = true;
        ds.raster.set(0, 5, 6, -9999.0).unwrap();
        let input = dir.path().join("src.tif");
        crate::write_raster_dataset(&ds, input.to_str().unwrap(), &Default::default()).unwrap();
        let paths = [input.to_str().unwrap().to_string()];
        let utm11 = SpatialRef::parse("EPSG:32611").unwrap();
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average] {
            for (memory_limit, ext) in [(64.0 * 1024.0 * 1024.0, "tif"), (2000.0, "tif"), (500.0, "tif"), (2000.0, "asc")] {
                let o = WarpOptions {
                    dst_srs: Some(utm11.clone()),
                    resampling,
                    memory_limit,
                    output_type: Some(DataType::F64),
                    ..Default::default()
                };
                let whole = dir.path().join(format!("whole.{ext}"));
                crate::write_raster_dataset(&warp(&[&ds], &o).unwrap(), whole.to_str().unwrap(), &Default::default()).unwrap();
                let out = dir.path().join(format!("out.{ext}"));
                warp_to_path(&paths, &o, out.to_str().unwrap(), &Default::default()).unwrap();
                let (a, b) = (crate::open_raster(whole.to_str().unwrap()).unwrap(), crate::open_raster(out.to_str().unwrap()).unwrap());
                assert_eq!((a.raster.cols, a.raster.rows, a.geo_transform()), (b.raster.cols, b.raster.rows, b.geo_transform()));
                assert_eq!(a.raster.data.to_f64_vec(), b.raster.data.to_f64_vec(), "{resampling:?} {memory_limit} {ext}");
            }
        }
    }

    #[test]
    fn bilinear_clamped_at_the_first_column_ignores_the_next() {
        // A sample a quarter pixel inside the source's first column is clamped to it: the second
        // column has weight zero and lies outside the sample's footprint. A NaN there (no nodata)
        // must not reach the sample, whatever window its chunk reads (the whole source in memory,
        // a guessed window from a file, or GDAL's chunk window).
        let dir = tempfile::tempdir().unwrap();
        let mut ds = typed_raster(DataType::F64, 4, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32631, |_, _| 7.0);
        ds.raster.set(0, 1, 1, f64::NAN).unwrap();
        let input = dir.path().join("nan.tif");
        crate::write_raster_dataset(&ds, input.to_str().unwrap(), &Default::default()).unwrap();
        for kernel_version in [KernelVersion::Gdal312, KernelVersion::Gdal313] {
            for grid_invariant in [true, false] {
                let o = WarpOptions {
                    dst_transform: Some([-0.25, 1.0, 0.0, 3.0, 0.0, -1.0]),
                    size: Some((1, 1)),
                    resampling: Resampling::Bilinear,
                    src_nodata: Nodata::None,
                    kernel_version,
                    grid_invariant,
                    ..Default::default()
                };
                let whole = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
                let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
                let lazily = warp_lazy(&mut lazy, &o).unwrap().raster.data.to_f64_vec();
                assert_eq!((whole[0], lazily[0]), (7.0, 7.0), "{kernel_version:?} grid_invariant {grid_invariant}");
            }
        }
    }

    #[test]
    fn guessed_windows_missing_taps_warp_again_from_exact_ones() {
        // Reader paths guess each chunk's window from its edges; a chunk whose guess misses a tap
        // is warped again from its exact window. Shrunk guesses miss on purpose: the output must
        // still be the in-memory warp's, which needs no window.
        let dir = tempfile::tempdir().unwrap();
        let mut utm = raster(97, 83, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        utm.has_nodata = true;
        utm.raster.set(0, 40, 30, -9999.0).unwrap();
        // A regional lon/lat source near the pole, warped to polar stereographic: chunk edges
        // bound their interiors poorly there.
        let polar = raster(120, 40, [-30.0, 0.5, 0.0, 89.0, 0.0, -0.5], 4326, |c, r| ((c * 3 + r * 5) % 41) as f64 + 0.5);
        for (name, ds, dst) in [("utm", &utm, "EPSG:32611"), ("polar", &polar, "EPSG:3413")] {
            let input = dir.path().join(format!("{name}.tif"));
            crate::write_raster_dataset(ds, input.to_str().unwrap(), &Default::default()).unwrap();
            for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Lanczos] {
                for kernel_version in [KernelVersion::Gdal312, KernelVersion::Gdal313] {
                    let o = WarpOptions {
                        dst_srs: Some(SpatialRef::parse(dst).unwrap()),
                        resampling,
                        kernel_version,
                        memory_limit: 4000.0,
                        output_type: Some(DataType::F64),
                        ..Default::default()
                    };
                    let whole = warp(&[ds], &o).unwrap().raster.data.to_f64_vec();
                    for shrink in [0, 3] {
                        GUESS_SHRINK.with(|s| s.set(shrink));
                        GUESS_RETRIES.with(|n| n.set(0));
                        let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
                        let lazily = warp_lazy(&mut lazy, &o).unwrap().raster.data.to_f64_vec();
                        let out = dir.path().join(format!("{name}-out.tif"));
                        let _ = std::fs::remove_file(&out);
                        warp_to_path(&[input.to_str().unwrap().to_string()], &o, out.to_str().unwrap(), &Default::default()).unwrap();
                        let written = crate::open_raster(out.to_str().unwrap()).unwrap().raster.data.to_f64_vec();
                        GUESS_SHRINK.with(|s| s.set(0));
                        if shrink > 0 {
                            // The shrunk guesses did miss: the retry path ran.
                            assert!(GUESS_RETRIES.with(std::cell::Cell::get) > 0, "{name} {resampling:?} {kernel_version:?}: no retry");
                        }
                        let same = |a: &[f64], b: &[f64]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits());
                        assert!(same(&whole, &lazily), "{name} {resampling:?} {kernel_version:?} shrink {shrink}: lazy");
                        assert!(same(&whole, &written), "{name} {resampling:?} {kernel_version:?} shrink {shrink}: written");
                    }
                }
            }
        }
    }

    #[test]
    fn lazy_warp_gives_the_whole_warp() {
        let dir = tempfile::tempdir().unwrap();
        let mut ds = raster(97, 83, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        ds.has_nodata = true;
        ds.raster.set(0, 40, 30, -9999.0).unwrap();
        let input = dir.path().join("src.tif");
        crate::write_raster_dataset(&ds, input.to_str().unwrap(), &Default::default()).unwrap();
        let th = 30f64.to_radians();
        let rotated = [500900.0, 40.0 * th.cos(), 40.0 * th.sin(), 3998200.0, 40.0 * th.sin(), -40.0 * th.cos()];
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average] {
            for (dst_transform, size, memory_limit) in [
                (None, None, 64.0 * 1024.0 * 1024.0),
                (None, None, 2000.0),
                (Some(rotated), Some((20, 16)), 64.0 * 1024.0 * 1024.0),
                (Some(rotated), Some((20, 16)), 500.0),
            ] {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("EPSG:32611").unwrap()),
                    dst_transform,
                    size,
                    resampling,
                    memory_limit,
                    ..Default::default()
                };
                let whole = warp(&[&ds], &o).unwrap();
                let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
                let out = warp_lazy(&mut lazy, &o).unwrap();
                assert_eq!(whole.geo_transform(), out.geo_transform());
                assert_eq!(whole.raster.data.to_f64_vec(), out.raster.data.to_f64_vec(), "{resampling:?} {memory_limit}");
            }
        }
        // Georeferenced by GCPs, with each of GDAL's transformers.
        let gcp = |pixel: f64, line: f64, x: f64, y: f64| crate::Gcp { pixel, line, x, y, ..Default::default() };
        let gcps = vec![
            gcp(0.0, 0.0, 500000.0, 4000000.0),
            gcp(97.0, 0.0, 502910.0, 4000050.0),
            gcp(0.0, 83.0, 499950.0, 3997510.0),
            gcp(97.0, 83.0, 502890.0, 3997480.0),
            gcp(48.0, 40.0, 501445.0, 3998790.0),
            gcp(20.0, 70.0, 500610.0, 3997905.0),
        ];
        for gcp_method in [super::super::gcp::GcpMethod::Polynomial, super::super::gcp::GcpMethod::Tps] {
            for memory_limit in [64.0 * 1024.0 * 1024.0, 2000.0] {
                let o =
                    WarpOptions { gcps: gcps.clone(), gcp_method, resampling: Resampling::Bilinear, memory_limit, ..Default::default() };
                let whole = warp(&[&ds], &o).unwrap();
                let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
                let out = warp_lazy(&mut lazy, &o).unwrap();
                assert_eq!(whole.geo_transform(), out.geo_transform());
                assert_eq!(whole.raster.data.to_f64_vec(), out.raster.data.to_f64_vec(), "{gcp_method:?} {memory_limit}");
            }
        }
    }

    #[test]
    fn rotated_output_grid() {
        // A 90° rotation of the source grid onto itself: output pixel (c, r) is source pixel
        // (r, c), read by nearest neighbour exactly.
        let ds = raster(6, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, r| (c * 10 + r) as f64);
        let o = WarpOptions { dst_transform: Some([0.0, 0.0, 1.0, 4.0, -1.0, 0.0]), size: Some((4, 6)), ..Default::default() };
        let out = warp(&[&ds], &o).unwrap();
        assert_eq!(out.geo_transform(), [0.0, 0.0, 1.0, 4.0, -1.0, 0.0]);
        assert_eq!((out.raster.cols, out.raster.rows), (4, 6));
        for r in 0..6 {
            for c in 0..4 {
                assert_eq!(out.raster.get(0, r as isize, c as isize), (r * 10 + c) as f64, "({c}, {r})");
            }
        }
        // A geotransform needs a size, and excludes an extent.
        assert!(warp(&[&ds], &WarpOptions { dst_transform: o.dst_transform, ..Default::default() }).is_err());
        assert!(warp(&[&ds], &WarpOptions { extent: Some((0.0, 0.0, 1.0, 1.0)), ..o.clone() }).is_err());
    }

    /// Sides below the limit whose pixels fit `usize`, but not those of five bands together.
    #[test]
    fn an_output_that_overflows_usize_is_refused() {
        let side = isize::MAX.unsigned_abs().isqrt().min(i32::MAX as usize - 1);
        assert_eq!(band_len(side, side, 1, DataType::U8).unwrap(), side * side);
        assert!(band_len(side, side, 5, DataType::U8).unwrap_err().to_string().contains("too large for memory"));
    }

    #[test]
    fn an_output_whose_bytes_overflow_is_refused() {
        // Its pixels can be counted, but not the 8 bytes of each.
        let ds = raster(8, 8, [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], 32610, |c, r| (c + r) as f64);
        let o = WarpOptions { size: Some((1_200_000_000, 1_200_000_000)), output_type: Some(DataType::F64), ..Default::default() };
        let e = warp(&[&ds], &o).unwrap_err().to_string();
        assert!(e.contains("too large for memory"), "{e}");
    }

    #[test]
    fn an_output_size_past_the_limit_is_refused() {
        // 1e-9 over 8 x 8 asks for 8e9 pixels per side: an error, not an allocation of the blank-edge search.
        let ds = raster(8, 8, [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], 32610, |c, r| (c + r) as f64);
        for (extent, tap) in [(None, false), (None, true), (Some((0.0, 0.0, 8.0, 8.0)), false)] {
            let o = WarpOptions { resolution: Some((1e-9, 1e-9)), extent, target_aligned_pixels: tap, ..Default::default() };
            let e = warp(&[&ds], &o).unwrap_err().to_string();
            assert!(e.contains("invalid computed output raster size"), "{e}");
        }
        // So is a size given as such.
        let o = WarpOptions { size: Some((i32::MAX as usize, 1)), ..Default::default() };
        let e = warp(&[&ds], &o).unwrap_err().to_string();
        assert!(e.contains("invalid computed output raster size"), "{e}");
    }

    #[test]
    fn a_resolution_that_is_not_a_positive_number_is_refused() {
        let ds = raster(8, 8, [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], 32610, |c, r| (c + r) as f64);
        for res in [(f64::NAN, 1.0), (1.0, f64::NAN), (f64::INFINITY, f64::INFINITY), (1.0, f64::NEG_INFINITY), (-1.0, 1.0), (1.0, -1.0)] {
            for extent in [None, Some((0.0, 0.0, 8.0, 8.0))] {
                let o = WarpOptions { resolution: Some(res), extent, ..Default::default() };
                let e = warp(&[&ds], &o).unwrap_err().to_string();
                assert!(e.contains("invalid output resolution"), "{res:?} {extent:?}: {e}");
            }
        }
    }

    #[test]
    fn same_crs_identity() {
        let ds = raster(20, 10, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c * 100 + r) as f64);
        let out = warp(&[&ds], &WarpOptions::default()).unwrap();
        assert_eq!((out.raster.cols, out.raster.rows), (20, 10));
        assert_eq!(out.geo_transform(), ds.geo_transform());
        assert_eq!(out.raster.data.to_f64_vec(), ds.raster.data.to_f64_vec());
    }

    #[test]
    fn resample_by_two() {
        // Halving the resolution with average: each output pixel is the mean of 2×2 inputs.
        let ds = raster(8, 8, [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], 32610, |c, r| (c + 8 * r) as f64);
        let o = WarpOptions { resolution: Some((2.0, 2.0)), resampling: Resampling::Average, ..Default::default() };
        let out = warp(&[&ds], &o).unwrap();
        assert_eq!((out.raster.cols, out.raster.rows), (4, 4));
        let v = out.raster.data.to_f64_vec();
        assert_eq!(v[0], (0.0 + 1.0 + 8.0 + 9.0) / 4.0);
        let o = WarpOptions { resolution: Some((2.0, 2.0)), resampling: Resampling::Nearest, ..Default::default() };
        let out = warp(&[&ds], &o).unwrap();
        // Output pixel centre (1, 1) falls on the corner between four inputs: GDAL takes (1, 1).
        assert_eq!(out.raster.data.to_f64_vec()[0], 9.0);
    }

    /// The `sum` of output pixel `(c, r)` of the axis-aligned grid `gt`: each valid pixel of `src`
    /// (in the same CRS) times the share of its area inside the output pixel, from the
    /// intersections of their rectangles. `None` when no valid pixel overlaps it.
    fn rectangle_sum(src: &RasterDataset, gt: [f64; 6], c: usize, r: usize) -> Option<f64> {
        let s = src.geo_transform();
        let overlap = |a0: f64, a1: f64, b0: f64, b1: f64| (a1.min(b1) - a0.max(b0)).max(0.0);
        let (x0, x1, y0, y1) =
            (gt[0] + c as f64 * gt[1], gt[0] + (c + 1) as f64 * gt[1], gt[3] + (r + 1) as f64 * gt[5], gt[3] + r as f64 * gt[5]);
        let mut sum = None;
        for sr in 0..src.raster.rows {
            for sc in 0..src.raster.cols {
                let v = src.raster.get(0, sr as isize, sc as isize);
                let (sx0, sx1, sy0, sy1) =
                    (s[0] + sc as f64 * s[1], s[0] + (sc + 1) as f64 * s[1], s[3] + (sr + 1) as f64 * s[5], s[3] + sr as f64 * s[5]);
                let share = overlap(x0, x1, sx0, sx1) * overlap(y0, y1, sy0, sy1) / (s[1] * -s[5]);
                if share > 0.0 && (!src.has_nodata || Some(v) != src.nodata()) {
                    *sum.get_or_insert(0.0) += v * share;
                }
            }
        }
        sum
    }

    #[test]
    fn sum_weights_each_source_pixel_by_its_area_inside_the_output_pixel() {
        let whole = raster(6, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, r| (1 + c + 7 * r) as f64);
        let mut holes = whole.clone();
        holes.has_nodata = true;
        holes.raster.set(0, 1, 2, -9999.0).unwrap();
        holes.raster.set(0, 2, 4, -9999.0).unwrap();
        let grids = [
            // Upsampled by 2: each output pixel holds a quarter of a source pixel.
            ([0.0, 0.5, 0.0, 4.0, 0.0, -0.5], (12, 8)),
            // Downsampled by 2: each output pixel holds four source pixels whole.
            ([0.0, 2.0, 0.0, 4.0, 0.0, -2.0], (3, 2)),
            // 1.5 source pixels per output pixel, shifted by a quarter pixel: output pixels hold
            // parts of source pixels, and those of the edges overhang the source.
            ([-0.25, 1.5, 0.0, 4.25, 0.0, -1.5], (5, 3)),
        ];
        for (name, src) in [("whole", &whole), ("with nodata", &holes)] {
            for (gt, size) in grids {
                let o = WarpOptions {
                    dst_transform: Some(gt),
                    size: Some(size),
                    resampling: Resampling::Sum,
                    output_type: Some(DataType::F64),
                    ..Default::default()
                };
                let out = warp(&[src], &o).unwrap();
                for r in 0..size.1 {
                    for c in 0..size.0 {
                        let got = out.raster.get(0, r as isize, c as isize);
                        match rectangle_sum(src, gt, c, r) {
                            Some(want) => assert!((got - want).abs() < 1e-9, "{name} {gt:?} ({c}, {r}): {got}, not {want}"),
                            None => assert_eq!(Some(got), out.nodata(), "{name} {gt:?} ({c}, {r}) has no valid source pixel"),
                        }
                    }
                }
            }
        }
    }

    /// The area of the convex polygon `poly` inside pixel `[x, x + 1] × [y, y + 1]`: the polygon
    /// clipped by each side of the pixel in turn, then the shoelace formula.
    fn clipped_area(poly: &[(f64, f64)], x: f64, y: f64) -> f64 {
        let mut p = poly.to_vec();
        let inside: [&dyn Fn((f64, f64)) -> f64; 4] = [&|p| p.0 - x, &|p| x + 1.0 - p.0, &|p| p.1 - y, &|p| y + 1.0 - p.1];
        for f in inside {
            let mut clipped = Vec::new();
            for i in 0..p.len() {
                let (a, b) = (p[i], p[(i + 1) % p.len()]);
                if f(a) >= 0.0 {
                    clipped.push(a);
                }
                if (f(a) >= 0.0) != (f(b) >= 0.0) {
                    let t = f(a) / (f(a) - f(b));
                    clipped.push((a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1)));
                }
            }
            p = clipped;
        }
        0.5 * (0..p.len()).map(|i| p[i].0 * p[(i + 1) % p.len()].1 - p[(i + 1) % p.len()].0 * p[i].1).sum::<f64>().abs()
    }

    #[test]
    fn floating_mode_uses_overlap_weights_and_keeps_equal_weight_ties() {
        let mut values = [(1.25, 0.1), (2.5, 0.7), (3.75, 0.2)];
        assert_eq!(area_value(Resampling::Mode, &mut values, false), Some(2.5));
        let mut ties = [(2.5, 0.5), (1.25, 0.5)];
        assert_eq!(area_value(Resampling::Mode, &mut ties, false), Some(2.5));
        let mut repeated = [(1.25, 0.4), (2.5, 0.7), (1.25, 0.4)];
        assert_eq!(area_value(Resampling::Mode, &mut repeated, false), Some(1.25));
    }

    #[test]
    fn angular_pole_polygon_shares_match_independent_clipping() {
        let polygon = [(0.3, 0.1), (3.7, 0.1), (3.7, 1.2), (1.6, 3.8), (0.3, 2.1)];
        let q = [polygon[0], polygon[1], polygon[2], polygon[3], polygon[4], polygon[4], polygon[4], polygon[4]];
        for clip in [(0.0, 5.0), (0.6, 3.4)] {
            let mut reference = polygon.to_vec();
            for (bound, sign) in [(clip.0, 1.0), (clip.1, -1.0)] {
                let mut clipped = Vec::new();
                for j in 0..reference.len() {
                    let (a, b) = (reference[j], reference[(j + 1) % reference.len()]);
                    let (da, db) = (sign * (a.0 - bound), sign * (b.0 - bound));
                    if da >= 0.0 {
                        clipped.push(a);
                    }
                    if (da >= 0.0) != (db >= 0.0) {
                        let t = da / (da - db);
                        clipped.push((bound, a.1 + t * (b.1 - a.1)));
                    }
                }
                reference = clipped;
            }
            for q in [q, std::array::from_fn(|i| q[7 - i])] {
                let footprint = SumFootprint::new_angular_clipped(q, 5, 5, clip).unwrap();
                let mut shares = Vec::new();
                footprint.shares(footprint.rows, &mut shares);
                let mut index = 0;
                for y in footprint.rows.0..footprint.rows.1 {
                    for x in footprint.cols.0..footprint.cols.1 {
                        let expected = clipped_area(&reference, x as f64, y as f64);
                        assert!((shares[index] - expected).abs() < 1e-12, "({x}, {y}): {} != {expected}", shares[index]);
                        index += 1;
                    }
                }
            }
        }
    }

    /// Output pixels turned on the source grid (by 10 degrees, and by 45) are quadrilaterals: the
    /// `sum` takes each source pixel times the area of it inside the output pixel's quadrilateral.
    #[test]
    fn sum_of_a_turned_output_pixel_takes_the_part_of_each_source_pixel_inside_it() {
        let ds = raster(24, 24, [0.0, 1.0, 0.0, 24.0, 0.0, -1.0], 32610, |c, r| (1 + c + 25 * r) as f64);
        // 8 x 8 output pixels of 0.9 and of 2.5 source pixels, which the grid overhangs in part.
        for (degrees, size) in [(10.0f64, 0.9), (45.0, 0.9), (10.0, 2.5)] {
            let (s, c) = degrees.to_radians().sin_cos();
            let gt = [2.3, size * c, size * s, 21.7, size * s, -size * c];
            let o = WarpOptions {
                dst_transform: Some(gt),
                size: Some((8, 8)),
                resampling: Resampling::Sum,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-1.0]),
                ..Default::default()
            };
            let out = warp(&[&ds], &o).unwrap();
            // A corner of the output grid, in source pixels.
            let corner =
                |i: usize, j: usize| (gt[0] + i as f64 * gt[1] + j as f64 * gt[2], 24.0 - (gt[3] + i as f64 * gt[4] + j as f64 * gt[5]));
            for j in 0..8 {
                for i in 0..8 {
                    let quad = [corner(i, j), corner(i + 1, j), corner(i + 1, j + 1), corner(i, j + 1)];
                    let mut want = None;
                    for y in 0..24 {
                        for x in 0..24 {
                            let area = clipped_area(&quad, x as f64, y as f64);
                            if area > 0.0 {
                                *want.get_or_insert(0.0) += area * ds.raster.get(0, y, x);
                            }
                        }
                    }
                    let got = out.raster.get(0, j as isize, i as isize);
                    match want {
                        Some(want) => assert!((got - want).abs() < 1e-9, "{degrees} degrees, {size} ({i}, {j}): {got}, not {want}"),
                        None => assert_eq!(Some(got), out.nodata(), "{degrees} degrees, {size} ({i}, {j}) covers no source pixel"),
                    }
                }
            }
        }
    }

    /// Over an output grid that covers a source whole, a floating-point `sum` keeps the source's
    /// total, up to floating-point rounding, across a change of CRS too, where output pixels are
    /// quadrilaterals on the source's grid: warped in memory (in one chunk and in many), read
    /// lazily, and written as it is warped; for a source whose output is a block, also with an
    /// error threshold below zero (which must not narrow a chunk's source window), and for one
    /// whose output is a strip wider than two batches of corners.
    #[test]
    fn sum_keeps_the_total_of_a_source_it_covers_across_a_reprojection() {
        let dir = tempfile::tempdir().unwrap();
        for (cols, rows, thresholds) in [(64, 48, &[0.125, -2.0][..]), (1100, 4, &[0.125][..])] {
            // 2.2 degrees west of the zone's central meridian, where its grid is turned by about
            // 1.3 degrees from longitude and latitude.
            let ds = raster(cols, rows, [300000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
            let total: f64 = ds.raster.data.to_f64_vec().iter().sum();
            let input = dir.path().join("src.tif");
            crate::write_raster_dataset(&ds, input.to_str().unwrap(), &Default::default()).unwrap();
            // The source's footprint and 0.002 degrees around it, in output pixels a little
            // smaller than the source's (30 m).
            let geographic = SpatialRef::from_epsg(4326).unwrap();
            let footprint = warp(&[&ds], &WarpOptions { dst_srs: Some(geographic.clone()), ..Default::default() }).unwrap();
            let (gt, (w, h)) = (footprint.geo_transform(), (footprint.raster.cols as f64, footprint.raster.rows as f64));
            let extent = (gt[0] - 0.002, gt[3] + h * gt[5] - 0.002, gt[0] + w * gt[1] + 0.002, gt[3] + 0.002);
            for (&error_threshold, memory_limit) in thresholds.iter().flat_map(|t| [(t, 64.0 * 1024.0 * 1024.0), (t, 2000.0)]) {
                let o = WarpOptions {
                    dst_srs: Some(geographic.clone()),
                    extent: Some(extent),
                    resolution: Some((0.0003, 0.00025)),
                    resampling: Resampling::Sum,
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![f64::NAN]),
                    memory_limit,
                    error_threshold,
                    ..Default::default()
                };
                let streamed = dir.path().join("out.tif");
                warp_to_path(&[input.to_str().unwrap().into()], &o, streamed.to_str().unwrap(), &Default::default()).unwrap();
                let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
                for (path, out) in [
                    ("memory", warp(&[&ds], &o).unwrap()),
                    ("lazy", warp_lazy(&mut lazy, &o).unwrap()),
                    ("streamed", crate::open_raster(streamed.to_str().unwrap()).unwrap()),
                ] {
                    let sum: f64 = out.raster.data.to_f64_vec().iter().filter(|v| !v.is_nan()).sum();
                    // Rounding apart (under 1e-15 of the total here), the sums are the total.
                    assert!(
                        ((sum - total) / total).abs() < 1e-12,
                        "{cols} x {rows} source, {path}, {memory_limit} bytes, error threshold {error_threshold}, {} x {} output: {sum}, not {total}",
                        out.raster.cols,
                        out.raster.rows
                    );
                }
            }
        }
    }

    /// Without a size, a resolution or an extent, `sum` rounds the suggested output's size up, as
    /// `gdalwarp -r sum` asks `GDALSuggestedWarpOutput2()` to (`GDAL_SWO_ROUND_UP_SIZE`): the
    /// output covers the whole source and keeps its total. Rounded to the nearest, the last row
    /// (and column) of these outputs was missing, and with them part of the total. Sizes and
    /// totals are those of GDAL 3.13.3 for the same 41 x 37 Float32 UTM 15N raster.
    #[test]
    fn sum_rounds_the_suggested_size_up_to_cover_the_whole_source() {
        let ds = raster(41, 37, [100.0, 10.0, 0.0, 500.0, 0.0, -10.0], 32615, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        let total = 37537.25;
        assert_eq!(ds.raster.data.to_f64_vec().iter().sum::<f64>(), total);
        for (epsg, sum_size, near_size, origin) in [
            (4326, (41, 38), (41, 37), (-97.48784799800276, 0.004509716313918138)),
            (32616, (42, 38), (41, 37), (-673652.1899873905, 506.9841153833499)),
            (3857, (41, 38), (41, 37), (-10852297.59766972, 502.0193242058349)),
        ] {
            let dst = SpatialRef::from_epsg(epsg).unwrap();
            for (resampling, size) in [(Resampling::Sum, sum_size), (Resampling::Nearest, near_size)] {
                let o = WarpOptions { dst_srs: Some(dst.clone()), resampling, output_type: Some(DataType::F64), ..Default::default() };
                let out = warp(&[&ds], &o).unwrap();
                assert_eq!((out.raster.cols, out.raster.rows), size, "EPSG:{epsg} {resampling:?}");
                let gt = out.geo_transform();
                assert!((gt[0] - origin.0).abs() <= 1e-9 * origin.0.abs() && (gt[3] - origin.1).abs() <= 1e-9, "EPSG:{epsg}: {gt:?}");
                if resampling == Resampling::Sum {
                    let sum: f64 = out.raster.data.to_f64_vec().iter().filter(|v| **v != -9999.0).sum();
                    assert!(((sum - total) / total).abs() < 1e-9, "EPSG:{epsg}: {sum}, not {total}");
                }
            }
        }
    }

    /// An output pixel much larger than the source holds the part of the source inside it, however
    /// far its corners lie beyond the source: one source pixel inside it, and a few source pixels
    /// across the line between two output pixels.
    #[test]
    fn sum_of_an_output_pixel_much_larger_than_the_source_takes_the_source_inside_it() {
        // Output pixels of 1 km; source pixels of 10 m, the 3 x 2 source's first column west of
        // the line between the output's columns, at x = 1000 m.
        let o = WarpOptions {
            dst_transform: Some([0.0, 1000.0, 0.0, 3000.0, 0.0, -1000.0]),
            size: Some((2, 2)),
            resampling: Resampling::Sum,
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-1.0]),
            ..Default::default()
        };
        for (x, (cols, rows), want) in
            [(1200.0, (1, 1), [-1.0, -1.0, -1.0, 7.0]), (990.0, (3, 2), [-1.0, -1.0, 7.0 + 10.0, 8.0 + 9.0 + 11.0 + 12.0])]
        {
            let ds = raster(cols, rows, [x, 10.0, 0.0, 1800.0, 0.0, -10.0], 32610, |c, r| (7 + c + 3 * r) as f64);
            let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-9), "{cols} x {rows} source: {got:?}, not {want:?}");
        }
    }

    /// The area methods other than `sum` summarize the source inside each output pixel, each source
    /// pixel weighed by its part inside both the output pixel and the source window, whatever the
    /// extent of the output grid. 200 x 200 source pixels of 10 m, each holding its column number,
    /// whose edges cut 100 m output pixels in half: on grids of 40, 100 and 1000 such pixels, each
    /// method writes the 21 x 21 output pixels the source meets, and row 15's columns 10, 11 and 30
    /// summarize source columns 0 to 4, 5 to 14 and 195 to 199, ten rows each.
    #[test]
    fn area_methods_take_the_source_inside_an_output_pixel_whatever_the_grid() {
        let ds = raster(200, 200, [1050.0, 10.0, 0.0, 9050.0, 0.0, -10.0], 32610, |c, _| c as f64);
        let methods = [
            (Resampling::Average, [2.0, 9.5, 197.0]),
            (Resampling::Rms, [6f64.sqrt(), 98.5f64.sqrt(), 38811f64.sqrt()]),
            (Resampling::Mode, [0.0, 5.0, 195.0]),
            (Resampling::Min, [0.0, 5.0, 195.0]),
            (Resampling::Max, [4.0, 14.0, 199.0]),
            (Resampling::Med, [2.0, 9.0, 197.0]),
            (Resampling::Q1, [1.0, 7.0, 196.0]),
            (Resampling::Q3, [3.0, 12.0, 198.0]),
        ];
        let mut wrong = Vec::new();
        for n in [40, 100, 1000] {
            for (resampling, want) in methods {
                let o = WarpOptions {
                    dst_transform: Some([0.0, 100.0, 0.0, 10000.0, 0.0, -100.0]),
                    size: Some((n, n)),
                    resampling,
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-1.0]),
                    ..Default::default()
                };
                let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
                let written = got.iter().filter(|v| **v != -1.0).count();
                let row = [10, 11, 30].map(|c| got[15 * n + c]);
                if written != 441 || row.iter().zip(want).any(|(g, w)| (g - w).abs() > 1e-9) {
                    wrong.push(format!("{n} x {n}, {resampling:?}: {written} written, {row:?} for {want:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// An output pixel much larger than the source holds, by every area method, the source inside
    /// it: the 3 x 2 source of 10 m pixels lies across the line between two output pixels of 1 km,
    /// its first column `[7, 10]` west of it and `[8, 9, 11, 12]` east of it.
    #[test]
    fn area_methods_of_an_output_pixel_much_larger_than_the_source_take_the_source_inside_it() {
        let ds = raster(3, 2, [990.0, 10.0, 0.0, 1800.0, 0.0, -10.0], 32610, |c, r| (7 + c + 3 * r) as f64);
        let mut wrong = Vec::new();
        for (resampling, west, east) in [
            (Resampling::Average, 8.5, 10.0),
            (Resampling::Rms, 74.5f64.sqrt(), 102.5f64.sqrt()),
            (Resampling::Mode, 7.0, 8.0),
            (Resampling::Min, 7.0, 8.0),
            (Resampling::Max, 10.0, 12.0),
            (Resampling::Med, 7.0, 9.0),
            (Resampling::Q1, 7.0, 8.0),
            (Resampling::Q3, 10.0, 11.0),
        ] {
            let o = WarpOptions {
                dst_transform: Some([0.0, 1000.0, 0.0, 3000.0, 0.0, -1000.0]),
                size: Some((2, 2)),
                resampling,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-1.0]),
                ..Default::default()
            };
            let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            let want = [-1.0, -1.0, west, east];
            if got.iter().zip(want).any(|(g, w)| (g - w).abs() > 1e-9) {
                wrong.push(format!("{resampling:?}: {got:?}, not {want:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// An output pixel whose footprint holds no source is left alone by every area method, as by
    /// `sum`, on every side of the source: 4 x 4 source pixels of 1 m, values 0 to 15, under 2 m
    /// output pixels from (-2, 6), whose first and last rows and columns lie just outside it.
    #[test]
    fn area_methods_leave_output_pixels_beside_the_source_alone() {
        let ds = raster(4, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, r| (c + 4 * r) as f64);
        let mut wrong = Vec::new();
        for (resampling, inside) in [
            (Resampling::Average, [2.5, 4.5, 10.5, 12.5]),
            (Resampling::Rms, [10.5f64.sqrt(), 24.5f64.sqrt(), 114.5f64.sqrt(), 160.5f64.sqrt()]),
            (Resampling::Mode, [0.0, 2.0, 8.0, 10.0]),
            (Resampling::Min, [0.0, 2.0, 8.0, 10.0]),
            (Resampling::Max, [5.0, 7.0, 13.0, 15.0]),
            (Resampling::Med, [1.0, 3.0, 9.0, 11.0]),
            (Resampling::Q1, [0.0, 2.0, 8.0, 10.0]),
            (Resampling::Q3, [4.0, 6.0, 12.0, 14.0]),
            (Resampling::Sum, [10.0, 18.0, 42.0, 50.0]),
        ] {
            let o = WarpOptions {
                dst_transform: Some([-2.0, 2.0, 0.0, 6.0, 0.0, -2.0]),
                size: Some((4, 4)),
                resampling,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-1.0]),
                ..Default::default()
            };
            let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            let mut want = [-1.0; 16];
            (want[5], want[6], want[9], want[10]) = (inside[0], inside[1], inside[2], inside[3]);
            if got.iter().zip(want).any(|(g, w)| (g - w).abs() > 1e-9) {
                wrong.push(format!("{resampling:?}: {got:?}, not {want:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// An output pixel with a corner that cannot be transformed is left alone by every area
    /// method, and one whose footprint on the source grid has no width still takes the source
    /// pixel under it. Under 10-degree pixels of longitude and latitude, over a source in an
    /// orthographic projection centred on (0, 0): from 80 degrees north to 80 south, the points
    /// past 90 degrees east or west lie beyond its horizon, and the 288 pixels there stay empty
    /// while the 288 between are written; from pole to pole, the two pixels between a pole and
    /// the central meridian have both corners on the meridian, and are written.
    #[test]
    fn area_methods_leave_output_pixels_whose_corners_do_not_transform_alone() {
        let ds = raster(128, 128, [-6.4e6, 1e5, 0.0, 6.4e6, 0.0, -1e5], 4326, |_, _| 1.0);
        let ortho = SpatialRef::parse("+proj=ortho +lat_0=0 +lon_0=0 +datum=WGS84 +units=m +no_defs").unwrap();
        let mut wrong = Vec::new();
        for resampling in [
            Resampling::Average,
            Resampling::Rms,
            Resampling::Mode,
            Resampling::Min,
            Resampling::Max,
            Resampling::Med,
            Resampling::Q1,
            Resampling::Q3,
        ] {
            let warped = |top: f64, rows: usize| {
                let o = WarpOptions {
                    src_srs: Some(ortho.clone()),
                    dst_srs: Some(SpatialRef::parse("EPSG:4326").unwrap()),
                    dst_transform: Some([-180.0, 10.0, 0.0, top, 0.0, -10.0]),
                    size: Some((36, rows)),
                    resampling,
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-1.0]),
                    ..Default::default()
                };
                warp(&[&ds], &o).unwrap().raster.data.to_f64_vec()
            };
            // Columns 9 to 26 span longitudes -90 to 90.
            let got = warped(80.0, 16);
            let near = |i: usize| (9..27).contains(&(i % 36));
            let beyond = got.iter().enumerate().filter(|&(i, v)| !near(i) && *v != -1.0).count();
            let written = got.iter().enumerate().filter(|&(i, v)| near(i) && *v == 1.0).count();
            // Beside the central meridian, by the poles: row 0, column 17 (80° N to 90° N, 10° W to
            // 0°) and row 17, column 18 (90° S to 80° S, 0° to 10° E). Their two corners lie on the
            // meridian, so their footprints have no width.
            let poles = warped(90.0, 18);
            let (by_north_pole, by_south_pole) = (poles[17], poles[17 * 36 + 18]);
            let meridian = [by_north_pole, by_south_pole];
            if (beyond, written, meridian) != (0, 288, [1.0, 1.0]) {
                wrong.push(format!(
                    "{resampling:?}: {beyond} written beyond the horizon, {written} of 288 within it, {meridian:?} by the poles"
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A footprint without width or height takes the source pixel it lies on, each pixel holding
    /// its left and top edges. From a polar stereographic source whose top left corner is the
    /// pole, between the meridians 45° W (its left edge) and 45° E (its top edge), the EPSG:4326
    /// pixels by the pole from 50° W to 45° W and from 40° E to 45° E have both corners on one of
    /// those edges, and take the source's first column or row. The pixel from 45° W to 40° W,
    /// whose footprint lies inside the source, takes it too, and the pixels beside the source, west
    /// and east of them, are left alone.
    #[test]
    fn area_methods_take_a_footprint_without_width_on_the_source_left_or_top_edge() {
        let ds = raster(100, 100, [0.0, 1e4, 0.0, 0.0, 0.0, -1e4], 3413, |_, _| 1.0);
        let mut wrong = Vec::new();
        for resampling in [
            Resampling::Average,
            Resampling::Rms,
            Resampling::Mode,
            Resampling::Min,
            Resampling::Max,
            Resampling::Med,
            Resampling::Q1,
            Resampling::Q3,
        ] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                dst_transform: Some([-180.0, 5.0, 0.0, 90.0, 0.0, -5.0]),
                size: Some((72, 1)),
                resampling,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-1.0]),
                error_threshold: 0.0,
                ..Default::default()
            };
            let row = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            // 55° W to 50° W, 50° W to 45° W, 45° W to 40° W; 40° E to 45° E, 45° E to 50° E.
            let got = [25, 26, 27, 44, 45].map(|i| row[i]);
            if got != [-1.0, 1.0, 1.0, 1.0, -1.0] {
                wrong.push(format!("{resampling:?}: {got:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A turned output pixel whose corners lie about 2e19 source pixels from the source, beyond
    /// the range of a 64-bit integer, still holds the source inside it whole.
    #[test]
    fn sum_of_an_output_pixel_with_corners_beyond_the_integer_range_takes_the_source_inside_it() {
        // 2 x 2 source pixels of 1e-15 m at the origin, in one output pixel of 40 km turned by 10
        // degrees and centred on them.
        let ds = raster(2, 2, [0.0, 1e-15, 0.0, 2e-15, 0.0, -1e-15], 32610, |c, r| (1 + c + 2 * r) as f64);
        let (s, c) = 10f64.to_radians().sin_cos();
        let size = 40000.0;
        let o = WarpOptions {
            dst_transform: Some([-0.5 * size * (c + s), size * c, size * s, -0.5 * size * (s - c), size * s, -size * c]),
            size: Some((1, 1)),
            resampling: Resampling::Sum,
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-1.0]),
            ..Default::default()
        };
        assert_eq!(warp(&[&ds], &o).unwrap().raster.data.to_f64_vec(), [1.0 + 2.0 + 3.0 + 4.0]);
    }

    /// A `sum`'s corners are transformed exactly, whatever the error threshold. A Web Mercator tile
    /// at z13 (13/4419/2617) over 10 m UTM 33N pixels, about 1.1 of them across an output pixel, of
    /// values that rise along y: the default threshold gives the pixels of an exact
    /// transformation, bit for bit. Interpolated across a 512-column batch, which a 256-column
    /// tile only half fills, the corners followed a chord of each row's curve on the source grid,
    /// off it by up to 0.09 pixels and on one side, which moved the footprints about 0.06 pixels
    /// up and the total by -5.2e-5.
    #[test]
    fn a_sum_transforms_its_corners_exactly_whatever_the_threshold() {
        let ds = raster(400, 400, [447090.0, 10.0, 0.0, 6022390.0, 0.0, -10.0], 32633, |_, r| 1000.0 + r as f64);
        let px = 19.109257071294063;
        let warped = |error_threshold: f64| {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()),
                dst_transform: Some([1580106.248711165, px, 0.0, 7235223.349361643, 0.0, -px]),
                size: Some((256, 256)),
                resampling: Resampling::Sum,
                output_type: Some(DataType::F64),
                error_threshold,
                ..Default::default()
            };
            warp(&[&ds], &o).unwrap().raster.data.to_f64_vec()
        };
        let exact = warped(0.0);
        for threshold in [0.125, 4.0] {
            let actual = warped(threshold);
            assert_eq!(actual, exact, "threshold {threshold}");
        }
    }

    /// GDAL 3.13.3's sampled source window is insufficient for exact sum footprints near
    /// polar extrema: its 18-degree samples miss extrema at 45-degree longitudes by 41 pixels.
    /// The region spans several corner batches and begins off their boundaries.
    #[test]
    fn sum_source_window_contains_curved_footprints() {
        let src = SpatialRef::from_epsg(3413).unwrap();
        let dst = SpatialRef::from_epsg(4326).unwrap();
        let gt = [-5_000_000.0, 1000.0, 0.0, 5_000_000.0, 0.0, -1000.0];
        let rw = RegionWarp::new(
            (10000, 10000),
            gt,
            &src,
            &dst,
            [-181.75, 0.25, 0.0, 61.0, 0.0, -1.0],
            Resampling::Sum,
            0.125,
            DataType::F64,
            vec![None],
            None,
        )
        .unwrap();
        let (sx, sy, sw, sh) = rw.source_window((7, 0, 1440, 1)).unwrap();
        assert!(sw < 9000 && sh < 9000, "must not use the whole-source fallback");
        let ctx = rw.context();
        let mut scratch = CornerBatch::default();
        for y in 0..=1 {
            let row = ctx.sum_corner_row(7, y, 1440, &mut scratch);
            for ((x, y), ok) in row.x.into_iter().zip(row.y).zip(row.ok) {
                if ok {
                    assert!(x >= sx as f64 && x <= (sx + sw) as f64, "x={x}, window {sx}+{sw}");
                    assert!(y >= sy as f64 && y <= (sy + sh) as f64, "y={y}, window {sy}+{sh}");
                }
            }
        }
    }

    /// A polar stereographic CRS projects the pole it is centred on to its origin, so a `sum` into
    /// a longitude and latitude grid whose edge is that pole writes the row along it, whose pixels
    /// have two corners on the pole, and keeps the total of the source it covers: 1,000 km of
    /// 10 km pixels centred on the North Pole (EPSG:3413) into 1° pixels from 80° N to 90° N, and
    /// on the South Pole (EPSG:3031) into 1° pixels from 90° S to 80° S.
    #[test]
    fn sum_into_a_grid_whose_edge_is_a_pole_writes_the_row_along_it() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        for (epsg, top, edge_row) in [(3413, 90.0, 0), (3031, -80.0, 9)] {
            let ds = raster(100, 100, [-500_000.0, 10_000.0, 0.0, 500_000.0, 0.0, -10_000.0], epsg, |_, _| 1.0);
            let o = WarpOptions {
                dst_srs: Some(geographic.clone()),
                dst_transform: Some([-180.0, 1.0, 0.0, top, 0.0, -1.0]),
                size: Some((360, 10)),
                resampling: Resampling::Sum,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![f64::NAN]),
                ..Default::default()
            };
            let out = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            let written = out[edge_row * 360..(edge_row + 1) * 360].iter().filter(|v| !v.is_nan()).count();
            let total: f64 = out.iter().filter(|v| !v.is_nan()).sum();
            assert!(
                written == 360 && ((total - 10_000.0) / 10_000.0).abs() < 1e-9,
                "EPSG:{epsg}: {written} of the 360 pixels along the pole written, total {total} of 10000"
            );
        }
    }

    /// The longitude and latitude grid suggested for a polar stereographic raster that covers the
    /// pole it is centred on takes in every longitude, and reaches both that pole and the latitude
    /// of the raster's boundary farthest from it, each to within one of its pixels, as its size is
    /// rounded to whole pixels: 10,000 km of 10 km pixels centred on the North Pole (EPSG:3413)
    /// and on the South Pole (EPSG:3031).
    #[test]
    fn suggested_longitude_and_latitude_grid_of_a_polar_raster_reaches_its_pole() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        for (epsg, pole) in [(3413, 90.0), (3031, -90.0)] {
            let src = SpatialRef::from_epsg(epsg).unwrap();
            // The latitude of the raster's boundary farthest from the pole, every 10 km along it.
            let to_geographic = Transformer::new(&src, &geographic).unwrap();
            let far = (0..=1000)
                .flat_map(|i| {
                    let t = -5_000_000.0 + i as f64 * 10_000.0;
                    [(t, -5_000_000.0), (t, 5_000_000.0), (-5_000_000.0, t), (5_000_000.0, t)]
                })
                .map(|(x, y)| to_geographic.transform(x, y).unwrap().1)
                .fold(pole, |far: f64, lat| if pole > 0.0 { far.min(lat) } else { far.max(lat) });
            let gt = [-5_000_000.0, 10_000.0, 0.0, 5_000_000.0, 0.0, -10_000.0];
            let (gt, w, h) = suggested_grid(1000, 1000, gt, &src, &geographic).unwrap();
            let (left, right, top, bottom) = (gt[0], gt[0] + w as f64 * gt[1], gt[3], gt[3] + h as f64 * gt[5]);
            let (pole_edge, far_edge) = if pole > 0.0 { (top, bottom) } else { (bottom, top) };
            // The North Pole edge lands on the pole exactly. The South Pole edge can fall short of
            // it by up to a pixel, as the grid's height is rounded from the top edge.
            assert!(
                (pole_edge - pole).abs() < -gt[5]
                    && (far_edge - far).abs() < -gt[5]
                    && (left + 180.0).abs() < 1e-9
                    && (right - 180.0).abs() < 1e-9,
                "EPSG:{epsg}: {w} x {h} pixels over longitudes {left} to {right} and latitudes {bottom} to {top}, for a raster \
                 reaching {far}"
            );
        }
    }

    /// The polar aspect of the Lambert azimuthal equal-area projection takes the whole Earth onto a
    /// disk whose rim is the opposite pole, and the default grid of a world warped into it is the
    /// square around that disk, whose edges lie beyond the rim but where they touch it: the
    /// pixels of its corners, more than a pixel beyond the rim, are left nodata, and every pixel
    /// more than a pixel within it is written. A world of 1° pixels (3 along 90° N, 2 along 90° S,
    /// 1 elsewhere) into the WGS 84 EASE-Grid 2.0 South (EPSG:6932) and the North Pole LAEA
    /// Atlantic (EPSG:3574).
    #[test]
    fn world_warped_into_a_polar_lambert_azimuthal_equal_area_disk_fills_the_disk_only() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let world = raster(360, 180, [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], 4326, |_, r| match r {
            0 => 3.0,
            179 => 2.0,
            _ => 1.0,
        });
        for (epsg, opposite) in [(6932, 90.0), (3574, -90.0)] {
            let dst = SpatialRef::from_epsg(epsg).unwrap();
            let (x, y) = Transformer::new(&geographic, &dst).unwrap().transform(0.0, opposite * 0.999_999_99).unwrap();
            let rim = x.hypot(y);
            let o = WarpOptions {
                dst_srs: Some(dst),
                resampling: Resampling::Nearest,
                dst_nodata: Nodata::Values(vec![0.0]),
                ..Default::default()
            };
            let out = warp(&[&world], &o).unwrap();
            let (gt, w, h) = (out.geo_transform(), out.raster.cols, out.raster.rows);
            let values = out.raster.data.to_f64_vec();
            let (mut outside, mut written_outside, mut inside, mut written_inside) = (0, 0, 0, 0);
            for r in 0..h {
                for c in 0..w {
                    let (x, y) = apply_gt(&gt, c as f64 + 0.5, r as f64 + 0.5);
                    let written = usize::from(values[r * w + c] != 0.0);
                    if x.hypot(y) > rim + gt[1] {
                        (outside, written_outside) = (outside + 1, written_outside + written);
                    } else if x.hypot(y) < rim - gt[1] {
                        (inside, written_inside) = (inside + 1, written_inside + written);
                    }
                }
            }
            assert!(
                outside > 0 && written_outside == 0 && written_inside == inside,
                "EPSG:{epsg}: {w} x {h} pixels; {written_outside} of the {outside} beyond the rim written, {written_inside} \
                 of the {inside} within it"
            );
        }
    }

    /// The source rows that the centres of an output's pixels lie in: for a grid of `size`
    /// pixels of `px` metres from `origin` in `epsg`, and a longitude and latitude source of
    /// `res`-degree rows from latitude `north` to `south`, each pixel's row, or `None` for a
    /// centre outside the source.
    fn centre_rows(epsg: u32, origin: (f64, f64), size: (usize, usize), px: f64, (north, south, res): (f64, f64, f64)) -> Vec<Option<f64>> {
        let back = Transformer::new(&SpatialRef::from_epsg(epsg).unwrap(), &SpatialRef::from_epsg(4326).unwrap()).unwrap();
        (0..size.0 * size.1)
            .map(|k| {
                let (x, y) = (origin.0 + ((k % size.0) as f64 + 0.5) * px, origin.1 - ((k / size.0) as f64 + 0.5) * px);
                let (_, lat) = back.transform(x, y).ok()?;
                let row = ((north - lat) / res).floor();
                (row >= 0.0 && row < ((north - south) / res).round()).then_some(row)
            })
            .collect()
    }

    /// The two samplings a warp plans its source windows in: the default, stable one, and the
    /// chunk-dependent one of `grid_invariant: false`, whose windows (but a `sum`'s) are bounded by
    /// points sampled along their edges and by the poles of the source's CRS
    /// (`estimate_source_window`).
    const SAMPLINGS: [(bool, &str); 2] = [(true, "stable"), (false, "chunk-dependent")];

    /// A warp of a longitude and latitude source of `res`-degree pixels from latitude `north` to
    /// `south`, at every longitude, each holding its row number plus one, by `resampling` into a
    /// grid of `size` pixels of `px` metres from `origin` in `epsg`, with 0 as nodata, in the
    /// sampling `grid_invariant` selects.
    #[allow(clippy::too_many_arguments)]
    fn warp_rows_into(
        epsg: u32,
        origin: (f64, f64),
        size: (usize, usize),
        px: f64,
        (north, south, res): (f64, f64, f64),
        resampling: Resampling,
        memory_limit: f64,
        grid_invariant: bool,
    ) -> Vec<f64> {
        let (cols, rows) = ((360.0 / res).round() as usize, ((north - south) / res).round() as usize);
        let src = typed_raster(DataType::F32, cols, rows, [-180.0, res, 0.0, north, 0.0, -res], 4326, |_, r| (r + 1) as f64);
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(epsg).unwrap()),
            dst_transform: Some([origin.0, px, 0.0, origin.1, 0.0, -px]),
            size: Some(size),
            resampling,
            dst_nodata: Nodata::Values(vec![0.0]),
            memory_limit,
            grid_invariant,
            ..Default::default()
        };
        warp(&[&src], &o).unwrap().raster.data.to_f64_vec()
    }

    /// Every pixel whose centre lies in the source is written; by nearest neighbour, with the
    /// row its centre lies in, or the next one (the transformation is approximated to within an
    /// eighth of a pixel).
    fn assert_written_up_to_the_pole(label: &str, rows: &[Option<f64>], out: &[f64], nearest: bool) {
        let covered = rows.iter().flatten().count();
        let unwritten = rows.iter().zip(out).filter(|(r, v)| r.is_some() && **v == 0.0).count();
        assert!(covered > 0 && unwritten == 0, "{label}: {unwritten} of the {covered} pixels the source covers unwritten");
        if nearest {
            for (k, (r, v)) in rows.iter().zip(out).enumerate() {
                if let Some(r) = r {
                    assert!((v - (r + 1.0)).abs() <= 1.0, "{label}: pixel {k} holds row {}, its centre lies in row {r}", v - 1.0);
                }
            }
        }
    }

    /// NSIDC's 25 km polar stereographic grids, north (EPSG:3413, 304 x 448 pixels) and south
    /// (EPSG:3976, 316 x 332), each with its pole inside, warped from a longitude and latitude
    /// source of 1° pixels from 90° N to 30° N and from 60° S to 90° S, in both samplings
    /// (`SAMPLINGS`): every pixel the source covers is written, by every method, and by nearest
    /// neighbour with its centre's row or the next. So is the same grid warped as four parts
    /// whose corners meet at the pole, and warped in chunks under memory limits that split it.
    /// The eight area methods other than `sum` take most of the time: they write 50 km pixels, not
    /// 25 km ones, over the same extent, with the pole at a corner of four pixels too.
    #[test]
    fn a_warp_into_a_polar_grid_holding_the_pole_writes_up_to_it() {
        let grids = [
            ("north", 3413, (-3_850_000.0, 5_850_000.0), (304, 448), (90.0, 30.0, 1.0)),
            ("south", 3976, (-3_950_000.0, 4_350_000.0), (316, 332), (-60.0, -90.0, 1.0)),
        ];
        let unlimited = WarpOptions::default().memory_limit;
        for (grid_invariant, sampling) in SAMPLINGS {
            for (label, epsg, origin, size, src) in grids {
                let rows = centre_rows(epsg, origin, size, 25_000.0, src);
                let half = (size.0 / 2, size.1 / 2);
                let half_rows = centre_rows(epsg, origin, half, 50_000.0, src);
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
                    let (size, px, rows) =
                        if m.is_area_based() && m != Resampling::Sum { (half, 50_000.0, &half_rows) } else { (size, 25_000.0, &rows) };
                    let out = warp_rows_into(epsg, origin, size, px, src, m, unlimited, grid_invariant);
                    assert_written_up_to_the_pole(&format!("{sampling}, {label} {m:?}"), rows, &out, m == Resampling::Nearest);
                }
                for limit in [200_000.0, 60_000.0] {
                    let out = warp_rows_into(epsg, origin, size, 25_000.0, src, Resampling::Nearest, limit, grid_invariant);
                    assert_written_up_to_the_pole(&format!("{sampling}, {label} in chunks of {limit} bytes"), &rows, &out, true);
                }
                // Four parts, split at the pixel boundaries through the pole.
                let (pc, pr) = ((-origin.0 / 25_000.0) as usize, (origin.1 / 25_000.0) as usize);
                let mut parts = vec![0.0; size.0 * size.1];
                for (c0, c1, r0, r1) in [(0, pc, 0, pr), (pc, size.0, 0, pr), (0, pc, pr, size.1), (pc, size.0, pr, size.1)] {
                    let corner = (origin.0 + c0 as f64 * 25_000.0, origin.1 - r0 as f64 * 25_000.0);
                    let part =
                        warp_rows_into(epsg, corner, (c1 - c0, r1 - r0), 25_000.0, src, Resampling::Nearest, unlimited, grid_invariant);
                    for r in r0..r1 {
                        parts[r * size.0 + c0..r * size.0 + c1].copy_from_slice(&part[(r - r0) * (c1 - c0)..(r - r0 + 1) * (c1 - c0)]);
                    }
                }
                assert_written_up_to_the_pole(&format!("{sampling}, {label} in four parts"), &rows, &parts, true);
            }
        }
    }

    /// Windows around the North Pole, of 25 km pixels, from a source of 0.05° pixels from 90° N to
    /// 85° N: of 20 x 20 pixels (a pixel between the points sampled along an edge), one holding
    /// it at its centre, one with its corner on it, and ones missing it by a quarter of a pixel
    /// past a corner or an edge, by a pixel and by two; of 100 x 20 (five pixels between those
    /// points along the long edges), one with its long edge through it and one missing it by a
    /// quarter of a pixel past that edge, each between two of those points; and a grid of 400 x
    /// 400 pixels from a source of 1° pixels from 90° N to 30° N, warped in four chunks of which
    /// the first holds the pole at its centre. In both samplings (`SAMPLINGS`), each pixel the
    /// source covers is written, with its centre's row or the next.
    #[test]
    fn a_warp_window_holding_or_just_missing_the_pole_writes_up_to_it() {
        let (cap, rows_of_1) = ((90.0, 85.0, 0.05), (90.0, 30.0, 1.0));
        let unlimited = WarpOptions::default().memory_limit;
        for (grid_invariant, sampling) in SAMPLINGS {
            for (label, origin, size, src, limit) in [
                ("holding it at its centre", (-500_000.0, 500_000.0), (40, 40), cap, unlimited),
                ("with its corner on it", (-500_000.0, 500_000.0), (20, 20), cap, unlimited),
                ("missing it by a quarter of a pixel past its corner", (-506_250.0, 506_250.0), (20, 20), cap, unlimited),
                ("missing it by a quarter of a pixel past its edge", (-506_250.0, 250_000.0), (20, 20), cap, unlimited),
                ("missing it by a pixel past its corner", (-525_000.0, 525_000.0), (20, 20), cap, unlimited),
                ("missing it by two pixels past its edge", (-550_000.0, 250_000.0), (20, 20), cap, unlimited),
                ("with its edge through it, between two sampled points", (-1_312_500.0, 0.0), (100, 20), cap, unlimited),
                ("missing it by a quarter of a pixel, between two sampled points", (-1_312_500.0, -6_250.0), (100, 20), cap, unlimited),
                ("in four chunks, the first holding it at its centre", (-2_500_000.0, 2_500_000.0), (400, 400), rows_of_1, 300_000.0),
            ] {
                let rows = centre_rows(3413, origin, size, 25_000.0, src);
                let out = warp_rows_into(3413, origin, size, 25_000.0, src, Resampling::Nearest, limit, grid_invariant);
                assert_written_up_to_the_pole(&format!("{sampling}, {label}"), &rows, &out, true);
            }
        }
    }

    /// A grid of 400 x 200 pixels of 25 km below the North Pole (EPSG:3413), its top edge ten
    /// pixels from the pole, which lies midway between two of the points sampled along that edge
    /// (twenty pixels apart), warped whole from a longitude and latitude source of 1° pixels from
    /// 90° N to 90° S. The pixel centres nearest the pole lie closer to it than those points, in a
    /// source row above theirs. In both samplings (`SAMPLINGS`), each pixel is written, by nearest
    /// neighbour with its centre's row or the next, and by `average`.
    #[test]
    fn a_warp_window_whose_edge_passes_near_the_pole_writes_up_to_it() {
        let (world, origin, size) = ((90.0, -90.0, 1.0), (-4_750_000.0, -250_000.0), (400, 200));
        let rows = centre_rows(3413, origin, size, 25_000.0, world);
        let unlimited = WarpOptions::default().memory_limit;
        for (grid_invariant, sampling) in SAMPLINGS {
            for m in [Resampling::Nearest, Resampling::Average] {
                let out = warp_rows_into(3413, origin, size, 25_000.0, world, m, unlimited, grid_invariant);
                assert_written_up_to_the_pole(&format!("{sampling}, {m:?}"), &rows, &out, m == Resampling::Nearest);
            }
        }
    }

    /// NSIDC's north grid (EPSG:3413, 304 x 448 pixels of 25 km), moved a quarter of a pixel
    /// east so that no pixel centre lies on the 180° meridian, the source's edge, from the 1°
    /// source of 90° N to 30° N given in radians and in grads, whose pole lies a quarter of the
    /// CRS's longitude period from its equator, in its own unit. In both samplings
    /// (`SAMPLINGS`), each pixel the source covers is written, by nearest neighbour with its
    /// centre's row or the next.
    #[test]
    fn a_polar_grid_from_a_source_in_radians_or_grads_is_written_up_to_the_pole() {
        let (origin, size) = ((-3_856_250.0, 5_850_000.0), (304, 448));
        let rows = centre_rows(3413, origin, size, 25_000.0, (90.0, 30.0, 1.0));
        let degrees = typed_raster(DataType::F32, 360, 60, [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], 4326, |_, r| (r + 1) as f64);
        for (unit, radians) in [("radian", 1.0), ("grad", std::f64::consts::PI / 200.0)] {
            let wkt = format!(
                r#"GEOGCS["WGS84 {unit}",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["{unit}",{radians}]]"#
            );
            let srs = SpatialRef::parse(&wkt).unwrap();
            let per_degree = 1f64.to_radians() / radians;
            assert!((srs.longitude_period().unwrap() - 360.0 * per_degree).abs() < 1e-9, "{unit}");
            let mut source = degrees.clone();
            source.set_geo_transform([-180.0 * per_degree, per_degree, 0.0, 90.0 * per_degree, 0.0, -per_degree]);
            source.raster.crs = srs.to_crs_info();
            for (grid_invariant, sampling) in SAMPLINGS {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(3413).unwrap()),
                    dst_transform: Some([origin.0, 25_000.0, 0.0, origin.1, 0.0, -25_000.0]),
                    size: Some(size),
                    resampling: Resampling::Nearest,
                    dst_nodata: Nodata::Values(vec![0.0]),
                    grid_invariant,
                    ..Default::default()
                };
                let out = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
                assert_written_up_to_the_pole(&format!("{sampling}, {unit}"), &rows, &out, true);
            }
        }
    }

    /// A rotated-pole source (`+proj=ob_tran`, whose coordinates are degrees and which has no
    /// longitude period), its grid's north pole at 60° N 0° E, of 1° pixels from rotated latitude
    /// 90° to 30°, at every rotated longitude, warped into a Lambert azimuthal equal-area grid
    /// centred on that pole (200 x 200 pixels of 25 km). In both samplings (`SAMPLINGS`), each
    /// pixel the source covers is written, by nearest neighbour with its centre's row or the next.
    #[test]
    fn a_grid_holding_the_pole_of_a_rotated_pole_source_is_written_up_to_it() {
        let rotated = SpatialRef::parse("+proj=ob_tran +o_proj=longlat +o_lon_p=0 +o_lat_p=60 +lon_0=180 +datum=WGS84 +no_defs").unwrap();
        assert!(rotated.is_rotated_pole() && rotated.longitude_period().is_none());
        let laea = SpatialRef::parse("+proj=laea +lat_0=60 +lon_0=0 +datum=WGS84 +units=m +no_defs").unwrap();
        let (origin, size, px) = ((-2_500_000.0, 2_500_000.0), (200, 200), 25_000.0);
        let back = Transformer::new(&laea, &rotated).unwrap();
        let rows: Vec<Option<f64>> = (0..size.0 * size.1)
            .map(|k| {
                let (x, y) = (origin.0 + ((k % size.0) as f64 + 0.5) * px, origin.1 - ((k / size.0) as f64 + 0.5) * px);
                let (_, latitude) = back.transform(x, y).ok()?;
                let row = (90.0 - latitude).floor();
                (0.0..60.0).contains(&row).then_some(row)
            })
            .collect();
        let mut source = typed_raster(DataType::F32, 360, 60, [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], 4326, |_, r| (r + 1) as f64);
        source.raster.crs = rotated.to_crs_info();
        for (grid_invariant, sampling) in SAMPLINGS {
            let o = WarpOptions {
                dst_srs: Some(laea.clone()),
                dst_transform: Some([origin.0, px, 0.0, origin.1, 0.0, -px]),
                size: Some(size),
                resampling: Resampling::Nearest,
                dst_nodata: Nodata::Values(vec![0.0]),
                grid_invariant,
                ..Default::default()
            };
            let out = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
            assert_written_up_to_the_pole(&format!("{sampling}, rotated pole"), &rows, &out, true);
        }
    }

    /// NSIDC's north grid (EPSG:3413, 304 x 448 pixels of 25 km), warped whole from longitude and
    /// latitude sources of 1° pixels holding every longitude and latitude, whose geotransforms
    /// turn their axes: one transposed (`[-180, 0, 1, 90, -1, 0]`, longitude down its rows) and
    /// one rotated by 30° (402 x 336 pixels about 0° E 0° N). In both samplings (`SAMPLINGS`),
    /// every pixel whose centre lies in the source is written: the window of the chunk holding the
    /// pole reaches it at every longitude the source's corners span.
    #[test]
    fn a_polar_grid_from_a_transposed_or_rotated_source_is_written_up_to_the_pole() {
        let back = Transformer::new(&SpatialRef::from_epsg(3413).unwrap(), &SpatialRef::from_epsg(4326).unwrap()).unwrap();
        let (origin, size, px) = ((-3_850_000.0, 5_850_000.0), (304, 448), 25_000.0);
        // The rotated grid's half widths along its axes: the world's corners lie within them.
        let ((sin, cos), (u, v)) = (30f64.to_radians().sin_cos(), (201.0, 168.0));
        for (label, (w, h), gt) in [
            ("transposed", (180, 360), [-180.0, 0.0, 1.0, 90.0, -1.0, 0.0]),
            ("rotated by 30°", (402, 336), [-u * cos - v * sin, cos, sin, -u * sin + v * cos, sin, -cos]),
        ] {
            let inv = invert_gt(&gt).unwrap();
            let covered: Vec<bool> = (0..size.0 * size.1)
                .map(|k| {
                    let (x, y) = (origin.0 + ((k % size.0) as f64 + 0.5) * px, origin.1 - ((k / size.0) as f64 + 0.5) * px);
                    back.transform(x, y).is_ok_and(|(lon, lat)| {
                        let (c, r) = apply_gt(&inv, lon, lat);
                        (0.0..w as f64).contains(&c) && (0.0..h as f64).contains(&r)
                    })
                })
                .collect();
            let mut source = typed_raster(DataType::F32, w, h, [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], 4326, |_, _| 1.0);
            source.set_geo_transform(gt);
            for (grid_invariant, sampling) in SAMPLINGS {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(3413).unwrap()),
                    dst_transform: Some([origin.0, px, 0.0, origin.1, 0.0, -px]),
                    size: Some(size),
                    resampling: Resampling::Nearest,
                    dst_nodata: Nodata::Values(vec![0.0]),
                    grid_invariant,
                    ..Default::default()
                };
                let out = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
                let n = covered.iter().filter(|c| **c).count();
                let unwritten = covered.iter().zip(&out).filter(|(c, v)| **c && **v == 0.0).count();
                assert!(n > 0 && unwritten == 0, "{sampling}, {label}: {unwritten} of the {n} pixels the source covers unwritten");
            }
        }
    }

    /// The poles of a source's CRS are looked for only when a window of the chunk-dependent
    /// sampling first needs them: neither when the transformer is made nor for the stable
    /// sampling's windows. They are never looked for in a source georeferenced by GCPs, whether
    /// given to `RegionWarp::with_gcps` or in a warp's options.
    #[test]
    fn a_sources_poles_are_looked_for_only_when_a_chunk_dependent_window_needs_them() {
        let (geographic, polar) = (SpatialRef::from_epsg(4326).unwrap(), SpatialRef::from_epsg(3413).unwrap());
        let dst_gt = [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0];
        let (size, src_gt, region) = ((360, 60), [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], (0, 0, 304, 448));
        let new = |grid_invariant: bool| {
            RegionWarp::new(size, src_gt, &geographic, &polar, dst_gt, Resampling::Nearest, 0.125, DataType::F32, vec![None], Some(0.0))
                .unwrap()
                .with_grid_invariance(grid_invariant)
        };
        let stable = new(true);
        assert!(stable.t.src_poles.get().is_none(), "looked for when the transformer was made");
        assert!(stable.source_window(region).is_some());
        assert!(stable.t.src_poles.get().is_none(), "looked for by a window of the stable sampling");
        let chunk_dependent = new(false);
        assert!(chunk_dependent.source_window(region).is_some());
        assert!(matches!(chunk_dependent.t.src_poles.get(), Some(SourcePoles::Angular(q)) if *q == 90.0));
        let gcp = |pixel: f64, line: f64| crate::Gcp { pixel, line, x: -180.0 + pixel, y: 90.0 - line, ..Default::default() };
        let gcps = [gcp(0.0, 0.0), gcp(360.0, 0.0), gcp(0.0, 60.0), gcp(360.0, 60.0), gcp(180.0, 30.0)];
        let transformer = super::super::gcp::GcpTransformer::new(&gcps, super::super::gcp::GcpMethod::Auto, 0).unwrap();
        let with_gcps = RegionWarp::with_gcps(
            size,
            transformer,
            &geographic,
            &polar,
            dst_gt,
            Resampling::Nearest,
            0.125,
            DataType::F32,
            vec![None],
            Some(0.0),
        )
        .unwrap()
        .with_grid_invariance(false);
        assert!(with_gcps.source_window(region).is_some());
        assert!(matches!(with_gcps.t.src_poles(), SourcePoles::None), "looked for in a source with GCPs (RegionWarp)");
        let source = typed_raster(DataType::F32, size.0, size.1, src_gt, 4326, |_, _| 1.0);
        let o = WarpOptions {
            gcps: gcps.to_vec(),
            dst_srs: Some(polar.clone()),
            dst_transform: Some(dst_gt),
            size: Some((304, 448)),
            grid_invariant: false,
            ..Default::default()
        };
        let plan = Plan::new(&[&source], &o).unwrap();
        assert!(matches!(plan.transformer(0).unwrap().src_poles(), SourcePoles::None), "looked for in a source with GCPs (warp)");
    }

    /// A region of an NSIDC north grid (EPSG:3413, 25 km pixels) in the chunk-dependent sampling
    /// (`grid_invariant: false`), from a longitude and latitude source of 1° pixels from 90° N (or
    /// from 80° N, short of the pole) to 30° N. Its source window reaches the pole's row (or the
    /// source's first) and every column, its bounds too, when the region holds the pole inside;
    /// with the pole on its corner, the pole's row, and not every column unless its quarter holds
    /// the 180° meridian; a region away from the pole does not reach it. The kernel scale of that
    /// quarter takes the 90 columns its samples span across the meridian, not the longitude its
    /// point on the pole resolves to (45° W); the other quarters', whose samples do not cross the
    /// meridian, take the columns their windows read, that point included.
    #[test]
    fn a_source_window_reaches_a_pole_inside_its_region() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let polar = SpatialRef::from_epsg(3413).unwrap();
        let dst_gt = [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0];
        for north in [90.0, 80.0] {
            let rows = (north - 30.0) as usize;
            let rw = RegionWarp::new(
                (360, rows),
                [-180.0, 1.0, 0.0, north, 0.0, -1.0],
                &geographic,
                &polar,
                dst_gt,
                Resampling::Nearest,
                0.125,
                DataType::F32,
                vec![None],
                Some(0.0),
            )
            .unwrap()
            .with_grid_invariance(false);
            // The pole is at the corner of pixels (153, 233) and (154, 234). Of the regions with
            // their corner on it, the one up and left of it holds the 180° meridian, and reads
            // every column: the others hold a quarter of the longitudes.
            for region in [(0, 0, 304, 448), (104, 184, 100, 100)] {
                let (sx, sy, sw, _) = rw.source_window(region).unwrap();
                assert_eq!((sx, sy, sw), (0, 0, 360), "{north}° N, region {region:?}");
                let (_, _, _, _, _, raw_w, _) = rw.context().source_window(region.0, region.1, region.2, region.3).unwrap();
                assert_eq!(raw_w, 360.0, "{north}° N, region {region:?}");
            }
            for region in [(154, 234, 100, 100), (54, 234, 100, 100), (154, 134, 100, 100), (54, 134, 100, 100)] {
                let (_, sy, sw, _) = rw.source_window(region).unwrap();
                assert!(
                    sy == 0 && (sw < 360 || region == (54, 134, 100, 100)),
                    "{north}° N, region {region:?}: rows from {sy}, {sw} columns"
                );
                if region != (54, 134, 100, 100) {
                    // Nearest pads none: the window is the sampled columns, rounded out.
                    let (_, _, _, _, _, raw_w, _) = rw.context().source_window(region.0, region.1, region.2, region.3).unwrap();
                    assert!(raw_w <= sw as f64 && raw_w > sw as f64 - 2.0, "{north}° N, region {region:?}: {raw_w} of {sw} columns");
                }
            }
            let (_, _, _, _, _, raw_w, _) = rw.context().source_window(54, 134, 100, 100).unwrap();
            assert!((raw_w - 90.0).abs() < 1e-9, "{north}° N, the quarter holding the 180° meridian: {raw_w} columns");
            let (_, sy, _, _) = rw.source_window((0, 0, 100, 100)).unwrap();
            assert!(sy > 10, "{north}° N: a region away from the pole read from row {sy}");
        }
    }

    /// A region of an NSIDC north grid (EPSG:3413, 25 km pixels) in the chunk-dependent sampling
    /// (`grid_invariant: false`), from a longitude and latitude source of 0.01° pixels from 90° N
    /// to 70° N, for regions of 100 x 20 pixels (five pixels between the points sampled along a
    /// long edge) with the pole on or below their bottom edge. When the pole is on that edge
    /// between two sampled points, or 3 pixels below it and 2 along from the nearest of them, no
    /// sampled point reaches the source rows of the region's pixel centres nearest the pole: the
    /// window reaches the source row of the point nearest the pole on the line through its bottom
    /// pixel centres, which is no farther from the pole than those centres. With the pole on a
    /// sampled point, it reaches the pole's row. With the pole 4 pixels below, the sampled points
    /// reach that row, and the window stops there, short of the row of the edge's point nearest
    /// the pole.
    #[test]
    fn a_source_window_reaches_the_pixel_centre_nearest_a_pole_on_or_just_outside_it() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let polar = SpatialRef::from_epsg(3413).unwrap();
        let dst_gt = [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0];
        let rw = RegionWarp::new(
            (36_000, 2_000),
            [-180.0, 0.01, 0.0, 90.0, 0.0, -0.01],
            &geographic,
            &polar,
            dst_gt,
            Resampling::Nearest,
            0.125,
            DataType::F32,
            vec![None],
            Some(0.0),
        )
        .unwrap()
        .with_grid_invariance(false);
        let back = Transformer::new(&polar, &geographic).unwrap();
        // The source row of the point (154, y) of the grid, 154 being the pole's column.
        let row = |y: f64| {
            let (_, lat) = back.transform(-3_850_000.0 + 154.0 * 25_000.0, 5_850_000.0 - y * 25_000.0).unwrap();
            ((90.0 - lat) / 0.01).floor() as usize
        };
        // The pole is at the corner of pixels (153, 233) and (154, 234).
        let (_, sy, _, _) = rw.source_window((102, 214, 100, 20)).unwrap();
        assert!(sy <= row(233.5), "on the edge, between two sampled points: rows from {sy}, the centres' line's is {}", row(233.5));
        let (_, sy, _, _) = rw.source_window((104, 214, 100, 20)).unwrap();
        assert_eq!(sy, 0, "on the edge, on a sampled point");
        let (_, sy, _, _) = rw.source_window((102, 211, 100, 20)).unwrap();
        assert!(sy <= row(230.5), "3 pixels past the edge: rows from {sy}, the centres' line's is {}", row(230.5));
        let (_, sy, _, _) = rw.source_window((102, 210, 100, 20)).unwrap();
        assert!(sy <= row(229.5) && sy > row(230.0), "4 pixels past the edge: rows from {sy}, the centres' line's is {}", row(229.5));
    }

    /// Regions of sheared grids in NSIDC's north CRS (EPSG:3413), with the North Pole beside each
    /// of their four edges. Each grid steps 25 km east from column to column and 25 km south from
    /// row to row, and one of its axes is sheared by 25 km: its rows step east as they step south
    /// (the pole above or below a region of 100 x 20 pixels), or its columns step south as they
    /// step east (the pole left or right of a region of 20 x 100). The pixel centre nearest the
    /// pole is 37.5 km from it, or 39.5 km beside the bottom and right edges, where the point
    /// nearest the pole of the box through the centres lies between two of them. The pole clamped
    /// per axis is 53 km from it, in a source row farther from the pole. From longitude and
    /// latitude sources from 90° N to 70° N, in both samplings, the window reaches the source row
    /// of the nearest centre (0.01° and 0.05° pixels), and by nearest neighbour every pixel of the
    /// region is written (0.05° pixels).
    #[test]
    fn a_source_window_reaches_the_pixel_centre_nearest_a_pole_beside_a_sheared_grid() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let polar = SpatialRef::from_epsg(3413).unwrap();
        let back = Transformer::new(&polar, &geographic).unwrap();
        // A geotransform's steps (its terms 1, 2, 4 and 5): rows sheared east, or columns south.
        let (rows_sheared, columns_sheared) = ([25_000.0, 25_000.0, 0.0, -25_000.0], [25_000.0, 0.0, -25_000.0, -25_000.0]);
        // The edge, the steps, the pole's pixel position, the region, the pixel centre nearest the
        // pole, and the pole clamped per axis.
        for (edge, [g1, g2, g4, g5], (u0, v0), region, nearest, clamped) in [
            ("top", rows_sheared, (49.0, -1.0), (0, 0, 100, 20), (47.5, 0.5), (49.0, 0.5)),
            ("left", columns_sheared, (-1.0, 49.0), (0, 0, 20, 100), (0.5, 47.5), (0.5, 49.0)),
            ("bottom", rows_sheared, (47.5, 21.0), (0, 0, 100, 20), (48.5, 19.5), (47.5, 19.5)),
            ("right", columns_sheared, (21.0, 47.5), (0, 0, 20, 100), (19.5, 48.5), (19.5, 47.5)),
        ] {
            let dst_gt = [-(u0 * g1 + v0 * g2), g1, g2, -(u0 * g4 + v0 * g5), g4, g5];
            // The source row, in pixels of `res` degrees, of the point (u, v) of the grid.
            let row = |(u, v): (f64, f64), res: f64| {
                let (x, y) = (dst_gt[0] + u * g1 + v * g2, dst_gt[3] + u * g4 + v * g5);
                ((90.0 - back.transform(x, y).unwrap().1) / res).floor() as usize
            };
            for (grid_invariant, sampling) in SAMPLINGS {
                for res in [0.01, 0.05] {
                    let near = row(nearest, res);
                    assert!(row(clamped, res) > near, "{edge}, {res}° pixels: the pole clamped per axis lies in row {}", row(clamped, res));
                    let rw = RegionWarp::new(
                        ((360.0 / res).round() as usize, (20.0 / res).round() as usize),
                        [-180.0, res, 0.0, 90.0, 0.0, -res],
                        &geographic,
                        &polar,
                        dst_gt,
                        Resampling::Nearest,
                        0.125,
                        DataType::F32,
                        vec![None],
                        Some(0.0),
                    )
                    .unwrap()
                    .with_grid_invariance(grid_invariant);
                    let (sx, sy, sw, sh) = rw.source_window(region).unwrap();
                    assert!(sy <= near, "{edge}, {sampling}, {res}° pixels: rows from {sy}, the nearest centre's is {near}");
                    if res == 0.05 {
                        // Each source pixel holds its row plus one.
                        let data: Vec<f32> = (0..sw * sh).map(|k| (sy + k / sw + 1) as f32).collect();
                        let (_, written) = rw.warp(region, (sx, sy, sw, sh), &RasterData::F32(data), None, 0.0, false).unwrap();
                        let unwritten = written.iter().filter(|w| !**w).count();
                        assert_eq!(unwritten, 0, "{edge}, {sampling}, {res}° pixels: {unwritten} of the region's 2000 pixels unwritten");
                    }
                }
            }
        }
    }

    /// A region with no column or no row has no pixel centre for its window to reach a pole for.
    /// In NSIDC's north grid (EPSG:3413, 25 km pixels), which has the North Pole as a point, from
    /// a longitude and latitude source of 1° pixels from 90° N to 30° N, such regions through the
    /// pole, beside it and away from it get a source window by every resampling in the
    /// chunk-dependent sampling (`grid_invariant: false`), rather than a panic. In the stable
    /// sampling, which bounds each pixel's own kernel or footprint, they get none, but by `sum`.
    /// The window is the one the points sampled along the region's edges give: the region with no
    /// column along the meridian through the pole (x = 0), from 34 pixels above the pole to 16
    /// below it, holds two longitudes, 135° E above the pole and 45° W below it, and by nearest
    /// neighbour its window holds their source columns, 135 to 315, and no other.
    #[test]
    fn an_empty_region_of_a_grid_holding_a_pole_is_planned_without_a_panic() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let polar = SpatialRef::from_epsg(3413).unwrap();
        let dst_gt = [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0];
        for (grid_invariant, sampling) in SAMPLINGS {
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
                let rw = RegionWarp::new(
                    (360, 60),
                    [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0],
                    &geographic,
                    &polar,
                    dst_gt,
                    m,
                    0.125,
                    DataType::F32,
                    vec![None],
                    Some(0.0),
                )
                .unwrap()
                .with_grid_invariance(grid_invariant);
                // Exercise the internal planner's pole guard even though the public API
                // now short-circuits empty regions before constructing a context.
                let source_window = |(x, y, w, h)| rw.context().source_window(x, y, w, h).map(|(x, y, w, h, ..)| (x, y, w, h));
                // The pole is at the corner of pixels (153, 233) and (154, 234).
                for region in [(154, 200, 0, 50), (100, 234, 50, 0), (154, 234, 0, 0), (0, 0, 0, 448), (0, 0, 304, 0), (10, 10, 0, 10)] {
                    let window = source_window(region);
                    assert_eq!(
                        window.is_some(),
                        !grid_invariant || m == Resampling::Sum,
                        "{sampling}, {m:?}, region {region:?}: {window:?}"
                    );
                }
                if !grid_invariant && m == Resampling::Nearest {
                    assert_eq!(source_window((154, 200, 0, 50)), Some((135, 0, 180, 8)), "{sampling}: along the meridian");
                }
            }
        }
    }

    /// A region of an NSIDC north grid (EPSG:3413, 25 km pixels) in the chunk-dependent sampling
    /// (`grid_invariant: false`), from a longitude and latitude source of 1° pixels from 90° N to
    /// 30° N, with the pole on a corner or on an edge of the region, exactly, a ten-millionth of a
    /// pixel inside it, or a hundred-thousandth of a pixel inside it. A pole less than a millionth
    /// of a pixel inside counts as on the corner or the edge: the window reaches the pole's row,
    /// but not every column (with the pole exactly on them, the columns of the longitudes the
    /// region holds: a quarter of them past the corner, half past the edge). Farther inside, the
    /// window reaches every column.
    #[test]
    fn a_source_window_reads_every_column_only_for_a_pole_inside_its_region() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let polar = SpatialRef::from_epsg(3413).unwrap();
        // The pole lands on (154 + d, 234 + d): the top-left corner of the region (154, 234, 100,
        // 100), whose pixels lie between 45° W and 45° E, and the middle of the top edge of (104,
        // 234, 100, 100), between 135° W and 45° E, for d = 0.
        for (d, inside) in [(0.0, false), (1e-7, false), (1e-5, true)] {
            let dst_gt = [-3_850_000.0 - d * 25_000.0, 25_000.0, 0.0, 5_850_000.0 + d * 25_000.0, 0.0, -25_000.0];
            let rw = RegionWarp::new(
                (360, 60),
                [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0],
                &geographic,
                &polar,
                dst_gt,
                Resampling::Nearest,
                0.125,
                DataType::F32,
                vec![None],
                Some(0.0),
            )
            .unwrap()
            .with_grid_invariance(false);
            for (region, part) in [((154, 234, 100, 100), "corner"), ((104, 234, 100, 100), "edge")] {
                let (sx, sy, sw, _, _, raw_w, _) = rw.context().source_window(region.0, region.1, region.2, region.3).unwrap();
                if inside {
                    assert_eq!((sx, sy, sw, raw_w), (0, 0, 360, 360.0), "{d} px inside the {part}");
                } else {
                    assert!(sy == 0 && sw < 360 && raw_w < 360.0, "{d} px inside the {part}: rows from {sy}, {sw} columns ({raw_w})");
                }
            }
        }
    }

    /// A pole the output has as a line, as an equidistant cylindrical grid (EPSG:4087) has, adds
    /// no column to a window in the chunk-dependent sampling (`grid_invariant: false`): a region
    /// holding a point of it reads the columns of the longitudes it holds, from a longitude and
    /// latitude source of 1° pixels from 0° to 90° E and from 90° N to the equator, not every
    /// column.
    #[test]
    fn a_source_window_reads_no_more_columns_for_a_pole_the_output_has_as_a_line() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let cylindrical = SpatialRef::from_epsg(4087).unwrap();
        // 100 km pixels from 1,000 km west of the prime meridian and 500 km north of the pole's
        // line (10,002 km): the region (0, 0, 40, 20) holds the pole's point at 0° (pixel 10, 5)
        // and the longitudes from 9° W to 27° E.
        let rw = RegionWarp::new(
            (90, 90),
            [0.0, 1.0, 0.0, 90.0, 0.0, -1.0],
            &geographic,
            &cylindrical,
            [-1_000_000.0, 100_000.0, 0.0, 10_500_000.0, 0.0, -100_000.0],
            Resampling::Nearest,
            0.125,
            DataType::F32,
            vec![None],
            Some(0.0),
        )
        .unwrap()
        .with_grid_invariance(false);
        let (sx, sy, sw, _) = rw.source_window((0, 0, 40, 20)).unwrap();
        assert!(sx == 0 && sy == 0 && sw < 40, "columns {sx} to {}, rows from {sy}", sx + sw);
    }

    /// The poles extend the estimated source window only in the chunk-dependent sampling
    /// (`grid_invariant: false`), and not for a `sum`. In the stable sampling, which bounds each
    /// pixel's own kernel or footprint and uses the estimate only to size its memory chunks, and
    /// for a `sum`, which bounds every corner of its footprints in both samplings, the estimate is
    /// bounded as before. NSIDC's north grid (EPSG:3413, 25 km pixels), with the North Pole on
    /// the centre of pixel (154, 234), from a longitude and latitude source of 0.01° pixels from
    /// 90° N to the equator (so that the grid's rows span less than 90% of the source's, which
    /// the estimate would read whole): the whole grid's estimate starts at the pole's row for
    /// nearest neighbour in the chunk-dependent sampling; in the stable sampling, at the source
    /// row the points sampled along the grid's edges reach (56.38° N, row 3362); for a `sum`, in
    /// both samplings, at the rows of the corners nearest the pole, 0.16° from it, less the
    /// estimate's margin of two.
    #[test]
    fn a_window_estimate_reaches_a_pole_only_for_the_chunk_dependent_samplings_kernels_other_than_sum() {
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let polar = SpatialRef::from_epsg(3413).unwrap();
        let dst_gt = [-3_862_500.0, 25_000.0, 0.0, 5_862_500.0, 0.0, -25_000.0];
        let first_row = |resampling: Resampling, grid_invariant: bool| {
            let rw = RegionWarp::new(
                (36_000, 9_000),
                [-180.0, 0.01, 0.0, 90.0, 0.0, -0.01],
                &geographic,
                &polar,
                dst_gt,
                resampling,
                0.125,
                DataType::F32,
                vec![None],
                Some(0.0),
            )
            .unwrap()
            .with_grid_invariance(grid_invariant);
            rw.context().estimate_source_window(0, 0, 304, 448).unwrap().1
        };
        let rows = [
            first_row(Resampling::Nearest, false),
            first_row(Resampling::Nearest, true),
            first_row(Resampling::Sum, false),
            first_row(Resampling::Sum, true),
        ];
        assert_eq!(rows, [0, 3362, 14, 14], "nearest neighbour, chunk-dependent and stable; sum, chunk-dependent and stable");
    }

    /// Worlds in projected CRSs warped into NSIDC's north grid, whose interior holds the North
    /// Pole: in Mercator (EPSG:3857, to 85.05° N and S), which takes the pole beyond its edge,
    /// and in Eckert IV (ESRI:54012), which takes it to a line, its first row. In both samplings
    /// (`SAMPLINGS`), every pixel the source covers is written (for Eckert IV, north of 50° N: by
    /// the 180° meridian, where it splits the world, 52 pixels at the grid's left edge, at 43° N,
    /// are not, whatever the poles); in the chunk-dependent one, the source window of the grid
    /// starts at the source's first row and, for Mercator, is no taller than the rows it reads.
    #[test]
    fn a_projected_source_warped_into_a_polar_grid_is_written_up_to_its_edge() {
        const EDGE: f64 = 20_037_508.342_789_244;
        // Eckert IV's extent: 4 pi R / sqrt(pi (4 + pi)) wide each side of its central meridian
        // and 2 sqrt(pi / (4 + pi)) R high each side of the equator, R = 6,378,137 m.
        let (r, pi) = (6_378_137.0, std::f64::consts::PI);
        let (eck_x, eck_y) = (4.0 * pi * r / (pi * (4.0 + pi)).sqrt(), 2.0 * (pi / (4.0 + pi)).sqrt() * r);
        let worlds = [
            ("Mercator", SpatialRef::from_epsg(3857).unwrap(), (400, 400), [-EDGE, EDGE / 200.0, 0.0, EDGE, 0.0, -EDGE / 200.0]),
            ("Eckert IV", SpatialRef::from_esri(54012).unwrap(), (400, 200), [-eck_x, eck_x / 200.0, 0.0, eck_y, 0.0, -eck_y / 100.0]),
        ];
        let polar = SpatialRef::from_epsg(3413).unwrap();
        let (origin, size) = ((-3_850_000.0, 5_850_000.0), (304, 448));
        let dst_gt = [origin.0, 25_000.0, 0.0, origin.1, 0.0, -25_000.0];
        for (label, srs, (cols, rows), gt) in worlds {
            let src = typed_raster(DataType::F32, cols, rows, gt, 3857, |_, r| (r + 1) as f64);
            let back = Transformer::new(&polar, &srs).unwrap();
            let geographic = Transformer::new(&polar, &SpatialRef::from_epsg(4326).unwrap()).unwrap();
            for (grid_invariant, sampling) in SAMPLINGS {
                let o = WarpOptions {
                    src_srs: Some(srs.clone()),
                    dst_srs: Some(polar.clone()),
                    dst_transform: Some(dst_gt),
                    size: Some(size),
                    resampling: Resampling::Nearest,
                    dst_nodata: Nodata::Values(vec![0.0]),
                    grid_invariant,
                    ..Default::default()
                };
                let out = warp(&[&src], &o).unwrap().raster.data.to_f64_vec();
                let (mut covered, mut unwritten) = (0, 0);
                for (k, v) in out.iter().enumerate() {
                    let (x, y) = (origin.0 + ((k % size.0) as f64 + 0.5) * 25_000.0, origin.1 - ((k / size.0) as f64 + 0.5) * 25_000.0);
                    let north_of_50 = geographic.transform(x, y).is_ok_and(|(_, lat)| lat >= 50.0);
                    if back.transform(x, y).is_ok_and(|(sx, sy)| sx.abs() < gt[0].abs() && sy.abs() < gt[3])
                        && (label == "Mercator" || north_of_50)
                    {
                        covered += 1;
                        unwritten += usize::from(*v == 0.0);
                    }
                }
                assert!(
                    covered > 0 && unwritten == 0,
                    "{sampling}, {label}: {unwritten} of the {covered} pixels the source covers unwritten"
                );
            }
            let rw =
                RegionWarp::new((cols, rows), gt, &srs, &polar, dst_gt, Resampling::Nearest, 0.125, DataType::F32, vec![None], Some(0.0))
                    .unwrap()
                    .with_grid_invariance(false);
            let (_, sy, _, sh, _, _, raw_h) = rw.context().source_window(0, 0, size.0, size.1).unwrap();
            assert_eq!(sy, 0, "chunk-dependent, {label}: the first row of the grid's source window");
            if label == "Mercator" {
                assert!(raw_h <= sh as f64, "chunk-dependent, {label}: the window's bounds are {raw_h} rows tall, it reads {sh}");
            }
        }
    }

    /// Where a change of CRS bends the output's rows across the source's grid, the corners of a
    /// `sum`'s output pixels do not depend on the chunks the output is warped in: in two chunks,
    /// and in chunks of other shapes under smaller memory limits, the output is the same, bit for
    /// bit, with the default error threshold and with one of 4 pixels.
    #[test]
    fn sum_across_a_reprojection_is_the_same_whatever_the_chunks() {
        // Half-degree pixels over 60 degrees of longitude and 40 of latitude, to a polar
        // stereographic grid: along its rows, longitude and latitude vary far from linearly.
        let ds = raster(120, 80, [-120.0, 0.5, 0.0, 70.0, 0.0, -0.5], 4326, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        let polar = SpatialRef::from_epsg(3413).unwrap();
        for error_threshold in [0.125, 4.0] {
            let warped = |memory_limit: f64| {
                let o = WarpOptions {
                    dst_srs: Some(polar.clone()),
                    resolution: Some((40000.0, 40000.0)),
                    resampling: Resampling::Sum,
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![f64::NAN]),
                    memory_limit,
                    error_threshold,
                    ..Default::default()
                };
                warp(&[&ds], &o).unwrap().raster.data.to_f64_vec()
            };
            let whole = warped(64.0 * 1024.0 * 1024.0);
            for memory_limit in [40000.0, 6000.0] {
                let chunked = warped(memory_limit);
                let differ: Vec<f64> =
                    whole.iter().zip(&chunked).filter(|(a, b)| a.to_bits() != b.to_bits()).map(|(a, b)| (a - b).abs()).collect();
                assert!(
                    differ.is_empty(),
                    "error threshold {error_threshold}, {memory_limit} bytes: {} pixels differ, by up to {}",
                    differ.len(),
                    differ.iter().fold(0.0f64, |m, d| m.max(*d))
                );
            }
        }
    }

    #[test]
    fn grid_configuration_warns_and_falls_back_for_unknown_values() {
        for (value, expected, warns) in [("GDAL", false, false), (" gdal ", false, false), ("STABLE", true, false), ("gdl", true, true)] {
            let _ = crate::warnings::take();
            crate::config::push_scope(std::collections::HashMap::from([("TERRIO_WARP_GRID".into(), Some(value.into()))]));
            let actual = grid_invariant_configured();
            let warnings = crate::warnings::take();
            crate::config::pop_scope();
            assert_eq!(actual, expected, "{value}");
            assert_eq!(!warnings.is_empty(), warns, "{value}: {warnings:?}");
            if warns {
                assert!(warnings[0].contains("not GDAL or STABLE"));
            }
        }
    }

    #[test]
    fn kernel_version_configuration_warns_and_falls_back_for_unknown_values() {
        for (value, expected, warns) in [
            (None, KernelVersion::Gdal313, false),
            (Some("3.12"), KernelVersion::Gdal312, false),
            (Some(" 3.13 "), KernelVersion::Gdal313, false),
            (Some("9.99"), KernelVersion::Gdal313, true),
        ] {
            let _ = crate::warnings::take();
            crate::config::push_scope(std::collections::HashMap::from([(GDAL_COMPAT_OPTION.into(), value.map(Into::into))]));
            let actual = KernelVersion::configured();
            let warnings = crate::warnings::take();
            crate::config::pop_scope();
            assert_eq!(actual, expected, "{value:?}");
            assert_eq!(!warnings.is_empty(), warns, "{value:?}: {warnings:?}");
            if warns {
                assert!(warnings[0].contains("GDAL 3.13 behavior is used"), "{warnings:?}");
            }
        }
    }

    /// With stable sampling (`grid_invariant: true`), each method's pixels in about 15 chunks and in
    /// more than 100 are within 1e-7 of those in one chunk, in both kernel versions, with the
    /// coordinates transformed exactly and interpolated.
    ///
    /// One test for each version: together they take more than 30 s on a slow CI runner.
    fn reprojected_samples_are_invariant_to_memory_chunks(version: KernelVersion) {
        let ds = raster(120, 80, [-120.0, 0.5, 0.0, 70.0, 0.0, -0.5], 4326, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        let polar = SpatialRef::from_epsg(3413).unwrap();
        let methods = [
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
        ];
        for error_threshold in [0.0, 0.125] {
            for resampling in methods {
                let warped = |memory_limit: f64| {
                    let options = WarpOptions {
                        dst_srs: Some(polar.clone()),
                        resolution: Some((80000.0, 80000.0)),
                        resampling,
                        output_type: Some(DataType::F64),
                        dst_nodata: Nodata::Values(vec![f64::NAN]),
                        memory_limit,
                        error_threshold,
                        kernel_version: version,
                        grid_invariant: true,
                        ..Default::default()
                    };
                    warp(&[&ds], &options).unwrap().raster.data.to_f64_vec()
                };
                let whole = warped(64.0 * 1024.0 * 1024.0);
                for memory_limit in [20000.0, 3000.0] {
                    let chunked = warped(memory_limit);
                    assert_eq!(whole.len(), chunked.len());
                    for (i, (&a, &b)) in whole.iter().zip(&chunked).enumerate() {
                        assert!(
                            (a.is_nan() && b.is_nan()) || (a - b).abs() < 1e-7,
                            "{version:?} {resampling:?}, et={error_threshold}, memory={memory_limit}, pixel {i}: {a} != {b}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn reprojected_samples_are_invariant_to_memory_chunks_gdal312() {
        reprojected_samples_are_invariant_to_memory_chunks(KernelVersion::Gdal312);
    }

    #[test]
    fn reprojected_samples_are_invariant_to_memory_chunks_gdal313() {
        reprojected_samples_are_invariant_to_memory_chunks(KernelVersion::Gdal313);
    }

    /// Through the RPCs of a source and a DEM, whose long rows of points sample the DEM together,
    /// a `sum` does not depend on the chunks either: in one chunk and in many, with the corners
    /// transformed exactly and interpolated, the output is the same, bit for bit.
    fn sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks(error_thresholds: &[f64]) {
        use super::super::rpc::{RpcOptions, tests};
        let dir = tempfile::tempdir().unwrap();
        let dem = tests::dem(dir.path()).to_str().unwrap().to_string();
        let mut src = raster(100, 100, [0.0, 1.0, 0.0, 100.0, 0.0, -1.0], 4326, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        src.has_nodata = false;
        for &error_threshold in error_thresholds {
            let warped = |memory_limit: f64| {
                let o = WarpOptions {
                    rpc: Some(tests::rpc()),
                    rpc_options: RpcOptions {
                        dem: Some(dem.clone()),
                        height: Some(10.0),
                        height_scale: 10.0,
                        // Beyond the DEM, which the batches of corners reach: else they fail
                        // there, and every corner is transformed exactly.
                        dem_missing_value: Some(0.0),
                        ..Default::default()
                    },
                    resampling: Resampling::Sum,
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![f64::NAN]),
                    memory_limit,
                    error_threshold,
                    ..Default::default()
                };
                warp(&[&src], &o).unwrap().raster.data.to_f64_vec()
            };
            let whole = warped(64.0 * 1024.0 * 1024.0);
            for memory_limit in [40000.0, 6000.0] {
                let differ = whole.iter().zip(&warped(memory_limit)).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
                assert_eq!(differ, 0, "error threshold {error_threshold}, {memory_limit} bytes");
            }
        }
    }

    // Two tests, so that neither is over the 30 s after which `.config/nextest.toml` lists it as slow.
    #[test]
    fn sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks_exact() {
        sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks(&[0.0]);
    }

    #[test]
    fn sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks_interpolated() {
        sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks(&[0.125, 4.0]);
    }

    /// The shares of a `sum` footprint's pixels, computed a few rows at a time, are the same, bit
    /// for bit, whichever rows are computed together: one at a time, or the footprint split in two
    /// anywhere. Footprints on every path: axis-aligned rectangles, pixels turned by a few degrees
    /// inside the window, quadrilaterals within 2 x 2 pixels, and others (turned further, with
    /// their corners moved, or running past the window).
    #[test]
    fn sum_shares_are_the_same_whatever_rows_are_computed_together() {
        // xorshift: a fixed sequence of numbers in [0, 1).
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let (sw, sh) = (24, 20);
        let mut paths = [0; 4];
        for case in 0..800 {
            // A pixel of side `s` turned by `degrees` around `(cx, cy)`, its corners moved by up to
            // half of `moved` along each axis: half of them smaller than 1.5 source pixels.
            let (cx, cy) = (random() * 34.0 - 5.0, random() * 30.0 - 5.0);
            let s = if case % 2 == 0 { 0.2 + random() * 1.3 } else { 0.3 + random() * 12.0 };
            let degrees = match case % 3 {
                0 => 0.0,
                1 => random() * 4.0 - 2.0,
                _ => random() * 360.0,
            };
            let moved = if case % 4 == 3 { random() * 2.0 } else { 0.0 };
            let (sin, cos) = f64::to_radians(degrees).sin_cos();
            let q = [(-0.5, -0.5), (0.5, -0.5), (0.5, 0.5), (-0.5, 0.5)].map(|(u, v)| {
                (cx + s * (u * cos - v * sin) + moved * (random() - 0.5), cy + s * (u * sin + v * cos) + moved * (random() - 0.5))
            });
            let Some(f) = SumFootprint::new(q, sw, sh) else {
                continue;
            };
            paths[match f.shares {
                Shares::Rectangle => 0,
                Shares::Clean(_) => 1,
                Shares::Block(_) => 2,
                Shares::General(_) => 3,
                Shares::Angular(_) => unreachable!("sum footprints keep their quadrilateral geometry"),
            }] += 1;
            let nx = f.cols.1 - f.cols.0;
            let (mut whole, mut part) = (Vec::new(), Vec::new());
            f.shares(f.rows, &mut whole);
            assert_eq!(whole.len(), nx * (f.rows.1 - f.rows.0), "{q:?}");
            let rows = f.rows.0..f.rows.1;
            let together = rows.clone().map(|r| (r, r + 1)).chain(rows.flat_map(|r| [(f.rows.0, r + 1), (r, f.rows.1)]));
            for (r0, r1) in together {
                f.shares((r0, r1), &mut part);
                let want = &whole[(r0 - f.rows.0) * nx..(r1 - f.rows.0) * nx];
                let same = part.len() == want.len() && part.iter().zip(want).all(|(a, b)| a.to_bits() == b.to_bits());
                assert!(same, "{q:?}, rows {r0}..{r1}: {part:?}, not {want:?}");
            }
        }
        assert!(paths.iter().all(|n| *n >= 20), "footprints on each path: {paths:?}");
    }

    /// A `sum` adds the valid source pixels of a footprint row after row, each row from the left,
    /// as before shares were computed a few rows at a time: a 1 x 1 output over 6000 x 200 pixels,
    /// whose shares take two blocks of rows, holds the sum of the pixels in that order, bit for
    /// bit, warped in memory, read whole, and read in strips of two heights. The pixels are
    /// Float64, whose sum rounds, so that added in another order, it differs.
    #[test]
    fn a_sum_adds_a_footprint_row_after_row_whatever_its_blocks_and_strips() {
        let dir = tempfile::tempdir().unwrap();
        let gt = [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0];
        let ds = typed_raster(DataType::F64, 6000, 200, gt, 32610, |c, r| ((c * 7 + r * 13) % 251) as f64 * 0.1 + 0.37);
        let expected = ds.raster.data.to_f64_vec().iter().fold(0.0, |sum, v| sum + v);
        let path = dir.path().join("src.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
        let o = |memory_limit| WarpOptions {
            size: Some((1, 1)),
            resampling: Resampling::Sum,
            output_type: Some(DataType::F64),
            memory_limit,
            ..Default::default()
        };
        let mut got = vec![("in memory".to_string(), warp(&[&ds], &o(64.0 * 1024.0 * 1024.0)).unwrap().raster.data.to_f64_vec()[0])];
        for memory_limit in [64.0 * 1024.0 * 1024.0, 2_000_000.0, 300_000.0] {
            let out = warp_lazy(&mut crate::open_raster_lazy(&path).unwrap(), &o(memory_limit)).unwrap();
            got.push((format!("read within {memory_limit} bytes"), out.raster.data.to_f64_vec()[0]));
        }
        for (how, sum) in got {
            assert_eq!(sum.to_bits(), expected.to_bits(), "{how}: {sum}, not {expected}");
        }
    }

    /// A `sum` chunk whose source window's working memory exceeds the limit (an output of 2 x 2
    /// pixels or fewer, which is not split into smaller chunks) reads and sums its window a strip
    /// of rows at a time, as many rows as fit the limit, and its pixels are the same, bit for bit,
    /// as from the whole window, whatever the strips' height: in the source's CRS and across a
    /// change of CRS, with output pixels turned on the source's grid, for two bands with nodata
    /// pixels and for a source with its own mask; read lazily, and, for north-up outputs, streamed
    /// to a file and through a serialized warped VRT.
    #[test]
    fn a_coarse_sum_reads_its_source_a_strip_at_a_time_with_the_same_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows, gt) = (300, 200, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0]);
        let value = |b: usize, c: usize, r: usize| {
            if (c + 3 * r + b).is_multiple_of(97) { -9999.0 } else { ((c * 7 + r * 13 + b * 5) % 50) as f64 + 0.25 }
        };
        let cfg = RasterConfig {
            cols,
            rows,
            bands: 2,
            x_min: gt[0],
            y_min: gt[3] + gt[5] * rows as f64,
            cell_size: gt[1],
            cell_size_y: Some(-gt[5]),
            nodata: -9999.0,
            data_type: DataType::F32,
            crs: crate::raster::CrsInfo::from_epsg(32610),
            metadata: vec![],
        };
        let data = (0..2).flat_map(|b| (0..rows).flat_map(move |r| (0..cols).map(move |c| value(b, c, r)))).collect();
        let mut ds = RasterDataset::new(Raster::from_data(cfg, data).unwrap(), false);
        ds.has_nodata = true;
        let nodata = dir.path().join("nodata.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&ds, &nodata, &Default::default()).unwrap();
        // The same pixels without a nodata value, every 89th left out by the source's own mask.
        let mut unmasked = ds.clone();
        unmasked.has_nodata = false;
        let mask = (0..cols * rows).map(|i| if i % 89 == 0 { 0 } else { 255 }).collect();
        let masked = dir.path().join("masked.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&unmasked, &masked, &crate::RasterWriteOptions { mask: Some(mask), ..Default::default() }).unwrap();
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        // 2 x 2 output pixels of 2500 m inside the source, turned by 0.2 degrees (less than a source
        // pixel along each side) and by 20 degrees.
        let turned = |degrees: f64| {
            let (s, c) = degrees.to_radians().sin_cos();
            [501000.0, 2500.0 * c, 2500.0 * s, 3999500.0, 2500.0 * s, -2500.0 * c]
        };
        let grids = [
            ("1 x 1", WarpOptions { size: Some((1, 1)), ..Default::default() }),
            ("2 x 2", WarpOptions { size: Some((2, 2)), ..Default::default() }),
            ("2 x 2 turned by 0.2 degrees", WarpOptions { dst_transform: Some(turned(0.2)), size: Some((2, 2)), ..Default::default() }),
            ("2 x 2 turned by 20 degrees", WarpOptions { dst_transform: Some(turned(20.0)), size: Some((2, 2)), ..Default::default() }),
            ("1 x 1 in EPSG:4326", WarpOptions { dst_srs: Some(geographic.clone()), size: Some((1, 1)), ..Default::default() }),
            ("2 x 2 in EPSG:4326", WarpOptions { dst_srs: Some(geographic.clone()), size: Some((2, 2)), ..Default::default() }),
        ];
        let bits = |ds: RasterDataset| ds.raster.data.to_f64_vec().iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        for (path, source) in [(&nodata, "nodata values"), (&masked, "a mask")] {
            for (grid, base) in &grids {
                let o = |memory_limit| WarpOptions {
                    resampling: Resampling::Sum,
                    output_type: Some(DataType::F64),
                    memory_limit,
                    ..base.clone()
                };
                // The output, and the pixels of each window read.
                let warped = |memory_limit| {
                    let mut lazy = crate::open_raster_lazy(path).unwrap();
                    let mut counted = Counted { raster: &mut lazy, reads: Vec::new() };
                    let out = warp_sources(&mut [&mut counted], &o(memory_limit)).unwrap();
                    (bits(out), counted.reads.iter().map(|(_, pixels)| *pixels).collect::<Vec<_>>())
                };
                let (whole, reads) = warped(64.0 * 1024.0 * 1024.0);
                assert_eq!(reads.len(), 1, "{source}, {grid}: the whole window at once");
                if path == &nodata {
                    assert_eq!(bits(warp(&[&ds], &o(64.0 * 1024.0 * 1024.0)).unwrap()), whole, "{grid}: in memory");
                }
                for memory_limit in [100_000.0, 20_000.0, 5_000.0] {
                    let (strips, strip_reads) = warped(memory_limit);
                    // Two bands of 8 bytes in the working type: each strip's pixels within the limit,
                    // and each pixel of the window read once.
                    let fits = strip_reads.iter().all(|pixels| (16 * pixels) as f64 <= memory_limit);
                    assert!(strip_reads.len() > 1 && fits, "{source}, {grid}, {memory_limit} bytes: {strip_reads:?}");
                    assert_eq!(strip_reads.iter().sum::<usize>(), reads[0], "{source}, {grid}, {memory_limit} bytes");
                    assert_eq!(strips, whole, "{source}, {grid}, {memory_limit} bytes");
                    for name in ["streamed.tif", "serialized.vrt"].into_iter().filter(|_| base.dst_transform.is_none()) {
                        let out = dir.path().join(name).to_str().unwrap().to_string();
                        warp_to_path(std::slice::from_ref(path), &o(memory_limit), &out, &Default::default()).unwrap();
                        let read = crate::open_raster_lazy(&out).unwrap().read().unwrap();
                        assert_eq!(bits(read), whole, "{source}, {grid}, {memory_limit} bytes: {name}");
                    }
                }
            }
        }
    }

    /// Larger source/conversion storage must split the output before choosing strips. The
    /// planning-only header avoids allocating the 2600-square input or millions of footprints.
    #[test]
    fn sum_chunk_planning_counts_read_buffers_before_allocating_footprints() {
        let gt = [500000.0, 1.0, 0.0, 4000000.0, 0.0, -1.0];
        for (dtype, source_bytes) in [(DataType::F32, 8), (DataType::F32, 13), (DataType::F64, 12)] {
            let mut header = raster(1, 1, gt, 32610, |_, _| 1.0);
            header.raster.cols = 2600;
            header.raster.rows = 2600;
            let source_type = if source_bytes == 8 { DataType::F64 } else { dtype };
            header.raster.data_type = source_type;
            header.raster.data = RasterData::new_filled(source_type, 0, 0.0);
            header.set_geo_transform(gt);
            header.has_nodata = false;
            let options = WarpOptions { resampling: Resampling::Sum, output_type: Some(dtype), ..Default::default() };
            let plan = Plan::new(&[&header], &options).unwrap();
            let transform = plan.transformer(0).unwrap();
            let (context, chunks, _) = plan.context(0, &transform, &options, Some(source_bytes));
            assert!(chunks.len() > 1, "{dtype:?}, {source_bytes} source bytes: output was not split");
            for chunk in chunks {
                assert!(context.sum_strip_rows(&chunk) == chunk.sh || (chunk.dw <= 2 && chunk.dh <= 2));
            }
        }
    }

    /// Conversion peaks include the original samples and f64 intermediary as well as the
    /// final strip. Keep each read within the limit and retain the same sum for both conversions.
    #[test]
    fn sum_strips_include_source_and_conversion_buffers() {
        let dir = tempfile::tempdir().unwrap();
        for (source_type, working, bytes_per_pixel) in [(DataType::F32, DataType::F64, 12), (DataType::U8, DataType::F32, 13)] {
            let mut ds = raster(32, 32, [500000.0, 1.0, 0.0, 4000000.0, 0.0, -1.0], 32610, |_, _| 1.0);
            ds.has_nodata = false;
            ds.raster.data_type = source_type;
            ds.raster.data = RasterData::new_filled(source_type, 1024, 1.0);
            let path = dir.path().join(format!("{source_type:?}.tif"));
            crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
            let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            let mut counted = Counted { raster: &mut source, reads: Vec::new() };
            let options = WarpOptions {
                size: Some((1, 1)),
                resampling: Resampling::Sum,
                output_type: Some(working),
                memory_limit: 2000.0,
                ..Default::default()
            };
            let result = warp_reader_selected(&mut counted, &options, None, Some(working), false, None, None, None).unwrap();
            assert_eq!(result.raster.data.to_f64_vec(), [1024.0]);
            assert!(counted.reads.len() > 1);
            assert_eq!(counted.reads.iter().map(|(_, pixels)| *pixels).sum::<usize>(), 1024);
            for (_, pixels) in counted.reads {
                assert!(pixels * bytes_per_pixel <= 2000, "{source_type:?} to {working:?}: {pixels} pixels exceed the conversion budget");
            }
        }
    }

    /// A coarse `sum` of a VRT reads it a strip of rows at a time too, and the VRT gives each strip
    /// the rows its whole window holds, sources with fractional and scaled rectangles included
    /// (#702): the pixels are the same, bit for bit, whatever the strips' height, and the same as
    /// the warp of the VRT read whole into memory.
    #[test]
    fn a_coarse_sum_of_a_vrt_with_fractional_rectangles_is_the_same_in_strips() {
        let dir = tempfile::tempdir().unwrap();
        let ds = raster(120, 90, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        let src = dir.path().join("src.tif").to_str().unwrap().to_string();
        crate::write_raster_dataset(&ds, &src, &Default::default()).unwrap();
        // 180 x 150 pixels of 20 m: four sources, each a part of the raster from a fractional
        // offset into a part of the VRT at a fractional offset, by one method: three scaled, and
        // one of the same size.
        let source = |method: &str, [sx, sy, sw, sh]: [f64; 4], [dx, dy, dw, dh]: [f64; 4]| {
            format!(
                "<ComplexSource resampling=\"{method}\"><SourceFilename relativeToVRT=\"0\">{src}</SourceFilename>\
                 <SourceBand>1</SourceBand><SrcRect xOff=\"{sx}\" yOff=\"{sy}\" xSize=\"{sw}\" ySize=\"{sh}\"/>\
                 <DstRect xOff=\"{dx}\" yOff=\"{dy}\" xSize=\"{dw}\" ySize=\"{dh}\"/></ComplexSource>"
            )
        };
        let vrt = format!(
            "<VRTDataset rasterXSize=\"180\" rasterYSize=\"150\"><SRS>EPSG:32610</SRS>\
             <GeoTransform>500000, 20, 0, 4000000, 0, -20</GeoTransform><VRTRasterBand dataType=\"Float32\" band=\"1\">\
             <NoDataValue>-9999</NoDataValue>{}{}{}{}</VRTRasterBand></VRTDataset>",
            source("nearest", [0.5, 0.25, 59.5, 44.75], [0.3, 0.6, 89.4, 74.2]),
            source("bilinear", [60.25, 0.5, 59.5, 89.0], [90.5, 0.25, 89.2, 149.5]),
            source("average", [0.75, 45.5, 59.0, 44.25], [0.0, 75.5, 90.0, 74.25]),
            source("bilinear", [10.5, 50.25, 40.0, 30.0], [100.3, 100.6, 40.0, 30.0]),
        );
        let path = dir.path().join("fractional.vrt").to_str().unwrap().to_string();
        std::fs::write(&path, vrt).unwrap();
        let o = |memory_limit| WarpOptions {
            size: Some((2, 2)),
            resampling: Resampling::Sum,
            output_type: Some(DataType::F64),
            memory_limit,
            ..Default::default()
        };
        let bits = |ds: RasterDataset| ds.raster.data.to_f64_vec().iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        // The output, and the windows read.
        let warped = |memory_limit| {
            let mut lazy = crate::open_raster_lazy(&path).unwrap();
            let mut counted = Counted { raster: &mut lazy, reads: Vec::new() };
            let out = warp_sources(&mut [&mut counted], &o(memory_limit)).unwrap();
            (bits(out), counted.reads.len())
        };
        let (whole, reads) = warped(64.0 * 1024.0 * 1024.0);
        assert_eq!(reads, 1, "the whole window at once");
        let read = crate::open_raster(&path).unwrap();
        assert_eq!(bits(warp(&[&read], &o(64.0 * 1024.0 * 1024.0)).unwrap()), whole, "the VRT read whole");
        for memory_limit in [20_000.0, 3_000.0] {
            let (strips, reads) = warped(memory_limit);
            assert!(reads > 1, "{memory_limit} bytes: {reads} read");
            assert_eq!(strips, whole, "{memory_limit} bytes");
        }
    }

    /// Writes `n` x `m` pixels of `f` to `dir/name`, with overviews at the factors `levels`
    /// resampled by `resampling`, and returns the path.
    fn write_with_overviews(
        dir: &std::path::Path,
        name: &str,
        (n, m): (usize, usize),
        levels: Vec<usize>,
        resampling: &str,
        f: impl Fn(usize, usize) -> f64,
    ) -> String {
        let path = dir.join(name).to_str().unwrap().to_string();
        let ds = raster(n, m, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, f);
        let o = crate::RasterWriteOptions { overviews: levels, overview_resampling: Some(resampling.into()), ..Default::default() };
        crate::write_raster_dataset(&ds, &path, &o).unwrap();
        path
    }

    /// The 2 x 2 output of the raster at `path`, as Float64, the same through every path that reads
    /// the source by window: a lazy warp, a warp of several sources, a streamed warp, and a
    /// serialized warped VRT (written to `dir`), which reads its source at the level it records.
    fn warped_every_way(dir: &std::path::Path, path: &str, resampling: Resampling, overview: OverviewSelection) -> Vec<f64> {
        let o = WarpOptions { size: Some((2, 2)), resampling, overview, output_type: Some(DataType::F64), ..Default::default() };
        let lazy = warp_lazy(&mut crate::open_raster_lazy(path).unwrap(), &o).unwrap().raster.data.to_f64_vec();
        let many = warp_paths(&[path.into(), path.into()], &o).unwrap().raster.data.to_f64_vec();
        assert_eq!(many, lazy, "{path}, {resampling:?}, {overview:?}: several sources");
        for name in ["streamed.tif", "serialized.vrt"] {
            let out = dir.join(name).to_str().unwrap().to_string();
            warp_to_path(&[path.into()], &o, &out, &Default::default()).unwrap();
            let read = crate::open_raster_lazy(&out).unwrap().read().unwrap().raster.data.to_f64_vec();
            assert_eq!(read, lazy, "{path}, {resampling:?}, {overview:?}: {name}");
        }
        lazy
    }

    /// A `sum` that reads an overview counts each of its pixels for the source pixels it stands
    /// for, `(W / w) * (H / h)` for a `w` x `h` overview of a `W` x `H` source, so that it
    /// estimates the source's total: whether the automatic choice gives the overview or a level is
    /// given, in a lazy warp, a warp of several sources, a streamed warp and a serialized warped
    /// VRT. `NONE` sums the full resolution.
    #[test]
    fn a_sum_counts_each_overview_pixel_for_the_source_pixels_it_stands_for() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let ones = write_with_overviews(d, "ones.tif", (4, 4), vec![2], "average", |_, _| 1.0);
        let deep = write_with_overviews(d, "deep.tif", (8, 8), vec![2, 4], "average", |_, _| 1.0);
        // 10 x 10 pixels and an overview of 3 x 3: each overview pixel stands for 10/3 x 10/3.
        let odd = write_with_overviews(d, "odd.tif", (10, 10), vec![4], "average", |_, _| 1.0);
        let ramp = write_with_overviews(d, "ramp.tif", (4, 4), vec![2], "nearest", |c, r| (c + 4 * r) as f64);
        let warped = |path: &str, resampling: Resampling, overview: OverviewSelection| warped_every_way(d, path, resampling, overview);
        let total = |path: &str, overview| warped(path, Resampling::Sum, overview).iter().sum::<f64>();
        assert_eq!(total(&ones, OverviewSelection::Auto), 16.0);
        assert_eq!(total(&ones, OverviewSelection::None), 16.0);
        assert_eq!(total(&ones, OverviewSelection::Level(0)), 16.0);
        assert_eq!(total(&deep, OverviewSelection::AutoOffset(1)), 64.0);
        assert_eq!(total(&deep, OverviewSelection::Level(0)), 64.0);
        assert_eq!(total(&deep, OverviewSelection::Level(1)), 64.0);
        // The ratios are exact: 9 pixels of 100 / 9 source pixels each, not of 3 x 3.
        let odd_total = total(&odd, OverviewSelection::Level(0));
        assert!((odd_total - 100.0).abs() < 1e-12, "{odd_total}");
        // The overview of the ramp holds one source pixel of each 2 x 2 block: the automatic choice
        // sums those four pixels, each counted for its block, and `NONE` the 16 pixels.
        let level = crate::open_raster_lazy(&ramp)
            .unwrap()
            .read_window(crate::Window::full(2, 2), &crate::WindowOptions { overview: Some(0), bands: Vec::new() })
            .unwrap();
        let sampled: f64 = level.raster.data.to_f64_vec().iter().sum();
        assert_eq!(total(&ramp, OverviewSelection::Auto), 4.0 * sampled);
        assert_eq!(warped(&ramp, Resampling::Sum, OverviewSelection::Auto), warped(&ramp, Resampling::Sum, OverviewSelection::Level(0)));
        assert_eq!(total(&ramp, OverviewSelection::None), 120.0);
        assert_ne!(4.0 * sampled, 120.0);
        let average = |overview| warped(&ramp, Resampling::Average, overview);
        assert_eq!(average(OverviewSelection::Auto), average(OverviewSelection::Level(0)));
        assert_ne!(average(OverviewSelection::Auto), average(OverviewSelection::None));
    }

    /// Each axis of an overview has its own ratio, and a `sum` counts each overview pixel for their
    /// product: a 9 x 5 source has an overview of 5 x 3 at 2, whose pixels stand for 9/5 by 5/3
    /// source pixels, 3 in all, where the ratio of one axis squared would give 3.24 or 2.78. The
    /// total is the source's, up to the rounding of the overview's Float32 means, through every
    /// path that reads the source by window, whether a level is given or the automatic choice
    /// gives it.
    #[test]
    fn a_sum_counts_each_axis_of_an_overview_by_its_own_ratio() {
        let dir = tempfile::tempdir().unwrap();
        let f = |c: usize, r: usize| ((c * 3 + r * 7) % 11) as f64 + 0.5;
        let path = write_with_overviews(dir.path(), "oblong.tif", (9, 5), vec![2], "average", f);
        assert_eq!(crate::open_raster_lazy(&path).unwrap().overviews(), [(5, 3)]);
        let exact: f64 = (0..5).flat_map(|r| (0..9).map(move |c| f(c, r))).sum();
        let level = warped_every_way(dir.path(), &path, Resampling::Sum, OverviewSelection::Level(0));
        assert_eq!(warped_every_way(dir.path(), &path, Resampling::Sum, OverviewSelection::Auto), level);
        let total: f64 = level.iter().sum();
        assert!(((total - exact) / exact).abs() < 1e-6, "{total}, not {exact}");
    }

    /// A source that records the level and the number of pixels of each window read from it.
    struct Counted<'a> {
        raster: &'a mut crate::LazyRaster,
        reads: Vec<(Option<usize>, usize)>,
    }

    impl WarpSource for Counted<'_> {
        fn info(&mut self) -> Result<WarpSourceInfo> {
            WarpSource::info(&mut *self.raster)
        }
        fn has_mask(&mut self) -> Result<bool> {
            WarpSource::has_mask(&mut *self.raster)
        }
        fn read_mask(&mut self, window: crate::Window, overview: Option<usize>) -> Result<Option<Vec<u8>>> {
            WarpSource::read_mask(&mut *self.raster, window, overview)
        }
        fn read_window(&mut self, window: crate::Window, options: &crate::WindowOptions) -> Result<RasterDataset> {
            self.reads.push((options.overview, window.width * window.height));
            WarpSource::read_window(&mut *self.raster, window, options)
        }
    }

    /// A coarse `sum` with the automatic choice reads only the overview that choice gives, 64 times
    /// fewer pixels than the full resolution here, and its total is the source's, up to rounding
    /// (under 1e-12 of it), on an output grid whose pixels straddle the overview's.
    #[test]
    fn an_automatic_sum_reads_the_chosen_overview_and_estimates_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let f = |c: usize, r: usize| ((c * 7 + r * 13) % 50) as f64 + 0.25;
        let path = write_with_overviews(dir.path(), "src.tif", (64, 64), vec![2, 4, 8], "average", f);
        let exact: f64 = (0..64).flat_map(|r| (0..64).map(move |c| f(c, r))).sum();
        // 7 x 7 output pixels of 64/7 source pixels: the automatic choice is the overview at 8.
        let run = |overview: OverviewSelection| {
            let mut lazy = crate::open_raster_lazy(&path).unwrap();
            let mut source = Counted { raster: &mut lazy, reads: Vec::new() };
            let o = WarpOptions {
                size: Some((7, 7)),
                resampling: Resampling::Sum,
                overview,
                output_type: Some(DataType::F64),
                ..Default::default()
            };
            let out = warp_sources(&mut [&mut source as &mut dyn WarpSource], &o).unwrap().raster.data.to_f64_vec();
            let levels: std::collections::BTreeSet<Option<usize>> = source.reads.iter().map(|r| r.0).collect();
            (out, levels, source.reads.iter().map(|r| r.1).sum::<usize>())
        };
        let (auto, auto_levels, auto_pixels) = run(OverviewSelection::Auto);
        let (full, full_levels, full_pixels) = run(OverviewSelection::None);
        let (finer, finer_levels, _) = run(OverviewSelection::AutoOffset(1));
        assert_eq!(auto_levels, std::collections::BTreeSet::from([Some(2)]), "the automatic choice reads the overview at 8");
        assert_eq!(finer_levels, std::collections::BTreeSet::from([Some(1)]), "AUTO-1 reads the overview at 4");
        assert_eq!(full_levels, std::collections::BTreeSet::from([None]), "NONE reads the full resolution");
        assert_eq!((auto_pixels, full_pixels), (64, 4096));
        for (name, out) in [("AUTO", &auto), ("AUTO-1", &finer), ("NONE", &full)] {
            let total: f64 = out.iter().sum();
            assert!(((total - exact) / exact).abs() < 1e-12, "{name}: {total}, not {exact}");
        }
        // An estimate: the output pixels are not those of the full resolution.
        assert_ne!(auto, full);
    }

    /// An average overview pixel is the mean of the valid pixels of its block, and a `sum` counts
    /// it for the whole block: a block partly nodata counts as if its nodata pixels held that
    /// mean, and a block wholly nodata stays nodata. `NONE` sums the valid pixels alone.
    #[test]
    fn a_sum_counts_the_overview_pixel_of_a_partly_nodata_block_for_the_whole_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("holes.tif").to_str().unwrap().to_string();
        // 2 x 2 blocks: 2s with one nodata pixel, 1s, nodata, and 3s.
        let mut ds = raster(4, 4, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| match (c / 2, r / 2) {
            (0, 0) if (c, r) == (1, 1) => -9999.0,
            (0, 0) => 2.0,
            (1, 0) => 1.0,
            (0, 1) => -9999.0,
            _ => 3.0,
        });
        ds.has_nodata = true;
        let o = crate::RasterWriteOptions { overviews: vec![2], overview_resampling: Some("average".into()), ..Default::default() };
        crate::write_raster_dataset(&ds, &path, &o).unwrap();
        let warped = |overview| {
            let o = WarpOptions {
                size: Some((2, 2)),
                resampling: Resampling::Sum,
                overview,
                output_type: Some(DataType::F64),
                ..Default::default()
            };
            warp_lazy(&mut crate::open_raster_lazy(&path).unwrap(), &o).unwrap().raster.data.to_f64_vec()
        };
        assert_eq!(warped(OverviewSelection::Auto), [8.0, 4.0, -9999.0, 12.0]);
        assert_eq!(warped(OverviewSelection::Level(0)), [8.0, 4.0, -9999.0, 12.0]);
        assert_eq!(warped(OverviewSelection::None), [6.0, 4.0, -9999.0, 12.0]);
    }

    /// Sources that are themselves an overview, warped from memory, count each pixel for the
    /// source pixels [`WarpOptions::sum_scale`] says it stands for; the other resamplings ignore it,
    /// and a scale that is not a positive number is refused.
    #[test]
    fn a_sum_of_sources_given_a_scale_counts_each_pixel_that_many_times() {
        let ds = raster(4, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, r| (1 + c + 4 * r) as f64);
        let warped = |resampling, sum_scale| {
            let o = WarpOptions { size: Some((2, 2)), resampling, sum_scale, output_type: Some(DataType::F64), ..Default::default() };
            warp(&[&ds], &o).map(|out| out.raster.data.to_f64_vec())
        };
        let once = warped(Resampling::Sum, 1.0).unwrap();
        assert_eq!(once.iter().sum::<f64>(), 136.0);
        assert_eq!(warped(Resampling::Sum, 2.5).unwrap(), once.iter().map(|v| v * 2.5).collect::<Vec<_>>());
        assert_eq!(warped(Resampling::Average, 2.5).unwrap(), warped(Resampling::Average, 1.0).unwrap());
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(matches!(warped(Resampling::Sum, bad), Err(Error::InvalidArgument(_))), "{bad}");
        }
    }

    #[test]
    fn nodata_and_bilinear() {
        let ds = raster(4, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, _| if c == 0 { -9999.0 } else { c as f64 });
        let ds = RasterDataset { has_nodata: true, ..ds };
        let o =
            WarpOptions { extent: Some((0.5, 0.0, 3.5, 4.0)), size: Some((3, 4)), resampling: Resampling::Bilinear, ..Default::default() };
        let out = warp(&[&ds], &o).unwrap();
        let v = out.raster.data.to_f64_vec();
        // Centre x = 1.0 lies between column 0 (nodata) and column 1: only column 1 counts.
        assert_eq!(&v[..3], &[1.0, 1.5, 2.5]);
        assert_eq!(out.nodata(), Some(-9999.0));
        // Centre x = 0.75 lies in column 0, which is nodata: GDAL leaves the pixel nodata rather
        // than renormalising over column 1 (#307), with one band too and whatever
        // UNIFIED_SRC_NODATA says. Values from gdalwarp 3.12.2 and 3.13.1.
        for (resampling, unified) in [(Resampling::Bilinear, None), (Resampling::Bilinear, Some(false)), (Resampling::Cubic, None)] {
            let o = WarpOptions {
                extent: Some((0.25, 0.0, 3.25, 4.0)),
                size: Some((3, 4)),
                resampling,
                unified_src_nodata: unified,
                ..Default::default()
            };
            let v = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            assert_eq!(&v[..3], &[-9999.0, 1.25, 2.25], "{resampling:?}, unified {unified:?}");
        }
    }

    #[test]
    fn utm_to_geographic_grid() {
        let ds = raster(100, 100, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c + r) as f64);
        let o = WarpOptions { dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()), ..Default::default() };
        let out = warp(&[&ds], &o).unwrap();
        let gt = out.geo_transform();
        assert!((gt[0] - -123.0).abs() < 0.01, "{gt:?}");
        assert!(out.raster.cols > 90 && out.raster.cols < 130, "{}", out.raster.cols);
        assert!((gt[1] + gt[5]).abs() < 1e-12, "square pixels");
    }

    #[test]
    fn approx_transformer_matches_exact_within_threshold() {
        let src = SpatialRef::from_epsg(32610).unwrap();
        let dst = SpatialRef::from_epsg(4326).unwrap();
        let mut t = GenImgProj::new([500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], &src, &dst).unwrap();
        t.set_dst_gt([-123.0, 0.0003, 0.0, 36.2, 0.0, -0.0003]);
        let a = Approx { base: &t, max_error: 0.125, check_aliasing: false };
        let n = 1000;
        let mut xs: Vec<f64> = (0..n).map(|i| i as f64 + 0.5).collect();
        let mut ys = vec![10.5; n];
        let mut ok = vec![false; n];
        a.transform(true, &mut xs, &mut ys, &mut ok);
        for i in 0..n {
            let (ex, ey) = t.point(true, i as f64 + 0.5, 10.5).unwrap();
            assert!((xs[i] - ex).abs() + (ys[i] - ey).abs() <= 0.25, "{i}");
        }
    }

    /// The approximate transformer gives each point of a part of a row as it gives it with the
    /// whole row, whatever the part: the interpolation follows the row's ends and the points it is
    /// checked at, which every part transforms. Along a row of a polar stereographic grid, which
    /// bends across a longitude and latitude source, it splits the row many times.
    #[test]
    fn approx_transformer_gives_a_part_of_a_row_as_the_whole_row() {
        let ds = raster(120, 80, [-120.0, 0.5, 0.0, 70.0, 0.0, -0.5], 4326, |_, _| 0.0);
        let (polar, geographic) = (SpatialRef::from_epsg(3413).unwrap(), SpatialRef::from_epsg(4326).unwrap());
        let (gt, ..) = suggested_output(&ds, &polar).unwrap();
        let mut t = GenImgProj::new(ds.geo_transform(), &geographic, &polar).unwrap();
        t.set_dst_gt(gt);
        let n = SUM_CORNER_BATCH + 1;
        let row = || ((0..n).map(|i| i as f64).collect::<Vec<f64>>(), vec![30.0; n], vec![false; n]);
        for max_error in [0.125, 4.0, 0.0] {
            let a = Approx { base: &t, max_error, check_aliasing: false };
            let (mut wx, mut wy, mut wok) = row();
            a.transform(true, &mut wx, &mut wy, &mut wok);
            for need in [0..1, 0..n, 3..40, 100..101, 200..n, n - 2..n, 255..258] {
                let (mut px, mut py, mut pok) = row();
                a.transform_part(true, &mut px, &mut py, &mut pok, need.clone());
                for i in need {
                    let (part, whole) = ((px[i].to_bits(), py[i].to_bits(), pok[i]), (wx[i].to_bits(), wy[i].to_bits(), wok[i]));
                    assert_eq!(part, whole, "threshold {max_error}, point {i}: ({}, {}), not ({}, {})", px[i], py[i], wx[i], wy[i]);
                }
            }
        }
    }

    /// With an RPC source and a DEM, a row of 10 points or more samples the DEM together, which
    /// can move its points: a part of a row is then transformed exactly with its whole row, and
    /// comes out as with the whole row, also where the DEM's ridges make the interpolation split
    /// the row down to a few points.
    #[test]
    fn approx_transformer_transforms_whole_rows_for_an_rpc_source_with_a_dem() {
        use super::super::rpc::{RpcOptions, RpcTransformer, tests};
        let dir = tempfile::tempdir().unwrap();
        let options = RpcOptions {
            dem: Some(tests::dem(dir.path()).to_str().unwrap().into()),
            height: Some(10.0),
            height_scale: 10.0,
            ..Default::default()
        };
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let rpc = std::sync::Arc::new(RpcTransformer::new(&tests::rpc(), &options).unwrap());
        let mut t = GenImgProj::with_georef(&geographic, &geographic, Georef::Rpc(rpc)).unwrap();
        t.set_dst_gt([9.88, 0.0005, 0.0, 45.02, 0.0, -0.0005]);
        assert!(!t.pointwise(true) && t.pointwise(false));
        let n = SUM_CORNER_BATCH + 1;
        let row = || ((0..n).map(|i| i as f64).collect::<Vec<f64>>(), vec![0.0; n], vec![false; n]);
        for max_error in [0.0, 0.125, 4.0] {
            let a = Approx { base: &t, max_error, check_aliasing: false };
            let (mut wx, mut wy, mut wok) = row();
            a.transform(true, &mut wx, &mut wy, &mut wok);
            for need in [3..8, 0..1, 0..n, 3..40, 100..101, 200..n, n - 2..n, 255..258] {
                let (mut px, mut py, mut pok) = row();
                a.transform_part(true, &mut px, &mut py, &mut pok, need.clone());
                for i in need {
                    let (part, whole) = ((px[i].to_bits(), py[i].to_bits(), pok[i]), (wx[i].to_bits(), wy[i].to_bits(), wok[i]));
                    assert_eq!(part, whole, "threshold {max_error}, point {i}: ({}, {}), not ({}, {})", px[i], py[i], wx[i], wy[i]);
                }
            }
        }
    }

    #[test]
    fn rasterizes_pixel_centres() {
        let square = vec![vec![(1.0, 1.0), (3.0, 1.0), (3.0, 3.0), (1.0, 3.0), (1.0, 1.0)]];
        let m = rasterize_polygons(&[square], 4, 4);
        let on: Vec<usize> = m.iter().enumerate().filter(|(_, b)| **b).map(|(i, _)| i).collect();
        assert_eq!(on, vec![5, 6, 9, 10]);
    }

    /// Compare typed output storage with the previous Float64 buffer representation,
    /// retaining the same logical output type, resampling, nodata and chunk planning.
    #[test]
    fn typed_output_keeps_values() {
        let a = raster(60, 40, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c * 7 + r * 3) as f64 + 0.37);
        let b = raster(50, 30, [500600.0, 30.0, 0.0, 3999400.0, 0.0, -30.0], 32610, |c, r| {
            if (c + r) % 5 == 0 { -9999.0 } else { 1000.0 - (c * 3 + r) as f64 * 1.5 }
        });
        for (resampling, out_type) in
            [(Resampling::Bilinear, DataType::I16), (Resampling::Cubic, DataType::U8), (Resampling::Nearest, DataType::F32)]
        {
            for memory_limit in [1e9, 4096.0] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    resampling,
                    output_type: Some(out_type),
                    src_nodata: Nodata::Values(vec![-9999.0]),
                    memory_limit,
                    error_threshold: 0.0,
                    ..Default::default()
                };
                let sources = [&a, &b];
                let actual = warp(&sources, &options).unwrap();
                let plan = Plan::new(&sources, &options).unwrap();
                let reference = warp_data_with_storage(&plan, &sources, &options, None, DataType::F64).unwrap();
                assert_eq!(actual.raster.data_type, out_type);
                assert_eq!(actual.raster.data.data_type(), out_type);
                assert_eq!(reference.raster.data.data_type(), DataType::F64);
                assert_eq!((actual.raster.cols, actual.raster.rows), (reference.raster.cols, reference.raster.rows));
                assert_eq!(actual.geo_transform(), reference.geo_transform());
                assert_eq!(
                    super::super::band_f64(&actual.raster, 0),
                    super::super::band_f64(&reference.raster, 0),
                    "{resampling:?}, memory {memory_limit}"
                );
            }
        }
    }

    #[test]
    fn region_sum_rejects_invalid_pixel_scales() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let gt = [0., 1., 0., 2., 0., -1.];
        let data = RasterData::F64(vec![1.; 4]);
        let region = || RegionWarp::new((2, 2), gt, &srs, &srs, gt, Resampling::Sum, 0., DataType::F64, vec![None], None).unwrap();
        for scale in [0., -1., f64::NAN, f64::INFINITY] {
            let result = region().with_sum_scale(scale).warp((0, 0, 2, 2), (0, 0, 2, 2), &data, None, 0., false);
            assert!(matches!(result, Err(Error::InvalidArgument(_))), "scale {scale}: {result:?}");
        }
        let (actual, _) = region().with_sum_scale(2.).warp((0, 0, 2, 2), (0, 0, 2, 2), &data, None, 0., false).unwrap();
        assert_eq!(actual.to_f64_vec(), vec![2.; 4]);
    }

    /// Several `RegionWarp`s made from one `Arc<RpcTransformer>` share it (one loaded DEM) and warp
    /// exactly as one made from a transformer of its own; a plain `RpcTransformer` is still
    /// accepted, wrapped in an `Arc`.
    #[test]
    fn region_warp_with_rpc_shares_one_transformer() {
        use super::super::rpc::{RpcOptions, RpcTransformer};
        let rpc = test_rpc();
        let ro = RpcOptions { height: Some(800.0), ..Default::default() };
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        // A grid over the RPCs' footprint (9.937..10.060 E, 44.950..45.051 N).
        let dst_gt = [9.94, 0.0002, 0.0, 45.04, 0.0, -0.0002];
        let shared = std::sync::Arc::new(RpcTransformer::new(&rpc, &ro).unwrap());
        // The transformer a warp holds.
        let held = |rw: &RegionWarp| match &rw.t.src_gcp {
            Some(Georef::Rpc(t)) => t.clone(),
            _ => panic!("not an RPC warp"),
        };
        let mk = |rpc: std::sync::Arc<RpcTransformer>| {
            RegionWarp::with_rpc(
                (120, 100),
                rpc,
                &geographic,
                &geographic,
                dst_gt,
                Resampling::Nearest,
                0.0,
                DataType::F64,
                vec![None],
                Some(0.0),
            )
            .unwrap()
        };
        let a = mk(shared.clone());
        let b = mk(shared.clone());
        assert!(
            std::sync::Arc::ptr_eq(&held(&a), &shared) && std::sync::Arc::ptr_eq(&held(&b), &shared),
            "the warps share one transformer"
        );
        let by_value = RegionWarp::with_rpc(
            (120, 100),
            RpcTransformer::new(&rpc, &ro).unwrap(),
            &geographic,
            &geographic,
            dst_gt,
            Resampling::Nearest,
            0.0,
            DataType::F64,
            vec![None],
            Some(0.0),
        )
        .unwrap();
        let region = (0, 0, 60, 40);
        let window = a.source_window(region);
        assert_eq!(window, b.source_window(region));
        assert_eq!(window, by_value.source_window(region));
        let window = window.unwrap();
        assert!(window.2 > 0 && window.3 > 0, "the region is outside the RPCs' footprint: {window:?}");
        let (sx, sy, sw, sh) = window;
        let value = |c: usize, r: usize| ((c + 1000 * r) % 977) as f64 + 1.0;
        let data = RasterData::F64((0..sh).flat_map(|r| (0..sw).map(move |c| value(sx + c, sy + r))).collect());
        let (reference, reference_valid) = a.warp(region, window, &data, None, 0.0, false).unwrap();
        assert!(reference_valid.iter().any(|v| *v), "the region warps no pixels");
        for rw in [&b, &by_value] {
            let (out, valid) = rw.warp(region, window, &data, None, 0.0, false).unwrap();
            assert_eq!(out.to_f64_vec(), reference.to_f64_vec());
            assert_eq!(valid, reference_valid);
        }
    }

    /// An RPC warp of an overview level (`with_src_scale`) transforms the overview's pixels as the
    /// full-resolution pixels they stand for: its source window for a region is the
    /// full-resolution warp's divided by the scale, within the RPCs' curvature over the region, and
    /// its warp matches the full-resolution warp's. Invalid scales are rejected before any output
    /// is allocated.
    #[test]
    fn region_warp_rpc_with_src_scale_warps_an_overview() {
        use super::super::rpc::{RpcOptions, RpcTransformer};
        let rpc = test_rpc();
        let ro = RpcOptions { height: Some(800.0), ..Default::default() };
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        // A grid over the RPCs' footprint (9.937..10.060 E, 44.950..45.051 N).
        let dst_gt = [9.94, 0.0002, 0.0, 45.04, 0.0, -0.0002];
        let mk = |size, scale| {
            RegionWarp::with_rpc(
                size,
                RpcTransformer::new(&rpc, &ro).unwrap(),
                &geographic,
                &geographic,
                dst_gt,
                Resampling::Nearest,
                0.0,
                DataType::F64,
                vec![None],
                Some(0.0),
            )
            .unwrap()
            .with_src_scale(scale)
        };
        let full = mk((120, 100), (1.0, 1.0));
        let over = mk((60, 50), (2.0, 2.0));
        let region = (0, 0, 60, 40);
        let wf = full.source_window(region).unwrap();
        let wo = over.source_window(region).unwrap();
        for (a, b) in [(wf.0, wo.0), (wf.1, wo.1), (wf.2, wo.2), (wf.3, wo.3)] {
            assert!((a as f64 - 2.0 * b as f64).abs() <= 2.0, "window {wf:?} vs {wo:?}");
        }
        // The overview holds the full-resolution pixel of twice its coordinates; a nearest warp of
        // the same region then agrees with the full-resolution warp within 0.5 + 0.25 = 0.75 on this
        // ramp (one column and one row together): the overview pixel covers 2 x 2.
        let value = |c: usize, r: usize| c as f64 * 0.5 + r as f64 * 0.25 + 1.0;
        let data = |w: (usize, usize, usize, usize), scale: usize| {
            RasterData::F64((0..w.3).flat_map(|r| (0..w.2).map(move |c| value((w.0 + c) * scale, (w.1 + r) * scale))).collect())
        };
        let (a, va) = full.warp(region, wf, &data(wf, 1), None, 0.0, false).unwrap();
        let (b, vb) = over.warp(region, wo, &data(wo, 2), None, 0.0, false).unwrap();
        let (av, bv) = (a.to_f64_vec(), b.to_f64_vec());
        let mut both = 0;
        for i in 0..av.len() {
            if va[i] && vb[i] {
                both += 1;
                assert!((av[i] - bv[i]).abs() <= 0.75, "pixel {i}: {} vs {}", av[i], bv[i]);
            }
        }
        assert!(both > av.len() / 2, "{both} of {} pixels warped by both (windows {wf:?} and {wo:?})", av.len());
        // Invalid scales are rejected.
        for scale in [(0.0, 1.0), (1.0, -1.0), (f64::NAN, 1.0), (1.0, f64::INFINITY)] {
            let rw = mk((60, 50), scale);
            assert_eq!(rw.source_window(region), None, "scale {scale:?}");
            let result = rw.warp(region, (0, 0, 1, 1), &RasterData::F64(vec![0.0]), None, 0.0, false);
            assert!(matches!(result, Err(Error::InvalidArgument(_))), "scale {scale:?}: {result:?}");
        }
    }

    /// Re-targeting one `RegionWarp` to another grid (`set_dst_gt`, as
    /// `GDALSetGenImgProjTransformerDstGeoTransform()` re-targets a transformer) gives the same
    /// source windows and warps as a fresh `RegionWarp` for each grid: a reprojected grid, the
    /// source's own grid, one shifted from it by whole pixels (a pixel translation), and
    /// re-targets between a pixel translation and a grid shifted by half a pixel (not one), which
    /// a stale translation flag would warp with nearest neighbour and other source windows.
    #[test]
    fn region_warp_set_dst_gt_warps_as_a_fresh_warp() {
        let (geographic, web) = (SpatialRef::from_epsg(4326).unwrap(), SpatialRef::from_epsg(3857).unwrap());
        let src_gt = [-10.0, 0.01, 0.0, 50.0, 0.0, -0.01];
        let size = (20, 20);
        let value = |c: usize, r: usize| ((c * 3 + r * 17) % 251) as f64 + 0.5;
        let src = raster(size.0, size.1, src_gt, 4326, value);
        let (web_gt, web_w, web_h, _) = suggested_output(&src, &web).unwrap();
        let shifted = [-9.98, 0.01, 0.0, 50.02, 0.0, -0.01];
        let web_shifted = [web_gt[0] + web_gt[1], web_gt[1], 0.0, web_gt[3] + web_gt[5], 0.0, web_gt[5]];
        // Each case re-targets a warp made for another grid (`initial`) to `gt`, and compares with
        // a fresh warp for `gt`.
        let half = [-9.975, 0.01, 0.0, 50.025, 0.0, -0.01];
        let check_with =
            |resampling: Resampling, dst_srs: &SpatialRef, gt: [f64; 6], initial: [f64; 6], regions: &[(usize, usize, usize, usize)]| {
                let warp = |dst_gt: [f64; 6]| {
                    RegionWarp::new(size, src_gt, &geographic, dst_srs, dst_gt, resampling, 0.125, DataType::F64, vec![None], Some(0.0))
                        .unwrap()
                        .with_grid_invariance(false)
                };
                let mut reused = warp(initial);
                reused.set_dst_gt(gt);
                let fresh = warp(gt);
                assert_eq!(reused.translation, fresh.translation, "gt {gt:?}");
                for region in regions {
                    assert_eq!(reused.source_window(*region), fresh.source_window(*region), "region {region:?} gt {gt:?}");
                    let Some((sx, sy, sw, sh)) = reused.source_window(*region) else { continue };
                    if sw == 0 || sh == 0 {
                        continue;
                    }
                    let data = RasterData::F64((0..sh).flat_map(|r| (0..sw).map(move |c| value(sx + c, sy + r))).collect());
                    let (a, va) = reused.warp(*region, (sx, sy, sw, sh), &data, None, 0.0, false).unwrap();
                    let (b, vb) = fresh.warp(*region, (sx, sy, sw, sh), &data, None, 0.0, false).unwrap();
                    assert_eq!(a.to_f64_vec(), b.to_f64_vec(), "region {region:?} gt {gt:?}");
                    assert_eq!(va, vb, "region {region:?} gt {gt:?}");
                }
            };
        let check = |dst_srs: &SpatialRef, gt, initial, regions: &[_]| check_with(Resampling::Nearest, dst_srs, gt, initial, regions);
        check(&geographic, src_gt, shifted, &[(0, 0, 20, 20), (5, 5, 10, 10)]);
        check(&geographic, shifted, src_gt, &[(0, 0, 20, 20), (2, 2, 8, 8)]);
        check(&web, web_gt, web_shifted, &[(0, 0, web_w.min(16), web_h.min(16)), (web_w / 2, web_h / 2, 8, 8)]);
        check_with(Resampling::Bilinear, &geographic, half, shifted, &[(0, 0, 20, 20), (3, 3, 8, 8)]);
        check_with(Resampling::Bilinear, &geographic, shifted, half, &[(0, 0, 20, 20), (3, 3, 8, 8)]);
    }

    /// A destination grid rotated from an unrotated source is not a pixel translation, even with
    /// the source's pixel sizes and a whole-pixel origin, as in GDAL 3.12's
    /// `GDALTransformIsTranslationOnPixelBoundaries()`.
    #[test]
    fn rotated_destination_is_not_a_pixel_translation() {
        let src = [100.0, 1.0, 0.0, 200.0, 0.0, -1.0];
        assert!(is_pixel_translation(&src, &[103.0, 1.0, 0.0, 198.0, 0.0, -1.0]));
        assert!(!is_pixel_translation(&src, &[103.0, 1.0, 0.25, 198.0, 0.0, -1.0]));
        assert!(!is_pixel_translation(&src, &[103.0, 1.0, 0.0, 198.0, 0.25, -1.0]));
    }

    /// `source_window` records what it computed and `warp` reuses it for the same region under the
    /// same destination grid instead of transforming the region's pixels again, while still
    /// rejecting a window that does not match — also when another region's window was cached last
    /// (the cache holds one region, so the earlier region's warp recomputes and validates).
    #[test]
    fn region_warp_reuses_and_still_validates_the_cached_source_window() {
        let srs = SpatialRef::from_epsg(4326).unwrap();
        let gt = [-10.0, 0.01, 0.0, 50.0, 0.0, -0.01];
        let mk =
            || RegionWarp::new((40, 30), gt, &srs, &srs, gt, Resampling::Bilinear, 0.125, DataType::F64, vec![None], Some(0.0)).unwrap();
        let rw = mk();
        let r1 = (0, 0, 10, 10);
        WINDOW_COMPUTATIONS.with(|n| n.set(0));
        let w1 = rw.source_window(r1).unwrap();
        assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 1, "the first call computes the window");
        // A cache hit (same region asked again) does not recompute it.
        let w1_again = rw.source_window(r1).unwrap();
        assert_eq!(w1_again, w1);
        assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 1, "the cached window was not recomputed");
        // Another region cached last: the first region's warp recomputes and still validates.
        let r2 = (5, 5, 10, 10);
        let _w2 = rw.source_window(r2).unwrap();
        assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 2);
        let value = |c: usize, r: usize| (c * 3 + r * 17) as f64 + 0.5;
        let data = |w: (usize, usize, usize, usize)| {
            RasterData::F64((0..w.3).flat_map(|r| (0..w.2).map(move |c| value(w.0 + c, w.1 + r))).collect())
        };
        let (a, va) = rw.warp(r1, w1, &data(w1), None, 0.0, false).unwrap();
        // The cache held the other region, so this warp recomputed (and re-cached) r1's window.
        assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 3);
        // A cache hit (same region asked again) gives the same warp as a fresh one.
        let (c, vc) = rw.warp(r1, w1_again, &data(w1_again), None, 0.0, false).unwrap();
        assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 3, "warp reuses the cached window");
        let fresh = mk();
        let (b, vb) = fresh.warp(r1, w1, &data(w1), None, 0.0, false).unwrap();
        assert_eq!(a.to_f64_vec(), b.to_f64_vec());
        assert_eq!(va, vb);
        assert_eq!(c.to_f64_vec(), b.to_f64_vec());
        assert_eq!(vc, vb);
        // A window that does not match the region's is still rejected.
        let wrong = (w1.0, w1.1, w1.2 + 1, w1.3);
        assert!(rw.warp(r1, wrong, &data(wrong), None, 0.0, false).is_err());
        // Every window-affecting builder and set_dst_gt drop the cache, so the next call recomputes.
        let builders: Vec<Box<dyn Fn(RegionWarp) -> RegionWarp>> = vec![
            Box::new(|rw: RegionWarp| rw.with_kernel_version(KernelVersion::Gdal313)),
            Box::new(|rw: RegionWarp| rw.with_grid_invariance(false)),
            Box::new(|rw: RegionWarp| rw.with_periodic_longitude(false)),
            Box::new(|rw: RegionWarp| rw.with_sum_scale(2.0)),
            Box::new(|rw: RegionWarp| rw.with_src_scale((2.0, 2.0))),
            Box::new(|mut rw: RegionWarp| {
                // A different grid: set_dst_gt drops the cache, so the next call recomputes.
                rw.set_dst_gt([gt[0] + gt[1], gt[1], 0.0, gt[3] + gt[5], 0.0, gt[5]]);
                rw
            }),
        ];
        for b in builders {
            let rw = mk();
            let _ = rw.source_window(r1).unwrap();
            let before = WINDOW_COMPUTATIONS.with(std::cell::Cell::get);
            let rw = b(rw);
            let _ = rw.source_window(r1).unwrap();
            assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), before + 1, "the builder must drop the cached window");
        }
    }

    /// Large regions read the windows that every [`SAMPLED_ROWS`]th row of corners bounds: they hold
    /// the windows bounded pixel by pixel, and the regions warp as the whole grid does, bit for bit.
    ///
    /// One test for each kernel version: together they take more than 30 s on a slow CI runner.
    fn sampled_source_windows_hold_every_pixel_read(kernel_version: KernelVersion, methods: [Resampling; 2]) {
        let value = |c: usize, r: usize| ((c * 7 + r * 13) % 251) as f64 + 0.25;
        let th = 20f64.to_radians();
        let rotated = [968_000.0, 60.0 * th.cos(), 60.0 * th.sin(), 5_008_000.0, 60.0 * th.sin(), -60.0 * th.cos()];
        // (name, source size, geotransform, CRS, destination geotransform, CRS, how many pixels a
        // window inside the source may exceed the exact one by on each side, None for a warp whose
        // regions do not all have a sampled window)
        #[allow(clippy::type_complexity)]
        let cases: [(&str, (usize, usize), [f64; 6], u32, [f64; 6], u32, Option<usize>); 10] = [
            (
                "utm zones",
                (500, 450),
                [500_000.0, 60.0, 0.0, 5_000_000.0, 0.0, -60.0],
                32631,
                [28_000.0, 60.0, 0.0, 5_012_000.0, 0.0, -60.0],
                32632,
                Some(12),
            ),
            (
                "coarser",
                (2400, 2400),
                [499_000.0, 10.0, 0.0, 5_000_000.0, 0.0, -10.0],
                32631,
                [28_000.0, 52.0, 0.0, 5_002_000.0, 0.0, -52.0],
                32632,
                Some(40),
            ),
            (
                "half",
                (1000, 1000),
                [500_000.0, 30.0, 0.0, 5_000_000.0, 0.0, -30.0],
                32631,
                [28_000.0, 59.9, 0.0, 5_002_000.0, 0.0, -59.9],
                32632,
                Some(16),
            ),
            (
                "finer",
                (90, 90),
                [500_000.0, 300.0, 0.0, 5_000_000.0, 0.0, -300.0],
                32631,
                [28_000.0, 60.0, 0.0, 5_002_000.0, 0.0, -60.0],
                32632,
                Some(12),
            ),
            ("rotated", (500, 450), [500_000.0, 60.0, 0.0, 5_000_000.0, 0.0, -60.0], 32632, rotated, 32631, Some(40)),
            (
                "regional degrees",
                (400, 400),
                [2.0, 0.001, 0.0, 45.4, 0.0, -0.001],
                4326,
                [420_000.0, 100.0, 0.0, 5_030_000.0, 0.0, -100.0],
                32631,
                Some(12),
            ),
            (
                "regional degrees from 0 to 360",
                (400, 400),
                [357.8, 0.001, 0.0, 45.4, 0.0, -0.001],
                4326,
                [-246_000.0, 120.0, 0.0, 5_690_000.0, 0.0, -120.0],
                3857,
                Some(12),
            ),
            (
                "world",
                (720, 360),
                [-180.0, 0.5, 0.0, 90.0, 0.0, -0.5],
                4326,
                [-20_000_000.0, 60_000.0, 0.0, 20_000_000.0, 0.0, -60_000.0],
                3857,
                None,
            ),
            (
                "across the edge of a world from 0 to 360",
                (720, 360),
                [0.0, 0.5, 0.0, 90.0, 0.0, -0.5],
                4326,
                [-2_000_000.0, 10_000.0, 0.0, 5_000_000.0, 0.0, -10_000.0],
                3857,
                Some(12),
            ),
            (
                "pole",
                (360, 60),
                [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0],
                4326,
                [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0],
                3413,
                None,
            ),
        ];
        for (name, (sw, sh), src_gt, src, dst_gt, dst, excess) in cases {
            let (width, height) = (260, 280);
            let mut ds = typed_raster(DataType::F64, sw, sh, src_gt, src, value);
            ds.has_nodata = true;
            ds.raster.set(0, sh as isize / 2, sw as isize / 2, -9999.0).unwrap();
            let (src_srs, dst_srs) = (SpatialRef::from_epsg(src).unwrap(), SpatialRef::from_epsg(dst).unwrap());
            for resampling in methods {
                let at = format!("{name} {resampling:?} {kernel_version:?}");
                let o = WarpOptions {
                    dst_srs: Some(dst_srs.clone()),
                    dst_transform: Some(dst_gt),
                    size: Some((width, height)),
                    resampling,
                    kernel_version,
                    grid_invariant: true,
                    ..Default::default()
                };
                let whole = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
                let rw = RegionWarp::new(
                    (sw, sh),
                    src_gt,
                    &src_srs,
                    &dst_srs,
                    dst_gt,
                    resampling,
                    0.125,
                    DataType::F64,
                    vec![Some(-9999.0)],
                    Some(-9999.0),
                )
                .unwrap()
                .with_kernel_version(kernel_version)
                .with_grid_invariance(true);
                let (mut sampled, mut warped) = (0, 0);
                for region in [(0, 0, 260, 280), (0, 0, 80, 280), (80, 0, 180, 129), (80, 129, 180, 151), (7, 150, 1, 130)] {
                    let (dx, dy, dw, dh) = region;
                    let ctx = rw.context();
                    let exact = ctx.source_window(dx, dy, dw, dh);
                    if let Some(window) = ctx.sampled_source_window(dx, dy, dw, dh) {
                        sampled += 1;
                        let (x, y, w, h, ..) = exact.unwrap();
                        let (wx, wy, ww, wh, ..) = window;
                        if w > 0 && h > 0 {
                            assert!(
                                wx <= x && wy <= y && wx + ww >= x + w && wy + wh >= y + h,
                                "{at} {region:?}: {window:?} does not hold {exact:?}"
                            );
                            // Regions that leave the source also read along its edge.
                            let most = excess.unwrap_or(0) + 2 * SAMPLED_ROWS;
                            assert!(ww <= w + 2 * most && wh <= h + 2 * most, "{at} {region:?}: {window:?} for {exact:?}");
                        }
                    }
                    let Some(window) = rw.source_window(region).filter(|w| w.2 > 0 && w.3 > 0) else { continue };
                    let (wx, wy, ww, wh) = window;
                    let data = ds.raster.data.to_f64_vec();
                    let data = (wy..wy + wh).flat_map(|r| data[r * sw + wx..r * sw + wx + ww].iter().copied()).collect();
                    let (out, _) = rw.warp(region, window, &RasterData::F64(data), None, -9999.0, false).unwrap();
                    for (i, v) in out.to_f64_vec().into_iter().enumerate() {
                        let full = whole[(dy + i / dw) * width + dx + i % dw];
                        assert_eq!(v.to_bits(), full.to_bits(), "{at} {region:?}: pixel {i}, {v} for {full}");
                        warped += usize::from(v != -9999.0);
                    }
                }
                assert!(warped > 10_000, "{at}: {warped} pixels warped");
                assert!(if excess.is_some() { sampled >= 4 } else { sampled < 5 }, "{at}: {sampled} sampled windows");
            }
        }
    }

    #[test]
    fn sampled_source_windows_hold_every_pixel_read_gdal312() {
        sampled_source_windows_hold_every_pixel_read(KernelVersion::Gdal312, [Resampling::Bilinear, Resampling::Lanczos]);
    }

    #[test]
    fn sampled_source_windows_hold_every_pixel_read_gdal313() {
        sampled_source_windows_hold_every_pixel_read(KernelVersion::Gdal313, [Resampling::Nearest, Resampling::Cubic]);
    }

    /// A pixel's centre can lie inside the source, or far from the line between its corners, when
    /// the corners do not show it: columns of 180° pixels over a polar source read what the
    /// window bounded pixel by pixel holds.
    #[test]
    fn source_windows_of_narrow_regions_hold_every_pixel_read() {
        let (src, dst) = (SpatialRef::from_epsg(3413).unwrap(), SpatialRef::from_epsg(4326).unwrap());
        for west in [-135.0, -100.0] {
            let rw = RegionWarp::new(
                (2000, 2000),
                [-1e6, 1000.0, 0.0, -9e5, 0.0, -1000.0],
                &src,
                &dst,
                [west, 180.0, 0.0, 85.0, 0.0, -15.0 / 400.0],
                Resampling::Nearest,
                0.125,
                DataType::F32,
                vec![None],
                None,
            )
            .unwrap()
            .with_grid_invariance(true);
            let region = (0, 0, 1, 400);
            let window = rw.source_window(region).unwrap();
            assert!(window.2 > 0 && window.3 > 0, "{west}: {window:?}");
            let data = RasterData::F32(vec![1.0; window.2 * window.3]);
            let (out, _) = rw.warp(region, window, &data, None, 0.0, false).unwrap();
            assert!(out.to_f64_vec().iter().sum::<f64>() > 100.0, "{west}: the column crosses the source");
        }
    }

    /// A nodata or masked pixel that only the margin of a sampled window holds changes no value: the region
    /// warps as from its window bounded pixel by pixel.
    #[test]
    fn invalid_pixels_in_the_margin_of_a_sampled_source_window_changes_nothing() {
        let (src, dst) = (SpatialRef::from_epsg(32631).unwrap(), SpatialRef::from_epsg(32632).unwrap());
        let src_gt = [500_000.0, 60.0, 0.0, 5_000_000.0, 0.0, -60.0];
        let dst_gt = [28_000.0, 60.0, 0.0, 5_002_000.0, 0.0, -60.0];
        let region = (100, 100, 150, 150);
        for (resampling, bands, masked) in [
            (Resampling::Bilinear, 1, false),
            (Resampling::Cubic, 1, false),
            (Resampling::Bilinear, 3, false),
            (Resampling::Cubic, 3, false),
            (Resampling::Bilinear, 1, true),
            (Resampling::Cubic, 1, true),
        ] {
            let at = format!("{resampling:?}, {bands} bands, masked {masked}");
            let nodata = vec![(!masked).then_some(0.0); bands];
            // `reproject` warps masked bands with the resolved working type.
            let rw = RegionWarp::new((500, 450), src_gt, &src, &dst, dst_gt, resampling, 0.125, DataType::U8, nodata, Some(2.0))
                .unwrap()
                .with_grid_invariance(true)
                .with_resolved_working_type(masked);
            let sampled = rw.source_window(region).unwrap();
            let full = rw.context().source_window(region.0, region.1, region.2, region.3).unwrap();
            let exact = (full.0, full.1, full.2, full.3);
            assert!(sampled.0 < exact.0, "{sampled:?} has a margin around {exact:?}");
            let warped = |window: (usize, usize, usize, usize), invalid: (usize, usize), always_mask: bool| {
                let (x, y, w, h) = window;
                let value = |b: usize, c: usize, r: usize| {
                    if (c, r) == invalid && !masked { 0 } else { ((c * 7 + r * 3 + b) % 5 + 1) as u8 }
                };
                let data = (0..bands).flat_map(|b| (y..y + h).flat_map(move |r| (x..x + w).map(move |c| value(b, c, r)))).collect();
                let mask: Vec<bool> = (y..y + h).flat_map(|r| (x..x + w).map(move |c| (c, r) != invalid)).collect();
                let mask = (masked && (always_mask || mask.contains(&false))).then_some(mask.as_slice());
                rw.warp(region, window, &RasterData::U8(data), mask, 7.0, false).unwrap().0.to_f64_vec()
            };
            let (margin, inside) = ((exact.0 - 1, exact.1 + 70), (exact.0 + 60, exact.1 + 70));
            let from_sampled = [margin, inside].map(|invalid| warped(sampled, invalid, true));
            *rw.window_cache.lock().unwrap() = Some(WindowCache { region, dst_gt, full, sampled: false });
            let from_exact = [margin, inside].map(|invalid| warped(exact, invalid, true));
            assert_eq!(from_sampled, from_exact, "{at}");
            assert_eq!(warped(exact, margin, false), from_exact[0], "{at}: a mask valid everywhere is no mask");
            assert_ne!(from_exact[0], from_exact[1], "{at}: an invalid pixel that the region reads counts");
        }
    }

    /// A sampled window that missed a source pixel would give wrong values: the warp refuses it.
    #[test]
    fn a_sampled_source_window_that_misses_a_pixel_is_refused() {
        let (src, dst) = (SpatialRef::from_epsg(32631).unwrap(), SpatialRef::from_epsg(32632).unwrap());
        let src_gt = [500_000.0, 60.0, 0.0, 5_000_000.0, 0.0, -60.0];
        let dst_gt = [28_000.0, 60.0, 0.0, 5_002_000.0, 0.0, -60.0];
        let region = (100, 100, 150, 150);
        for resampling in [Resampling::Nearest, Resampling::Bilinear] {
            let rw = RegionWarp::new((500, 450), src_gt, &src, &dst, dst_gt, resampling, 0.125, DataType::F64, vec![None], None)
                .unwrap()
                .with_grid_invariance(true);
            let data = |w: (usize, usize, usize, usize)| RasterData::F64(vec![1.0; w.2 * w.3]);
            let window = rw.source_window(region).unwrap();
            assert!(rw.warp(region, window, &data(window), None, 0.0, false).is_ok());
            let short = (window.0, window.1, window.2 - 20, window.3);
            let cached = |w: &mut Option<WindowCache>| w.as_mut().map(|c| (c.full.2 -= 20, c.sampled)).unwrap().1;
            assert!(cached(&mut rw.window_cache.lock().unwrap()), "the region's window is a sampled one");
            let refused = rw.warp(region, short, &data(short), None, 0.0, false);
            assert!(matches!(refused, Err(Error::Unsupported(_))), "{resampling:?}: {refused:?}");
        }
    }

    /// The same warps' values, pinned: checksums of terrio's results in one chunk and in many
    /// (GDAL's kernels, working type and rounding), so that a change to them is seen even where it
    /// changes the typed and the `f64` storage alike.
    #[test]
    fn typed_output_values_are_pinned() {
        let a = raster(60, 40, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c * 7 + r * 3) as f64 + 0.37);
        let b = raster(50, 30, [500600.0, 30.0, 0.0, 3999400.0, 0.0, -30.0], 32610, |c, r| {
            if (c + r) % 5 == 0 { -9999.0 } else { 1000.0 - (c * 3 + r) as f64 * 1.5 }
        });
        let expected = [
            (Resampling::Bilinear, DataType::I16, 0xde648369ef65765d_u64, 0xf34e7b69ef65765d_u64),
            (Resampling::Cubic, DataType::U8, 0xe5d1a0e9ef65765d, 0xe5d1a0e9ef65765d),
            (Resampling::Nearest, DataType::F32, 0xfcbcca5b6f65765d, 0xfcbcca5b6f65765d),
        ];
        for (resampling, out_type, one_chunk, many_chunks) in expected {
            let o = |memory_limit: f64| WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                resampling,
                output_type: Some(out_type),
                src_nodata: Nodata::Values(vec![-9999.0]),
                memory_limit,
                error_threshold: 0.0,
                // Historical GDAL 3.12 chunk-dependent checksums stay exact in reference mode.
                grid_invariant: false,
                kernel_version: KernelVersion::Gdal312,
                ..Default::default()
            };
            let sum = |d: &RasterDataset| {
                super::super::band_f64(&d.raster, 0)
                    .iter()
                    .fold(0xcbf29ce484222325u64, |h, x| (h ^ x.to_bits()).wrapping_mul(0x100000001b3))
            };
            let one = warp(&[&a, &b], &o(1e9)).unwrap();
            let many = warp(&[&a, &b], &o(4096.0)).unwrap();
            assert_eq!(one.raster.data_type, out_type);
            assert_eq!((sum(&one), sum(&many)), (one_chunk, many_chunks), "{resampling:?}");
        }
    }

    /// GDAL 3.12's kernels move a warped value equal to the output nodata value off it, except
    /// the kernels without any mask, which `PerformWarp()` has for some types and methods and
    /// picks when there is neither a source mask nor an output validity mask.
    #[test]
    fn values_avoid_the_output_nodata_as_gdals_kernels() {
        use DataType::{F32, F64, I32, U8};
        use Resampling::{Average, Cubic, CubicSpline, Lanczos, Nearest};
        // Without an output nodata value there is nothing to avoid.
        assert!(!avoids_nodata(F64, Lanczos, None, 3, 0.0, true));
        // One band, no source mask, an output starting off its nodata value, a mask-free kernel.
        assert!(!avoids_nodata(U8, Nearest, Some(255.0), 1, 0.0, false));
        assert!(!avoids_nodata(F32, Cubic, Some(-1.0), 1, 0.0, false));
        // A source mask; several bands; an output starting at its nodata value.
        assert!(avoids_nodata(U8, Nearest, Some(255.0), 1, 0.0, true));
        assert!(avoids_nodata(U8, Nearest, Some(255.0), 2, 0.0, false));
        assert!(avoids_nodata(U8, Nearest, Some(255.0), 1, 255.0, false));
        // No mask-free kernel for the type or the method.
        assert!(avoids_nodata(F64, Nearest, Some(9999.0), 1, 0.0, false));
        assert!(avoids_nodata(I32, Nearest, Some(-1.0), 1, 0.0, false));
        assert!(avoids_nodata(F32, CubicSpline, Some(-1.0), 1, 0.0, false));
        assert!(avoids_nodata(U8, Lanczos, Some(255.0), 1, 0.0, false));
        assert!(avoids_nodata(U8, Average, Some(255.0), 1, 0.0, false));
    }

    /// A region warped as GDAL 3.12's warped VRT warps it with rasterio's `UNIFIED_SRC_NODATA=YES`:
    /// a band without nodata pixels in the window makes every pixel valid, so another band's
    /// nodata values there are warped and moved off the output nodata value; otherwise a pixel
    /// is valid where any band is. One band without source nodata avoids the output nodata value
    /// when the output starts at it.
    #[test]
    fn region_warp_unifies_validity_and_avoids_the_output_nodata() {
        let srs = SpatialRef::from_epsg(4326).unwrap();
        let gt = [10.0, 0.25, 0.0, 50.0, 0.0, -0.25];
        let (w, h) = (6, 4);
        let n = w * h;
        let region = (0, 0, w, h);
        let window = |rw: &RegionWarp| rw.source_window(region).unwrap();
        let cut = |b: &[f64], (sx, sy, sw, sh): (usize, usize, usize, usize)| -> Vec<f64> {
            (sy..sy + sh).flat_map(|r| (sx..sx + sw).map(move |c| b[r * w + c])).collect()
        };
        let two =
            RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::F64, vec![Some(9999.0); 2], Some(9999.0))
                .unwrap();
        let win = window(&two);
        let run = |b1: &[f64], b2: &[f64]| {
            let data = RasterData::F64([cut(b1, win), cut(b2, win)].concat());
            let (out, written) = two.warp(region, win, &data, None, 9999.0, false).unwrap();
            (out.to_f64_vec(), written)
        };
        let mut b1: Vec<f64> = (0..n).map(|i| i as f64).collect();
        b1[0] = 9999.0;
        b1[1] = 9999.0;
        // Band 2 valid everywhere: band 1's nodata values are warped and stay at the nodata value.
        let (v, written) = run(&b1, &vec![1.0; n]);
        assert_eq!(&v[..3], &[9999.0, 9999.0, 2.0]);
        assert_eq!(&v[n..n + 3], &[1.0, 1.0, 1.0]);
        assert!(written.iter().all(|x| *x));
        // Band 2 nodata at pixels 0 and 5: pixel 0 is invalid (nodata in both bands), pixels 1
        // and 5 are valid (one band each), their nodata values warped and left at it.
        let mut b2 = vec![1.0; n];
        b2[0] = 9999.0;
        b2[5] = 9999.0;
        let (v, written) = run(&b1, &b2);
        assert_eq!(&v[..3], &[9999.0, 9999.0, 2.0]);
        assert_eq!(&v[n..n + 6], &[9999.0, 1.0, 1.0, 1.0, 1.0, 9999.0]);
        assert_eq!(&written[..3], &[false, true, true]);
        // One band without source nodata: 255s become 254s when the output starts at 255.
        let one = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], Some(255.0)).unwrap();
        let win = window(&one);
        let data = RasterData::U8(cut(&(0..n).map(|i| (250 + i % 6) as f64).collect::<Vec<_>>(), win).iter().map(|x| *x as u8).collect());
        let first_row = |init: f64| one.warp(region, win, &data, None, init, false).unwrap().0.to_f64_vec()[..w].to_vec();
        assert_eq!(first_row(255.0), [250.0, 251.0, 252.0, 253.0, 254.0, 254.0]);
        assert_eq!(first_row(0.0), [250.0, 251.0, 252.0, 253.0, 254.0, 255.0]);
    }

    /// `warp()` moves values equal to the output nodata value off it as GDAL's kernels do: one
    /// band without source nodata, its output starting at the nodata value, gets a masked kernel.
    #[test]
    fn warp_avoids_the_output_nodata() {
        let mut ds = raster(4, 3, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c + 4 * r) as f64);
        ds.has_nodata = false;
        let out = warp(&[&ds], &WarpOptions { dst_nodata: Nodata::Values(vec![5.0]), ..Default::default() }).unwrap();
        let v = out.raster.data.to_f64_vec();
        assert_eq!(out.nodata(), Some(5.0));
        assert_eq!(&v[4..7], &[4.0, f64::from(f32::from_bits(5.0f32.to_bits() + 1)), 6.0]);
    }

    /// A 64 x 48 Byte source of `value`s but for a diagonal of 3s (no nodata of its own), the
    /// options warping it to Byte on its own grid, one column wider, with output nodata `value`
    /// and a memory limit that makes several chunks; and the chunks.
    fn nodata_case(value: f64, r: Resampling) -> (RasterDataset, WarpOptions, Vec<Chunk>) {
        let gt = [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0];
        let mut ds = raster(64, 48, gt, 32610, |c, r| if c == r { 3.0 } else { value });
        ds.has_nodata = false;
        // A Byte source, so that GDAL's kernels work in Byte (see `working_type`).
        ds.raster.data = RasterData::from_f64_vec(DataType::U8, ds.raster.data.to_f64_vec());
        ds.raster.data_type = DataType::U8;
        let o = WarpOptions {
            dst_nodata: Nodata::Values(vec![value]),
            output_type: Some(DataType::U8),
            resampling: r,
            dst_transform: Some(gt),
            size: Some((65, 48)),
            memory_limit: 2000.0,
            ..Default::default()
        };
        let p = Plan::new(&[&ds], &o).unwrap();
        let t = p.transformer(0).unwrap();
        let (_, chunks, _) = p.context(0, &t, &o, None);
        assert!(chunks.len() > 1, "{} chunks", chunks.len());
        (ds, o, chunks)
    }

    /// Warped onto values (GDAL without `INIT_DEST`): pixels nothing is warped to keep them; and a
    /// kernel without masks (nearest, Byte) moves warped values off the output nodata only in the
    /// chunks with a nodata value among those they start with, where GDAL makes an output validity
    /// mask. Kernels with masks always do.
    #[test]
    fn warp_onto_keeps_values_and_avoids_the_nodata_per_chunk() {
        let (ds, o, chunks) = nodata_case(255.0, Resampling::Nearest);
        let (w, h) = (65, 48);
        let starting = |nodata_at: Option<usize>| {
            let mut v = vec![7u8; w * h];
            if let Some(i) = nodata_at {
                v[i] = 255;
            }
            RasterData::U8(v)
        };
        let warped = |init: &RasterData, o: &WarpOptions| warp_onto(&[&ds], o, init).unwrap().raster.data.to_f64_vec();
        // No nodata value to start with: nothing moves, and the column outside the source keeps 7.
        let v = warped(&starting(None), &o);
        assert_eq!((v[0], v[1], v[64], v[65]), (3.0, 255.0, 7.0, 255.0));
        assert_eq!(v.iter().filter(|x| **x == 254.0).count(), 0);
        // A nodata value in the last chunk's column outside the source: that chunk's values move.
        let last = chunks.iter().find(|c| c.dx + c.dw == w).unwrap();
        let v = warped(&starting(Some(last.dy * w + w - 1)), &o);
        assert_eq!(v[last.dy * w + w - 1], 255.0);
        for c in &chunks {
            for (row, col) in (c.dy..c.dy + c.dh).flat_map(|r| (c.dx..(c.dx + c.dw).min(64)).map(move |x| (r, x))) {
                let expected = if row == col {
                    3.0
                } else if std::ptr::eq(c, last) {
                    254.0
                } else {
                    255.0
                };
                assert_eq!(v[row * w + col], expected, "row {row} col {col}");
            }
        }
        // Average has no kernel without masks: every chunk's values move.
        let (ds, o, _) = nodata_case(255.0, Resampling::Average);
        let v = warp_onto(&[&ds], &o, &starting(None)).unwrap().raster.data.to_f64_vec();
        assert_eq!((v[1], v[64]), (254.0, 7.0));
        assert_eq!(v.iter().filter(|x| **x == 255.0).count(), 0);
    }

    /// The warning GDAL's warper gives for values moved off the output nodata, in its words, once
    /// per kernel run (a chunk), only while recording.
    #[test]
    fn records_gdals_nodata_warning_once_per_kernel_run() {
        // 77: no other test's nodata value, as the recording is global.
        let (ds, o, chunks) = nodata_case(77.0, Resampling::Average);
        let ours = || take_nodata_warnings().into_iter().filter(|w| w.starts_with("Value 77 ")).collect::<Vec<_>>();
        // A region of a warped VRT is one kernel run: one warning, none when nothing moves.
        let srs = SpatialRef::from_epsg(4326).unwrap();
        let gt = [10.0, 0.25, 0.0, 50.0, 0.0, -0.25];
        let one = RegionWarp::new((6, 4), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], Some(77.0)).unwrap();
        let region = (0, 0, 6, 4);
        let win = one.source_window(region).unwrap();
        let data = RasterData::U8(vec![77; win.2 * win.3]);
        record_nodata_warnings(true);
        warp(&[&ds], &o).unwrap();
        let warnings = ours();
        one.warp(region, win, &data, None, 77.0, false).unwrap();
        one.warp(region, win, &data, None, 77.0, false).unwrap();
        let regions = ours().len();
        one.warp(region, win, &data, None, 0.0, false).unwrap();
        let unmoved = ours().len();
        record_nodata_warnings(false);
        assert_eq!((regions, unmoved), (2, 0));
        assert_eq!(warnings.len(), chunks.len());
        assert_eq!(
            warnings[0],
            "Value 77 in the source dataset has been changed to 76 in the destination dataset to avoid being treated as NoData. \
             To avoid this, select a different NoData value for the destination dataset."
        );
        warp(&[&ds], &o).unwrap();
        assert!(ours().is_empty());
    }

    /// A region warped to another type than its source's rounds and clamps nearest values: the
    /// working type is the output type, so source values do not pass through unconverted.
    #[test]
    fn region_warp_to_another_type_rounds_nearest_values() {
        let srs = SpatialRef::from_epsg(4326).unwrap();
        let gt = [10.0, 0.25, 0.0, 50.0, 0.0, -0.25];
        let warp = RegionWarp::new((2, 2), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], None).unwrap();
        let region = (0, 0, 2, 2);
        let win = warp.source_window(region).unwrap();
        assert_eq!((win.2, win.3), (2, 2));
        let (out, _) = warp.warp(region, win, &RasterData::F32(vec![2.6, 300.0, -1.0, 7.0]), None, 0.0, false).unwrap();
        assert!(matches!(out, RasterData::U8(v) if v == [3, 255, 0, 7]));
    }

    /// A region of 64-bit integers keeps rounding nearest values through `warp_round`, which moves
    /// odd values from 2^52 to the even value above (gdalwarp 3.8.4 warps 2^52 + 1 and 2^52 + 3 to
    /// 2^52 + 2 and 2^52 + 4 too): such values are not stored as they are.
    #[test]
    fn region_warp_rounds_large_64_bit_nearest_values() {
        let srs = SpatialRef::from_epsg(4326).unwrap();
        let gt = [10.0, 0.25, 0.0, 50.0, 0.0, -0.25];
        let warp = RegionWarp::new((2, 2), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::I64, vec![None], None).unwrap();
        let region = (0, 0, 2, 2);
        let win = warp.source_window(region).unwrap();
        let big = 1i64 << 52;
        let (out, _) = warp.warp(region, win, &RasterData::I64(vec![big + 1, big + 3, -5, 7]), None, 0.0, false).unwrap();
        assert!(matches!(out, RasterData::I64(v) if v == [big + 2, big + 4, -5, 7]));
    }

    /// `average`'s running mean taken while visiting the pixels equals, bit for bit,
    /// `area_value`'s over the `(value, weight)` pairs collected from the same pixels, as the
    /// other area methods collect them: invalid pixels left out, pixels of zero weight counted
    /// but not weighted, and no value when no valid pixel has a weight.
    #[test]
    fn average_in_place_equals_area_value_over_the_collected_pairs() {
        let (width, height) = (7, 6);
        let data: Vec<u16> = (0..width * height).map(|i| (i * 7919 % 65_521) as u16).collect();
        let mut valid: Vec<bool> = (0..width * height).map(|i| i % 5 != 2).collect();
        // The window's column 3 (the source's 4), rows 0-2, all invalid: a cell of only invalid
        // pixels.
        for y in 0..3 {
            valid[y * width + 4] = false;
        }
        let bands = [data.as_slice()];
        let masks = [Some(valid)];
        let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width, origin: (0, 0) };
        let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 1, sy: 0, sw: 6, sh: 6, raw_w: 6.0, raw_h: 6.0 };
        let k = Kernel::new(&src, win, 0.3, 0.3, Resampling::Average);
        // Fractional edge weights as `warp_area_row` gives them, a zero-weight last column and row
        // (a pixel corner on a source edge), and a column of zero weight inside.
        let wy = |y: usize| [0.25, 1.0, 1.0, 0.6, 1.0, 0.0][y];
        let wx = |x: usize, w: f64| w * [0.7, 1.0, 0.0, 1.0, 0.35, 0.0][x];
        let cells = [(0..6, 0..6), (1..4, 0..3), (4..5, 3..4), (3..4, 0..3), (2..3, 0..5), (5..6, 0..6), (0..6, 5..6)];
        let mut weighted = Vec::new();
        for (xs, ys) in cells {
            let mut pairs = Vec::new();
            for y in ys.clone() {
                for x in xs.clone() {
                    if k.valid(0, x, y) {
                        pairs.push((k.value(0, x, y), wx(x, wy(y))));
                    }
                }
            }
            let collected = area_value(Resampling::Average, &mut pairs, true);
            let in_place = k.average(0, xs.clone(), ys.clone(), wy, wx);
            assert_eq!(in_place.map(f64::to_bits), collected.map(f64::to_bits), "columns {xs:?}, rows {ys:?}");
            weighted.push(in_place.is_some());
        }
        // The last four: only invalid pixels, then only pixels of zero weight.
        assert_eq!(weighted, [true, true, true, false, false, false, false]);
    }

    /// The general kernel, its column weights computed once (up to 64 columns) or per tap (more),
    /// equals bit for bit `GWKResample()`'s per-tap sum as it was computed before, over valid
    /// pixels only: 41 and 81 columns of a bilinear kernel stretched to the output's width.
    #[test]
    fn general_kernel_weights_wide_and_narrow_footprints_alike() {
        let (width, height) = (200, 9);
        let data: Vec<f32> = (0..width * height).map(|i| (i * 7919 % 1009) as f32 * 0.37).collect();
        let valid: Vec<bool> = (0..width * height).map(|i| i % 7 != 3).collect();
        let bands = [data.as_slice()];
        let masks = [Some(valid.clone())];
        let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width, origin: (0, 0) };
        let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 0, sy: 0, sw: width, sh: height, raw_w: 200.0, raw_h: 9.0 };
        let (sx, sy, yscale): (f64, f64, f64) = (100.3, 4.7, 0.5);
        let per_tap = |xscale: f64| {
            let w = |d: f64, s: f64| Resampling::Bilinear.weight(d * s);
            let (xr, yr) = ((1.0 / xscale).ceil() as i64, (1.0 / yscale).ceil() as i64);
            let (ix, iy) = ((sx - 0.5).floor() as i64, (sy - 0.5).floor() as i64);
            let (dx, dy) = (sx - 0.5 - ix as f64, sy - 0.5 - iy as f64);
            let (mut acc, mut wsum) = (0.0, 0.0);
            for j in -yr..=yr {
                let wy = w(j as f64 - dy, yscale);
                let (mut la, mut lw) = (0.0, 0.0);
                for i in -xr..=xr {
                    let at = (iy + j) as usize * width + (ix + i) as usize;
                    if valid[at] {
                        let wx = w(i as f64 - dx, xscale);
                        la += f64::from(data[at]) * wx;
                        lw += wx;
                    }
                }
                acc += la * wy;
                wsum += lw * wy;
            }
            if (0.99999..=1.00001).contains(&wsum) { acc } else { acc / wsum }
        };
        for (xscale, columns) in [(0.05, 41), (0.025, 81)] {
            let k = Kernel::new(&src, win, xscale, yscale, Resampling::Bilinear);
            assert_eq!(2 * k.reach.0 + 1, columns);
            assert_eq!(k.general(0, sx, sy).map(f64::to_bits), Some(per_tap(xscale).to_bits()), "{columns} columns");
        }
    }

    /// Bilinear downsampling starts at `1 - reach` (matching GDAL 3.12/3.13's `GWKResample()`),
    /// so a non-finite pixel at the zero-weight `-reach` row or column does not poison the output.
    #[test]
    fn bilinear_downsampling_ignores_zero_weight_leading_row_and_column() {
        let (width, height) = (12, 12);
        let mut data = vec![100.0f32; width * height];
        // For sx = sy = 5.5, ix = iy = 5, dx = dy = 0.0. At scale = 0.5 or 0.6, reach = 2,
        // so `-reach` is row/col 3 (weight 0), while `1 - reach` starts at row/col 4.
        for c in 0..width {
            data[3 * width + c] = f32::NAN;
        }
        for r in 0..height {
            data[r * width + 3] = f32::INFINITY;
        }
        let bands = [data.as_slice()];
        let masks = [None];
        let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width, origin: (0, 0) };
        let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 0, sy: 0, sw: width, sh: height, raw_w: width as f64, raw_h: height as f64 };
        for scale in [0.5, 0.6, 0.64] {
            let k = Kernel::new(&src, win, scale, scale, Resampling::Bilinear);
            assert_eq!(k.init, (1 - k.reach.0, 1 - k.reach.1));
            for (sx, sy) in [(5.5, 5.5), (5.8, 5.9), (6.2, 5.7)] {
                let v = k.general(0, sx, sy).unwrap();
                assert!(v.is_finite() && (v - 100.0).abs() < 1e-12, "scale={scale} ({sx},{sy}): {v}");
            }
        }
        let k_lanczos = Kernel::new(&src, win, 0.5, 0.5, Resampling::Lanczos);
        assert_eq!(k_lanczos.init, (-k_lanczos.reach.0, -k_lanczos.reach.1));
        // At 1/161, `ceil(1 / sx) * sx` rounds 1 ULP below 1.0, so `-reach` has nonzero weight
        // `2^-53` at `dx = 0` and is retained in both `Kernel::new` and `tap_box`.
        let sx = 1.0 / 161.0;
        let k_161 = Kernel::new(&src, win, sx, 0.5, Resampling::Bilinear);
        assert_eq!(k_161.reach.0, 161);
        assert_eq!(k_161.init.0, -161);
        assert_eq!(k_161.init.1, 1 - k_161.reach.1);
    }

    /// The unmasked multi-band kernels (bilinear, cubic, cubic spline, Lanczos, both upsampling
    /// and downsampling across narrow and wide footprints) match the per-band masked path when
    /// every source pixel is valid.
    #[test]
    fn unmasked_multiband_kernels_match_per_band_kernels() {
        let _planes = KEEP_PLANES_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let srs = SpatialRef::from_epsg(32611).unwrap();
        let (sw, sh, bands) = (48, 48, 4);
        let src_gt = [380_000.0, 1.0, 0.0, 3_770_000.0, 0.0, -1.0];
        let make_u8 = |w: usize, h: usize| -> RasterData {
            let mut v = Vec::with_capacity(bands * w * h);
            for b in 0..bands {
                for y in 0..h {
                    for x in 0..w {
                        v.push(((x * 7 + y * 13 + b * 41 + (x ^ y) * 3) % 256) as u8);
                    }
                }
            }
            RasterData::U8(v)
        };
        let make_i16 = |w: usize, h: usize| -> RasterData {
            let mut v = Vec::with_capacity(bands * w * h);
            for b in 0..bands {
                for y in 0..h {
                    for x in 0..w {
                        v.push((((x * 37 + y * 53 + b * 101) % 2000) as i16) - 1000);
                    }
                }
            }
            RasterData::I16(v)
        };
        let make_f32 = |w: usize, h: usize| -> RasterData {
            let mut v = Vec::with_capacity(bands * w * h);
            for b in 0..bands {
                for y in 0..h {
                    for x in 0..w {
                        v.push((x as f32 * 0.37 + y as f32 * 0.71 - b as f32 * 11.25).sin() * 100.0);
                    }
                }
            }
            RasterData::F32(v)
        };
        let cases = [
            // 1.56x downsampling (3x3 / 4x4 bilinear), 2x, 4x, >8-tap (10x), and upsampling.
            (31, 31, 1.55),
            (24, 24, 2.0),
            (12, 12, 4.0),
            (5, 5, 9.6),
            (60, 60, 0.8),
        ];
        for method in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
            for (dw, dh, px) in cases {
                let dst_gt = [380_000.3, px, 0.0, 3_770_000.0 - 0.2, 0.0, -px];
                for dt in [DataType::U8, DataType::I16, DataType::F32] {
                    let rw = RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, method, 0.125, dt, vec![None; bands], None).unwrap();
                    let region = (0, 0, dw, dh);
                    let win = rw.source_window(region).unwrap();
                    let data = match dt {
                        DataType::U8 => make_u8(win.2, win.3),
                        DataType::I16 => make_i16(win.2, win.3),
                        DataType::F32 => make_f32(win.2, win.3),
                        _ => unreachable!(),
                    };
                    let all_valid = vec![true; win.2 * win.3];
                    let (unmasked, w_unmasked) = rw.warp(region, win, &data, None, 0.0, false).unwrap();
                    let (masked, w_masked) = rw.warp(region, win, &data, Some(&all_valid), 0.0, false).unwrap();
                    assert_eq!(w_unmasked, w_masked, "{method:?} {dt:?} scale={px}");
                    // Without its validity planes, a window valid everywhere is warped as the
                    // masked kernels warp it.
                    let (kept, _) = keeping_planes(|| rw.warp(region, win, &data, Some(&all_valid), 0.0, false).unwrap());
                    let bits = |v: &RasterData| v.to_f64_vec().into_iter().map(f64::to_bits).collect::<Vec<_>>();
                    assert_eq!(bits(&masked), bits(&kept), "{method:?} {dt:?} scale={px}: planes kept or dropped");
                    let a = unmasked.to_f64_vec();
                    let b = masked.to_f64_vec();
                    assert_eq!(a.len(), b.len());
                    // Compare continuous f64 values first when integer rounding sits on a `.5`
                    // boundary where split-accumulator FP reassociation can flip by 1 ULP.
                    let rw_f64 =
                        RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, method, 0.125, DataType::F64, vec![None; bands], None)
                            .unwrap();
                    let (ref_unmasked, _) = rw_f64.warp(region, win, &data, None, 0.0, false).unwrap();
                    let (ref_masked, _) = rw_f64.warp(region, win, &data, Some(&all_valid), 0.0, false).unwrap();
                    let ra = ref_unmasked.to_f64_vec();
                    let rb = ref_masked.to_f64_vec();
                    for (idx, ((&x, &y), (&fx, &fy))) in a.iter().zip(&b).zip(ra.iter().zip(&rb)).enumerate() {
                        assert!(
                            (fx - fy).abs() <= 1e-11 * fx.abs().max(1.0),
                            "{method:?} {dt:?} scale={px} idx={idx}: f64 unmasked={fx}, masked={fy}"
                        );
                        if dt == DataType::F32 {
                            assert!((x - y).abs() <= 1e-4, "{method:?} {dt:?} scale={px} idx={idx}: unmasked={x}, masked={y}");
                        } else if x != y {
                            let near_half = ((fy + 0.5) - (fy + 0.5).round()).abs() < 1e-11;
                            assert!(
                                near_half && (x - y).abs() == 1.0,
                                "{method:?} {dt:?} scale={px} idx={idx}: unmasked={x}, masked={y}, f64=({fx}, {fy})"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The Lanczos weights of GDAL's optimised kernel are the windowed sinc's, tap after tap: at a
    /// scale of 1 or more as they are, below 1 times GDAL's `pi^4`, which the weight sum divides
    /// out. Offsets across a pixel, taps from -3 on, scales above and below 1.
    #[test]
    fn lanczos_taps_follow_the_windowed_sinc() {
        let pi4 = std::f64::consts::PI.powi(4);
        for k in 0..=20 {
            let delta = k as f64 / 20.0;
            for scale in [1.0, 1.5, 0.75, 0.5, 0.31, 0.125] {
                let factor = if scale < 1.0 { pi4 } else { 1.0 };
                let first = if scale < 1.0 { -(3.0f64 / scale).ceil() as i64 } else { -3 };
                let n = (2 * -first + 2) as usize;
                let mut got = vec![0.0; n];
                LanczosTaps::fill(first, delta, scale, &mut got);
                for (t, w) in got.iter().enumerate() {
                    let d = (first + t as i64) as f64 - delta;
                    let x = if scale < 1.0 { d * scale } else { d };
                    // Below 1, GDAL steps the tap's position by the scale: one meant to be 0
                    // lands a rounding error away, and its weight is that of two such sines.
                    if x.abs() > 3.0 || (scale < 1.0 && x.abs() < 1e-6) {
                        continue;
                    }
                    let want = Resampling::Lanczos.weight(x) * if x == 0.0 { 1.0 } else { factor };
                    assert!(
                        (w - want).abs() <= 1e-9 * factor,
                        "delta {delta}, scale {scale}, tap {}: {w} against {want}",
                        first + t as i64
                    );
                }
            }
        }
    }

    /// A Float32 raster reduced 3 times by Lanczos (30 x 30 to 10 x 10, EPSG:4326 to itself, in
    /// GDAL's chunk-dependent sampling) has GDAL's values bit for bit. Reference: GDAL 3.12.2's
    /// `GDALReprojectImage` (rasterio 1.5.2, one thread, source nodata -9999); its
    /// `GWKResampleOptimizedLanczos()` is 3.13.3's. Each output pixel's centre falls on a source
    /// pixel's, the tap GDAL's stepped positions miss: the windowed sinc's own weights give other
    /// values. Both kernel versions, whose scales agree on this affine grid.
    ///
    /// On row 2 (`j0 = -7`, `dy = 0`, `scale = 1/3`), seven steps of `1/3` leave `x = -1.11e-16`
    /// instead of `0`, so the centre tap divides two `O(1e-16)` rotation residuals by `x^2`. A
    /// 1-ulp difference in `cos(-7*pi/9)` between glibc (`0xbfe8_836f_a2cf_5036`, correctly
    /// rounded) and Apple libm / the MSVC CRT (`0xbfe8_836f_a2cf_5035`, +1 ulp) shifts that tap's
    /// weight and row 2's ten pixels to a second deterministic pattern (`ROW2_COS_PLUS_1ULP`, a
    /// platform-specific regression snapshot rather than an independent macOS/Windows GDAL run);
    /// the other 90 pixels match `GDAL_LANCZOS_10` bit for bit on every platform.
    #[test]
    fn a_lanczos_reduction_matches_gdal_bit_for_bit() {
        #[rustfmt::skip]
        const GDAL_LANCZOS_10: [u32; 100] = [0x41cafbf4, 0x42f5187e, 0x42ecdfa6, 0x42a6ac18, 0x4311a983, 0x42a3d2ef, 0x431cee5b, 0x42c6dbfa, 0x43181bcd, 0x42e3d9d8, 0x42975910, 0x42ed5032, 0x430f6efc, 0x42e2e7d0, 0x42dfa129, 0x42bf0a1a, 0x430880db, 0x42c6fe59, 0x430392ac, 0x42dab66d, 0x42cb9fcf, 0x4300cc8a, 0x42d9542c, 0x42f06578, 0x4306c333, 0x42c7ad96, 0x432264e1, 0x42d9bb6f, 0x43034ce9, 0x42a5e64c, 0x4329e2f9, 0x4246a2da, 0x43313703, 0x42c0fbaf, 0x43022abd, 0x43233f10, 0x42c38c00, 0x4305076b, 0x42407ccb, 0x4346ff2a, 0x426c1cfc, 0x42411434, 0x432faf0a, 0x4223259b, 0x432bdf0e, 0x42b0a93b, 0x42f43c69, 0x431f8229, 0x42927f5c, 0x4360e149, 0x42ab8a0b, 0x4292893a, 0x4348ab98, 0x4296f8d4, 0x431ec617, 0x4207c4cc, 0x4323cc8f, 0x42a17e95, 0x42e5713a, 0x4325546f, 0x42d46680, 0x42e54cdf, 0x43131c4b, 0x42796c47, 0x434176d6, 0x426b7d34, 0x433cd6f9, 0x42d67971, 0x430b0a06, 0x42ac3210, 0x430526ca, 0x430b8227, 0x4289c829, 0x42d0334a, 0x4309d040, 0x426467b6, 0x433b25a4, 0x424a18a7, 0x4331b164, 0x42dc67bc, 0x41d2791c, 0x4332c75a, 0x42b967e2, 0x43006eb1, 0x4321ba28, 0x42c00638, 0x43030fa5, 0x4242b797, 0x4330902a, 0x4245164d, 0x428540be, 0x43275bfc, 0x421b074c, 0x432aedea, 0x42abbb94, 0x42f238f9, 0x431ceace, 0x4293a1e3, 0x434b0a99, 0x4295698c];
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        #[rustfmt::skip]
        const ROW2_COS_PLUS_1ULP: [u32; 10] = [0x43022a9c, 0x42f3e186, 0x42e9c0eb, 0x42d61e79, 0x42fd7323, 0x42dd973b, 0x4305bc9a, 0x4302e489, 0x42de4bdc, 0x42d1bf13];
        let p3 = std::f64::consts::PI / 3.0 * (-7.0 * (1.0 / 3.0));
        let expected = match p3.cos().to_bits() {
            0xbfe8_836f_a2cf_5036 => GDAL_LANCZOS_10,
            #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
            0xbfe8_836f_a2cf_5035 => {
                let mut e = GDAL_LANCZOS_10;
                e[20..30].copy_from_slice(&ROW2_COS_PLUS_1ULP);
                e
            }
            other => panic!("unexpected cos(-7*pi/9) bits: {other:#018x}"),
        };
        let source = raster(30, 30, [2.0, 0.001, 0.0, 45.0, 0.0, -0.001], 4326, |c, r| {
            ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 + c as f64 * 0.13
        });
        for kernel_version in [KernelVersion::Gdal312, KernelVersion::Gdal313] {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                resampling: Resampling::Lanczos,
                size: Some((10, 10)),
                grid_invariant: false,
                kernel_version,
                ..Default::default()
            };
            let out = warp(&[&source], &options).unwrap().raster;
            assert_eq!((out.x_min, out.cols, out.rows), (2.0, 10, 10));
            assert!((out.cell_size_x - 0.003).abs() < 1e-15 && (out.cell_size_y - 0.003).abs() < 1e-15);
            let RasterData::F32(values) = &out.data else { panic!("expected Float32, got {:?}", out.data.data_type()) };
            let bits: Vec<u32> = values.iter().map(|v| v.to_bits()).collect();
            assert_eq!(bits, expected, "{kernel_version:?}");
        }
    }

    /// Stable sampling keeps the windowed sinc's Lanczos weights: the same world field stored from
    /// 0 and from -180 degrees, warped to Web Mercator, gives the same values. With GDAL's weights,
    /// a sample within rounding of a pixel's centre in one layout (an offset of 1 - 3e-14) and on
    /// it in the other weighed its centre tap 1.0059: the sum left the band where it is not
    /// normalised, and 368 of the 7,200 pixels differed by 4e-6.
    #[test]
    fn stable_lanczos_values_do_not_follow_the_storage_of_a_world() {
        let radius = 6378137.0f64;
        let height = radius * 50f64.to_radians().tan().ln();
        let outputs: Vec<Vec<f64>> = [0.0f64, -180.0]
            .iter()
            .map(|&west| {
                let source = typed_raster(DataType::F64, 360, 20, [west, 1.0, 0.0, 10.0, 0.0, -1.0], 4326, |c, _| {
                    match (west as i64 + c as i64).rem_euclid(360) {
                        359 => 2.0,
                        0 => 4.0,
                        _ => 1.0,
                    }
                });
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()),
                    extent: Some((-std::f64::consts::PI * radius, -height, std::f64::consts::PI * radius, height)),
                    size: Some((360, 20)),
                    resampling: Resampling::Lanczos,
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.0]),
                    grid_invariant: true,
                    ..Default::default()
                };
                warp(&[&source], &options).unwrap().raster.data.to_f64_vec()
            })
            .collect();
        assert!(outputs[0].iter().all(|&v| v != -999.0));
        let differ = outputs[0].iter().zip(&outputs[1]).filter(|(a, b)| (*a - *b).abs() > 1e-8).count();
        assert_eq!(differ, 0, "of {} pixels", outputs[0].len());
    }

    /// `warp_row_with`'s lean loop, which samples a point inside its chunk's window on the first
    /// try without the general loop's checks, gives the general loop's values bit for bit: a UTM
    /// source warped to longitudes and latitudes in GDAL's chunk-dependent sampling, in chunks
    /// small enough that many points fall within a pixel of a window's edge (where the general
    /// loop transforms them again exactly), for every point kernel and two output types.
    #[test]
    fn lean_rows_sample_as_the_general_loop() {
        let _rows = GENERAL_ROWS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let source = raster(97, 83, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| {
            ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 + (c as f64 * 0.13).sin()
        });
        let lean_before = LEAN_PIXELS.load(Ordering::Relaxed);
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
            for output_type in [DataType::F32, DataType::U8] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    resampling,
                    output_type: Some(output_type),
                    grid_invariant: false,
                    kernel_version: KernelVersion::Gdal313,
                    memory_limit: 4096.0,
                    ..Default::default()
                };
                let bits = |v: Vec<f64>| v.into_iter().map(f64::to_bits).collect::<Vec<_>>();
                GENERAL_ROWS.store(true, Ordering::Relaxed);
                let general = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
                GENERAL_ROWS.store(false, Ordering::Relaxed);
                let lean = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
                assert_eq!(bits(lean), bits(general), "{resampling:?} {output_type:?}");
            }
        }
        assert!(LEAN_PIXELS.load(Ordering::Relaxed) > lean_before, "the lean loop sampled pixels");
    }

    /// The lean loop samples pixels with kernel scales of their own, those of the stable sampling,
    /// as the general loop does, bit for bit: a UTM source warped to longitudes and latitudes,
    /// whose footprints span about 1.18 source rows (below GDAL 3.12's four-tap threshold of 0.95
    /// in scale), for every point kernel, a Float32 and a UInt16 source and two output types.
    #[test]
    fn lean_rows_sample_pixels_of_their_own_scales_as_the_general_loop() {
        let _rows = GENERAL_ROWS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let rescaled_before = LEAN_RESCALED_PIXELS.load(Ordering::Relaxed);
        for data_type in [DataType::F32, DataType::U16] {
            let source = typed_raster(data_type, 97, 83, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| {
                ((c * 37 + r * 91) % 251) as f64 * 1.25 + 40.0 + (c as f64 * 0.13).sin()
            });
            for resampling in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
                for output_type in [DataType::F32, DataType::U8] {
                    let options = WarpOptions {
                        dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                        resampling,
                        output_type: Some(output_type),
                        grid_invariant: true,
                        kernel_version: KernelVersion::Gdal312,
                        memory_limit: 4096.0,
                        ..Default::default()
                    };
                    let bits = |v: Vec<f64>| v.into_iter().map(f64::to_bits).collect::<Vec<_>>();
                    GENERAL_ROWS.store(true, Ordering::Relaxed);
                    let general = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
                    GENERAL_ROWS.store(false, Ordering::Relaxed);
                    let lean = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
                    assert_eq!(bits(lean), bits(general), "{data_type:?} {resampling:?} {output_type:?}");
                }
            }
        }
        assert!(LEAN_RESCALED_PIXELS.load(Ordering::Relaxed) > rescaled_before, "the lean loop sampled pixels of their own scales");
    }

    /// Nearest samples a region, which records the pixels it writes, in the lean loop: the same
    /// values and written pixels as the general one, over the source's edge and its nodata pixels.
    #[test]
    fn nearest_region_rows_sample_as_the_general_loop() {
        let _rows = GENERAL_ROWS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (src, dst) = (SpatialRef::from_epsg(32630).unwrap(), SpatialRef::from_epsg(32631).unwrap());
        let (src_gt, dst_gt) = ([699_960.0, 10.0, 0.0, 4_800_000.0, 0.0, -10.0], [212_800.0, 10.0, 0.0, 4_803_500.0, 0.0, -10.0]);
        let region = (0, 0, 400, 300);
        for (bands, holes, output_type, grid_invariant) in [1, 2].into_iter().flat_map(|bands| {
            [false, true].into_iter().flat_map(move |holes| {
                [DataType::U16, DataType::F32].into_iter().flat_map(move |t| [true, false].map(|g| (bands, holes, t, g)))
            })
        }) {
            let case = format!("{bands} bands, holes {holes}, {output_type:?}, grid invariant {grid_invariant}");
            let nodata = vec![Some(0.0); bands];
            let rw = RegionWarp::new((300, 250), src_gt, &src, &dst, dst_gt, Resampling::Nearest, 0.125, output_type, nodata, Some(0.0))
                .unwrap()
                .with_grid_invariance(grid_invariant);
            let window = rw.source_window(region).unwrap();
            let n = window.2 * window.3;
            let hole = |i: usize| holes && i % n % window.2 < 90 && !i.is_multiple_of(3);
            let data = RasterData::U16((0..n * bands).map(|i| if hole(i) { 0 } else { (i * 37 % 5003 + 1) as u16 }).collect());
            let run = |general| {
                GENERAL_ROWS.store(general, Ordering::Relaxed);
                let before = LEAN_PIXELS.load(Ordering::Relaxed);
                let (out, written) = rw.warp(region, window, &data, None, 7.0, false).unwrap();
                (out.to_f64_vec(), written, LEAN_PIXELS.load(Ordering::Relaxed) - before)
            };
            let (general, general_written, _) = run(true);
            let (lean, lean_written, pixels) = run(false);
            assert_eq!(lean, general, "{case}");
            assert_eq!(lean_written, general_written, "{case}");
            assert!(lean_written.contains(&true) && lean_written.contains(&false), "{case}: the region crosses the source's edge");
            // Bands with a common mask are moved off the output nodata together, in the general loop.
            if !(holes && bands == 2) {
                assert!(pixels > 10_000, "{case}: {pixels} pixels went through the lean loop");
            }
        }
    }

    /// A chunk whose source window holds no invalid pixel is warped by the unmasked kernels, which
    /// give the masked kernels' values: bit for bit, but for the payload of a NaN. Sources with
    /// nodata declared and none present (also NaN), with holes (so that some chunks are valid
    /// everywhere and others are not), with holes in one of two bands, unified or not, with a
    /// cutline that covers some chunks' windows, and with negative zeros, infinities and NaNs that
    /// are not the nodata value, in Float32 and Float64. Every source is warped with every point
    /// kernel; the cases of GDAL's chunk-dependent and of the grid-invariant sampling, of both
    /// kernel rules, of chunks small enough that many pixels lie near a window's edge and of one
    /// chunk, and of the source's resolution and a coarser and a finer one are spread over them.
    #[test]
    fn windows_without_invalid_pixels_sample_as_masked_ones() {
        let _planes = KEEP_PLANES_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (w, h) = (61, 53);
        let gt = [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0];
        let grid = Grid { width: w, height: h, geo_transform: gt };
        let srs = SpatialRef::from_epsg(32631).unwrap();
        let plain = |c: usize, r: usize| ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 + (c as f64 * 0.13).sin();
        let patch = |c: usize, r: usize, (c0, r0): (usize, usize)| (c0..c0 + 4).contains(&c) && (r0..r0 + 4).contains(&r);
        // Negative zeros, infinities and NaNs, where the nodata value is another one.
        let special = |c: usize, r: usize| {
            if patch(c, r, (40, 3)) {
                -0.0
            } else if patch(c, r, (20, 10)) {
                f64::INFINITY
            } else if patch(c, r, (30, 30)) {
                f64::NEG_INFINITY
            } else if patch(c, r, (10, 40)) {
                f64::NAN
            } else if patch(c, r, (50, 30)) {
                // The smallest negative Float64: its product with a weight under a half is -0.0.
                -5e-324
            } else {
                plain(c, r)
            }
        };
        let f32_of = |f: &dyn Fn(usize, usize) -> f64| raster(w, h, gt, 32631, f);
        let clean = f32_of(&|c, r| if patch(c, r, (40, 3)) { -0.0 } else { plain(c, r) });
        // Holes in the lower left only: the chunks over the top and the right are valid everywhere.
        let holes = f32_of(&|c, r| if c < 25 && r > 30 && (c + r) % 3 == 0 { -9999.0 } else { plain(c, r) });
        let specials = f32_of(&special);
        let nan_absent = f32_of(&plain);
        let nan_holes = f32_of(&|c, r| if c < 25 && r > 30 && (c + r) % 3 == 0 { f64::NAN } else { plain(c, r) });
        let f64_specials = typed_raster(DataType::F64, w, h, gt, 32631, special);
        // Holes in the lower left: in the second band, and in the first where the index is a
        // multiple of 8 (a pixel invalid in every band, which a unified mask rejects).
        let band_pair = |holes: bool| {
            let n = w * h;
            let hole = |i: usize| holes && i % w < 20 && i > n / 2 && i.is_multiple_of(4);
            let mut pixels: Vec<u8> = (0..n).map(|i| if hole(i) && i.is_multiple_of(8) { 0 } else { ((i * 37) % 251 + 1) as u8 }).collect();
            pixels.extend((0..n).map(|i| if hole(i) { 0 } else { ((i * 91) % 251 + 1) as u8 }));
            output_dataset(grid, RasterData::U8(pixels), 2, None, &srs).unwrap()
        };
        let (pair_clean, pair_hole) = (band_pair(false), band_pair(true));
        let cutline = Cutline {
            polygons: vec![vec![vec![
                (500_200.0, 4_648_700.0),
                (501_500.0, 4_648_700.0),
                (501_500.0, 4_649_700.0),
                (500_200.0, 4_649_700.0),
                (500_200.0, 4_648_700.0),
            ]]],
            srs: None,
        };
        let (one, two, nan) = (|| Nodata::Values(vec![-9999.0]), || Nodata::Values(vec![0.0, 0.0]), || Nodata::Values(vec![f64::NAN]));
        let cases: Vec<(&str, Vec<&RasterDataset>, WarpOptions)> = vec![
            ("none present", vec![&clean], WarpOptions { src_nodata: one(), ..Default::default() }),
            ("holes", vec![&holes], WarpOptions { src_nodata: one(), ..Default::default() }),
            ("two bands, none present", vec![&pair_clean], WarpOptions { src_nodata: two(), ..Default::default() }),
            ("two bands, hole in one", vec![&pair_hole], WarpOptions { src_nodata: two(), ..Default::default() }),
            (
                "two bands, unified",
                vec![&pair_hole],
                WarpOptions { src_nodata: two(), unified_src_nodata: Some(true), ..Default::default() },
            ),
            (
                "two bands, not unified",
                vec![&pair_hole],
                WarpOptions { src_nodata: two(), unified_src_nodata: Some(false), ..Default::default() },
            ),
            ("cutline", vec![&clean], WarpOptions { cutline: Some(cutline), ..Default::default() }),
            ("zeros, infinities, NaNs", vec![&specials], WarpOptions { src_nodata: one(), ..Default::default() }),
            ("NaN nodata, none present", vec![&nan_absent], WarpOptions { src_nodata: nan(), ..Default::default() }),
            ("NaN nodata, holes", vec![&nan_holes], WarpOptions { src_nodata: nan(), ..Default::default() }),
            ("Float64", vec![&f64_specials], WarpOptions { src_nodata: one(), ..Default::default() }),
            // The second source is warped over the first one's output.
            ("a source over another", vec![&holes, &clean], WarpOptions { src_nodata: one(), ..Default::default() }),
        ];
        // Sources whose chunks are of both kinds: some warped without validity planes, some with
        // (those over a patch of negative zeros or of denormals keep them).
        let mixed = [
            "none present",
            "zeros, infinities, NaNs",
            "Float64",
            "holes",
            "two bands, hole in one",
            "two bands, unified",
            "two bands, not unified",
            "cutline",
            "NaN nodata, holes",
            "a source over another",
        ];
        // Every kernel is warped in GDAL's chunk-dependent sampling, in small chunks (a grid-invariant one
        // in memory reads the whole source as a window), and in the grid-invariant one; the kernel rule,
        // the output size and the chunk size rotate.
        let samplings = [
            (false, KernelVersion::Gdal312),
            (false, KernelVersion::Gdal313),
            (true, KernelVersion::Gdal312),
            (true, KernelVersion::Gdal313),
        ];
        let sizes = [(None, 4096.0), (Some((25, 22)), 4096.0), (Some((120, 100)), 4096.0), (None, 64.0 * 1024.0 * 1024.0)];
        // NaNs are equal whatever their payload, everything else by bits.
        let bits = |v: Vec<f64>| v.into_iter().map(|x| if x.is_nan() { f64::NAN.to_bits() } else { x.to_bits() }).collect::<Vec<_>>();
        for (i, (name, sources, base)) in cases.iter().enumerate() {
            let (mut without, mut with) = (0, 0);
            for (j, resampling) in
                [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos]
                    .into_iter()
                    .enumerate()
            {
                for turn in [(i + j) % 2, 2 + (i + j) % 2] {
                    let (grid_invariant, kernel_version) = samplings[turn];
                    let (size, memory_limit) = sizes[(i + j) % if turn < 2 { 3 } else { 4 }];
                    let output_type = if *name == "Float64" {
                        [DataType::F64, DataType::F32][(i + j + turn / 2) % 2]
                    } else {
                        [DataType::F32, DataType::U8][(i + j + turn / 2) % 2]
                    };
                    let options = WarpOptions {
                        dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                        resampling,
                        output_type: Some(output_type),
                        grid_invariant,
                        kernel_version,
                        size,
                        memory_limit,
                        ..base.clone()
                    };
                    let masked = keeping_planes(|| warp(sources, &options).unwrap().raster.data.to_f64_vec());
                    let before = CHUNKS_WITHOUT_AND_WITH_PLANES.with(std::cell::Cell::get);
                    let bare = warp(sources, &options).unwrap().raster.data.to_f64_vec();
                    let after = CHUNKS_WITHOUT_AND_WITH_PLANES.with(std::cell::Cell::get);
                    (without, with) = (without + after.0 - before.0, with + after.1 - before.1);
                    let case = format!(
                        "{name} {resampling:?} {output_type:?} {kernel_version:?} grid_invariant={grid_invariant} {size:?} {memory_limit}"
                    );
                    assert_eq!(bits(bare), bits(masked), "{case}");
                }
            }
            assert!(without > 0, "{name}: no chunk was warped without its validity planes");
            assert!(with > 0 || !mixed.contains(name), "{name}: no chunk was warped with its validity planes");
        }
    }

    /// A warp to a much smaller output keeps the validity planes of a source in memory, and those of
    /// a source it reads if it is nearest: looking for an invalid pixel would go through many
    /// source pixels that no kernel reads.
    #[test]
    fn small_outputs_do_not_scan_unread_pixels() {
        let _planes = KEEP_PLANES_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let source = raster(64, 64, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| (c + r) as f64);
        let mut lazy = crate::LazyRaster::from(source.clone());
        // Whether the warp, of one chunk, dropped the planes.
        let mut warp_drops = |in_memory: bool, options: WarpOptions| {
            let options = WarpOptions { src_nodata: Nodata::Values(vec![-9999.0]), ..options };
            let before = CHUNKS_WITHOUT_AND_WITH_PLANES.with(std::cell::Cell::get);
            if in_memory {
                warp(&[&source], &options).unwrap();
            } else {
                warp_lazy_bands_working(&mut lazy, &[1], &options, None, false, None, None).unwrap();
            }
            let after = CHUNKS_WITHOUT_AND_WITH_PLANES.with(std::cell::Cell::get);
            assert_eq!(after.0 - before.0 + after.1 - before.1, 1);
            after.0 > before.0
        };
        for in_memory in [false, true] {
            // A copy of 8 x 8 pixels, from a window of about as many and from one of many more.
            for (source_extra, few_unread) in [(None, true), (Some(20), false)] {
                let copy = WarpOptions {
                    extent: Some((500_840.0, 4_648_920.0, 501_080.0, 4_649_160.0)),
                    size: Some((8, 8)),
                    resampling: Resampling::Bilinear,
                    grid_invariant: false,
                    source_extra,
                    ..Default::default()
                };
                assert_eq!(warp_drops(in_memory, copy), few_unread, "in_memory={in_memory} {source_extra:?}");
            }
        }
        let mut dropped = |in_memory: bool, resampling, size, grid_invariant| {
            let dst_srs = Some(SpatialRef::from_epsg(4326).unwrap());
            warp_drops(in_memory, WarpOptions { dst_srs, resampling, size: Some((size, size)), grid_invariant, ..Default::default() })
        };
        for grid_invariant in [false, true] {
            for in_memory in [false, true] {
                assert!(!dropped(in_memory, Resampling::Nearest, 8, grid_invariant));
                assert!(dropped(in_memory, Resampling::Nearest, 64, grid_invariant));
                assert_eq!(dropped(in_memory, Resampling::Bilinear, 8, grid_invariant), !in_memory);
                assert!(dropped(in_memory, Resampling::Bilinear, 64, grid_invariant));
            }
        }
    }

    /// [`short_edges`] holds only for footprints that [`square_scales_above_half`] passes: random
    /// quadrilaterals with edges up to 2.1 pixels, squares at 1.98 pixels, rotated and far from
    /// the origin, and self-intersecting ones.
    #[test]
    fn short_edges_imply_scales_above_half() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let (mut short, mut long) = (0, 0);
        for i in 0..200_000 {
            let (ox, oy) = (random() * 1e5, random() * 1e5);
            let p: [(f64, f64); 4] = if i % 4 == 0 {
                // A square of side 1.98, rotated: the largest area under the bound.
                let (sin, cos) = (random() * std::f64::consts::TAU).sin_cos();
                let side = 1.98 * (1.0 - 1e-12);
                let at = |u: f64, v: f64| (ox + side * (u * cos - v * sin), oy + side * (u * sin + v * cos));
                [at(0.0, 0.0), at(1.0, 0.0), at(0.0, 1.0), at(1.0, 1.0)]
            } else {
                let mut corner = || (ox + random() * 2.1, oy + random() * 2.1);
                [corner(), corner(), corner(), corner()]
            };
            let top = CornerRow { x: vec![p[0].0, p[1].0], y: vec![p[0].1, p[1].1], ok: vec![true; 2] };
            let bottom = CornerRow { x: vec![p[2].0, p[3].0], y: vec![p[2].1, p[3].1], ok: vec![true; 2] };
            if short_edges(&top, &bottom) {
                short += 1;
                assert!(square_scales_above_half(p), "{p:?}");
            } else {
                long += 1;
            }
        }
        assert!(short > 40_000 && long > 40_000, "{short} short, {long} long");
    }

    /// A grid-invariant row whose pixels all take scales (1, 1), or all take the four-tap kernel,
    /// samples with one kernel at scales (1, 1), giving bit for bit the values of a kernel for
    /// each pixel, for bilinear and cubic under both kernel rules and three output types. The
    /// cases: a UTM source warped to longitudes and latitudes (unit scales in GDAL 3.13.3's rule
    /// everywhere), also exactly, with nodata holes, with an output alpha band and with a partly
    /// transparent source alpha band (sampled with its density); the same at a
    /// resolution whose footprints span 2.4 source pixels; Web Mercator from 50 to 72 degrees
    /// north, whose footprints cross two source pixels inside the grid; a polar grid whose
    /// corner at the pole does not transform; a source in longitudes across the antimeridian;
    /// and GCPs; in chunks small enough that many pixels lie near a window's edge, and in one.
    /// (`guessed_windows_missing_taps_warp_again_from_exact_ones` checks the shared kernel's taps
    /// against guessed windows.)
    #[test]
    fn unit_scale_rows_sample_as_per_pixel_kernels() {
        let utm = raster(97, 83, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| {
            ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 + (c as f64 * 0.13).sin()
        });
        let holes = raster(97, 83, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| {
            if (c * 5 + r * 3) % 7 == 0 { -9999.0 } else { ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 }
        });
        let grey_alpha = {
            let n = 97 * 83;
            let mut pixels: Vec<u8> = (0..n).map(|i| ((i * 37) % 251) as u8).collect();
            pixels.extend((0..n).map(|i| {
                if i % 11 == 0 {
                    0
                } else if i % 5 == 0 {
                    128
                } else {
                    255
                }
            }));
            let grid = Grid { width: 97, height: 83, geo_transform: [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0] };
            let mut ds = output_dataset(grid, RasterData::U8(pixels), 2, None, &SpatialRef::from_epsg(32631).unwrap()).unwrap();
            ds.band_metadata =
                ["Gray", "Alpha"].iter().map(|c| crate::BandMetadata { color_interp: Some((*c).into()), ..Default::default() }).collect();
            ds
        };
        // 6.43 to 11.0 million metres north: latitudes 50 to 72, where the scale doubles.
        let mercator = raster(90, 120, [0.0, 20_000.0, 0.0, 11_000_000.0, 0.0, -38_000.0], 3857, |c, r| {
            ((c * 53 + r * 29) % 197) as f64 - 60.0 + (r as f64 * 0.21).cos() * 9.0
        });
        // Latitudes 60 to 85, warped to a polar grid with the pole at the corner of pixel (20, 20).
        let arctic = raster(100, 100, [-10_000_000.0, 200_000.0, 0.0, 19_900_000.0, 0.0, -115_000.0], 3857, |c, r| {
            ((c * 17 + r * 43) % 113) as f64 * 0.5
        });
        let antimeridian = raster(60, 40, [170.0, 0.25, 0.0, 10.0, 0.0, -0.25], 4326, |c, r| ((c * 7 + r * 19) % 89) as f64);
        let gcp = |pixel: f64, line: f64, x: f64, y: f64| crate::Gcp { pixel, line, x, y, ..Default::default() };
        let gcps = vec![
            gcp(0.0, 0.0, 500_000.0, 4_650_000.0),
            gcp(97.0, 0.0, 502_910.0, 4_650_050.0),
            gcp(0.0, 83.0, 499_950.0, 4_647_510.0),
            gcp(97.0, 83.0, 502_890.0, 4_647_480.0),
            gcp(48.0, 40.0, 501_445.0, 4_648_790.0),
        ];
        let geographic = || Some(SpatialRef::from_epsg(4326).unwrap());
        let cases: Vec<(&str, &RasterDataset, WarpOptions)> = vec![
            ("utm", &utm, WarpOptions { dst_srs: geographic(), ..Default::default() }),
            ("utm, exact", &utm, WarpOptions { dst_srs: geographic(), error_threshold: 0.0, ..Default::default() }),
            ("utm, nodata", &holes, WarpOptions { dst_srs: geographic(), src_nodata: Nodata::Values(vec![-9999.0]), ..Default::default() }),
            ("utm, alpha", &utm, WarpOptions { dst_srs: geographic(), dst_alpha: AlphaBand::Last, ..Default::default() }),
            ("utm, source alpha", &grey_alpha, WarpOptions { dst_srs: geographic(), ..Default::default() }),
            ("utm, coarse", &utm, WarpOptions { dst_srs: geographic(), size: Some((40, 34)), ..Default::default() }),
            ("mercator", &mercator, WarpOptions { dst_srs: geographic(), size: Some((57, 77)), ..Default::default() }),
            (
                "polar",
                &arctic,
                WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(3413).unwrap()),
                    dst_transform: Some([-1_000_000.0, 50_000.0, 0.0, 1_000_000.0, 0.0, -50_000.0]),
                    size: Some((40, 40)),
                    ..Default::default()
                },
            ),
            ("antimeridian", &antimeridian, WarpOptions { dst_srs: Some(SpatialRef::from_epsg(3832).unwrap()), ..Default::default() }),
            ("gcps", &utm, WarpOptions { gcps: gcps.clone(), ..Default::default() }),
        ];
        for (name, source, base) in &cases {
            let unit_rows = UNIT_ROWS.load(Ordering::Relaxed);
            for kernel_version in [KernelVersion::Gdal312, KernelVersion::Gdal313] {
                for resampling in [Resampling::Bilinear, Resampling::Cubic] {
                    for output_type in [DataType::F32, DataType::F64, DataType::U8] {
                        for memory_limit in [4096.0, 64.0 * 1024.0 * 1024.0] {
                            let options = WarpOptions {
                                resampling,
                                output_type: Some(output_type),
                                kernel_version,
                                grid_invariant: true,
                                memory_limit,
                                ..base.clone()
                            };
                            let bits = |v: Vec<f64>| v.into_iter().map(f64::to_bits).collect::<Vec<_>>();
                            PER_PIXEL_KERNELS.store(true, Ordering::Relaxed);
                            let per_pixel = warp(&[*source], &options).unwrap().raster.data.to_f64_vec();
                            PER_PIXEL_KERNELS.store(false, Ordering::Relaxed);
                            let rows = warp(&[*source], &options).unwrap().raster.data.to_f64_vec();
                            let case = format!("{name} {kernel_version:?} {resampling:?} {output_type:?} {memory_limit}");
                            assert_eq!(bits(rows), bits(per_pixel), "{case}");
                        }
                    }
                }
            }
            if name.starts_with("utm") && !name.ends_with("coarse") {
                assert!(UNIT_ROWS.load(Ordering::Relaxed) > unit_rows, "{name}: rows shared a kernel");
            }
        }
    }

    /// A point at the stored east edge of a one-turn regional source wide enough that `1e-10` is
    /// below half an ulp (2^20 columns) still takes the general loop's longitude shift to column 0,
    /// rather than the lean loop's clamp to the last column.
    #[test]
    fn lean_rows_keep_the_regional_longitude_shift_at_the_east_edge() {
        let _rows = GENERAL_ROWS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let w = 1 << 20;
        let p = 360.0 / w as f64;
        let source = raster(w, 2, [-180.0, p, 0.0, 1.0, 0.0, -1.0], 4326, |c, _| c as f64);
        let options = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
            dst_transform: Some([180.0 - p / 2.0, p, 0.0, 1.0, 0.0, -1.0]),
            size: Some((2, 2)),
            output_type: Some(DataType::F64),
            resampling: Resampling::Nearest,
            grid_invariant: false,
            periodic_longitude: false,
            ..Default::default()
        };
        GENERAL_ROWS.store(true, Ordering::Relaxed);
        let general = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
        GENERAL_ROWS.store(false, Ordering::Relaxed);
        let lean = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
        assert_eq!(lean, general);
    }

    /// Direct typed `WarpOut::warp_round_from` matches `warp_round(v, dt) as T` across every
    /// output type, and `RegionWarp::warp` tracks unwritten pixels and avoids nodata identically
    /// when writing directly without `f64` staging.
    #[test]
    fn region_warp_direct_typed_output_matches_staged_and_tracks_written() {
        let edge_values = [
            f64::NAN,
            f64::NEG_INFINITY,
            f64::INFINITY,
            -1e12,
            -32768.5,
            -128.5,
            -128.0,
            -2.6,
            -2.5,
            -0.5,
            -0.4,
            -0.0,
            0.0,
            0.49999999999999994,
            0.5,
            127.0,
            127.6,
            254.5,
            255.0,
            255.6,
            65535.0,
            65536.0,
            4294967295.0,
            4294967296.0,
            (1u64 << 52) as f64 + 1.0,
        ];
        macro_rules! check_warp_out {
            ($($t:ty => $dt:ident),*) => {$(
                for v in edge_values {
                    let got = crate::pixel::Pixel::to_f64(<$t as WarpOut>::warp_round_from(v));
                    let want = crate::pixel::Pixel::to_f64(warp_round(v, DataType::$dt) as $t);
                    if want.is_nan() {
                        assert!(got.is_nan(), "{} {v}: got {got}, want NaN", stringify!($t));
                    } else {
                        assert_eq!(got.to_bits(), want.to_bits(), "{} {v}: got {got}, want {want}", stringify!($t));
                    }
                }
            )*};
        }
        check_warp_out!(u8 => U8, i8 => I8, u16 => U16, i16 => I16, u32 => U32, i32 => I32, u64 => U64, i64 => I64, f32 => F32, f64 => F64);

        // Partial coverage: destination extends past the source on all sides so both written and
        // unwritten pixels appear, with `init` preserved on unwritten pixels and `avoid_all_nodata`
        // moving written all-nodata pixels off nodata.
        let srs = SpatialRef::from_epsg(32611).unwrap();
        let src_gt = [100.0, 1.0, 0.0, 200.0, 0.0, -1.0];
        let dst_gt = [98.0, 1.5, 0.0, 202.0, 0.0, -1.5];
        let rw = RegionWarp::new((8, 8), src_gt, &srs, &srs, dst_gt, Resampling::Bilinear, 0.125, DataType::U8, vec![None; 2], Some(42.0))
            .unwrap();
        let region = (0, 0, 8, 8);
        let win = rw.source_window(region).unwrap();
        let data = RasterData::U8(vec![42u8; 2 * win.2 * win.3]);
        // Direct same-type path (U8 -> U8) vs staged differing-type path (U16 -> U8), both without
        // a mask (per-band avoidance) and with an all-valid mask (unified `Sink::avoid_all`).
        let data_u16 = RasterData::U16(vec![42u16; 2 * win.2 * win.3]);
        let all_valid = vec![true; win.2 * win.3];
        for mask in [None, Some(all_valid.as_slice())] {
            let (direct_out, direct_written) = rw.warp(region, win, &data, mask, 42.0, false).unwrap();
            let (staged_out, staged_written) = rw.warp(region, win, &data_u16, mask, 42.0, false).unwrap();
            assert_eq!(direct_written, staged_written);
            assert!(direct_written.iter().any(|&w| w) && direct_written.iter().any(|&w| !w));
            assert_eq!(direct_out.to_f64_vec(), staged_out.to_f64_vec());
            // Written pixels moved off dst_nodata 42 -> 41 in both bands; unwritten pixels kept 42.
            let vals = direct_out.to_f64_vec();
            let n = region.2 * region.3;
            for b in 0..2 {
                for (i, &w) in direct_written.iter().enumerate() {
                    assert_eq!(vals[b * n + i], if w { 41.0 } else { 42.0 }, "mask={} band {b} pixel {i}", mask.is_some());
                }
            }
        }
        // Under unified avoidance (`Sink::avoid_all`), a written pixel with only band 0 at nodata
        // (band 1 = 10) must keep 42 in band 0.
        let mut mixed = vec![42u8; 2 * win.2 * win.3];
        mixed[win.2 * win.3..].fill(10);
        let (mixed_out, mixed_written) = rw.warp(region, win, &RasterData::U8(mixed), Some(&all_valid), 42.0, false).unwrap();
        let mvals = mixed_out.to_f64_vec();
        let n = region.2 * region.3;
        for (i, &w) in mixed_written.iter().enumerate() {
            assert_eq!(mvals[i], 42.0, "band 0 pixel {i}");
            assert_eq!(mvals[n + i], if w { 10.0 } else { 42.0 }, "band 1 pixel {i}");
        }
    }

    /// Periodic-longitude branches of `bilinear_unmasked`, `cubic_unmasked`, and `general_unmasked`
    /// match their per-band masked counterparts across the ±180° meridian.
    #[test]
    fn periodic_unmasked_multiband_kernels_match_per_band_kernels() {
        let (sw, sh, bands) = (36, 18, 3);
        let src_gt = [-180.0, 10.0, 0.0, 90.0, 0.0, -10.0];
        let srs = SpatialRef::from_epsg(4326).unwrap();
        let mut pixels = Vec::with_capacity(bands * sw * sh);
        for b in 0..bands {
            for y in 0..sh {
                for x in 0..sw {
                    pixels.push(((x * 11 + y * 17 + b * 53) % 250 + 3) as u8);
                }
            }
        }
        let data = RasterData::U8(pixels);
        let all_valid = vec![true; sw * sh];
        // Destination straddling the 180° seam: 165° E to 195° E (wrapping into -180°..=-165°).
        for (px, dw, dh) in [(6.0, 5, 10), (16.0, 4, 8)] {
            let dst_gt = [165.0, px, 0.0, 45.0, 0.0, -px];
            for method in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
                let rw =
                    RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, method, 0.125, DataType::U8, vec![None; bands], None).unwrap();
                let region = (0, 0, dw, dh);
                let win = rw.source_window(region).unwrap();
                assert_eq!((win.0, win.2), (0, sw), "expected full-longitude periodic window");
                let src_slice = {
                    let RasterData::U8(ref v) = data else { unreachable!() };
                    let mut out = Vec::with_capacity(bands * win.2 * win.3);
                    for b in 0..bands {
                        for r in win.1..win.1 + win.3 {
                            out.extend_from_slice(&v[b * sw * sh + r * sw..b * sw * sh + (r + 1) * sw]);
                        }
                    }
                    RasterData::U8(out)
                };
                let mask_slice = &all_valid[..win.2 * win.3];
                let (u_out, u_w) = rw.warp(region, win, &src_slice, None, 0.0, false).unwrap();
                let (m_out, m_w) = rw.warp(region, win, &src_slice, Some(mask_slice), 0.0, false).unwrap();
                assert_eq!(u_w, m_w, "{method:?} px={px}");
                assert_eq!(u_out.to_f64_vec(), m_out.to_f64_vec(), "{method:?} px={px}");
            }
        }
    }

    /// The unmasked bilinear kernel gives the per-band kernel's values bit for bit at every point
    /// of a window, in its interior (all four taps inside) and along its edges: a window offset in
    /// its source data, sampled every 0.1 pixel.
    #[test]
    fn unmasked_bilinear_matches_the_per_band_kernel_everywhere() {
        let (width, height) = (9usize, 7usize);
        let data: Vec<f64> = (0..width * height).map(|i| 1.0 + ((i * 37) % 23) as f64 * 0.731 + (i as f64 * 0.17).sin()).collect();
        let bands = [data.as_slice()];
        let masks = [None];
        let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width, origin: (3, 2) };
        let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 4, sy: 3, sw: 6, sh: 5, raw_w: 6.0, raw_h: 5.0 };
        let k = Kernel::new(&src, win, 1.0, 1.0, Resampling::Bilinear);
        let sink = Storage {
            work_type: DataType::F64,
            out_type: DataType::F64,
            dst_nodata: vec![None],
            resampling: Resampling::Bilinear,
            bands: 1,
            src_masked: false,
            avoid_nodata: Some(false),
            avoid_all_nodata: false,
        }
        .sink(false);
        for j in 0..=50 {
            for i in 0..=60 {
                let (sx, sy) = (i as f64 * 0.1, j as f64 * 0.1);
                let mut out_band = [f64::NAN; 1];
                let mut out_slices: [&mut [f64]; 1] = [&mut out_band];
                let found = k.bilinear_unmasked(sx, sy, &sink, &mut out_slices, 0);
                let want = k.bilinear(0, sx, sy);
                assert_eq!(found, want.is_some(), "({sx}, {sy})");
                if let Some(want) = want {
                    assert_eq!(out_band[0].to_bits(), want.to_bits(), "({sx}, {sy}): {} against {want}", out_band[0]);
                }
            }
        }
    }

    /// Unmasked bilinear and f64 general kernels keep sequential accumulation order: large
    /// cancelling `I64` terms keep the four-tap result, and alternating `±1.6e308` `F64` taps match
    /// the periodic sequential fallback without overflowing.
    #[test]
    fn unmasked_kernels_preserve_cancellation_and_avoid_f64_overflow() {
        // 4-tap bilinear cancellation: `[2^60, 0; -2^60, 32]` at center (weights 0.25 each) -> 8.
        let big = 1i64 << 60;
        let i64_data = [big, 0, -big, 32];
        let bands = [i64_data.as_slice()];
        let masks = [None];
        let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width: 2, origin: (0, 0) };
        let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 0, sy: 0, sw: 2, sh: 2, raw_w: 2.0, raw_h: 2.0 };
        let k = Kernel::new(&src, win, 1.0, 1.0, Resampling::Bilinear);
        let sink = Storage {
            work_type: DataType::I64,
            out_type: DataType::I64,
            dst_nodata: vec![None],
            resampling: Resampling::Bilinear,
            bands: 1,
            src_masked: false,
            avoid_nodata: Some(false),
            avoid_all_nodata: false,
        }
        .sink(false);
        let mut out_band = [0i64; 1];
        let mut out_slices: [&mut [i64]; 1] = [&mut out_band];
        assert!(k.bilinear_unmasked(1.0, 1.0, &sink, &mut out_slices, 0));
        assert_eq!(out_band[0], 8);
        assert_eq!(k.bilinear(0, 1.0, 1.0), Some(8.0));

        // 3x horizontal bilinear downsample on alternating ±1.6e308 F64 taps: sequential order
        // matches `Kernel::general` (periodic fallback) and stays finite.
        let a = 1.6e308f64;
        let mut f64_data = vec![0.0f64; 12 * 4];
        let row = [0.0, 0.0, a, -a, a, -a];
        f64_data[3..9].copy_from_slice(&row);
        let fbands = [f64_data.as_slice()];
        let fsrc =
            SrcData { bands: &fbands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width: 12, origin: (0, 0) };
        let fwin = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 0, sy: 0, sw: 12, sh: 4, raw_w: 12.0, raw_h: 4.0 };
        let fk = Kernel::new(&fsrc, fwin, 1.0 / 3.0, 1.0, Resampling::Bilinear);
        let fsink = Storage {
            work_type: DataType::F64,
            out_type: DataType::F64,
            dst_nodata: vec![None],
            resampling: Resampling::Bilinear,
            bands: 1,
            src_masked: false,
            avoid_nodata: Some(false),
            avoid_all_nodata: false,
        }
        .sink(false);
        let mut fout = [0.0f64; 1];
        let mut fout_slices: [&mut [f64]; 1] = [&mut fout];
        assert!(fk.general_unmasked_with(6.0, 1.0, &fsink, &mut fout_slices, 0, |x| Resampling::Bilinear.weight(x)));
        let seq = fk.general(0, 6.0, 1.0).unwrap();
        assert!(fout[0].is_finite(), "expected finite f64, got {}", fout[0]);
        assert_eq!(fout[0].to_bits(), seq.to_bits());
    }

    /// `printf("%g")`, as GDAL formats the values of its nodata warning (expected values from C).
    #[test]
    fn printf_g_formats_as_c() {
        let cases: [(f64, &str); 21] = [
            (255.0, "255"),
            (9999.000000000002, "9999"),
            (-1.0, "-1"),
            (0.0, "0"),
            (-0.0, "-0"),
            (1e20, "1e+20"),
            (123456.0, "123456"),
            (1234567.0, "1.23457e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e-5, "1.5e-05"),
            (f32::MAX as f64, "3.40282e+38"),
            (999999.5, "1e+06"),
            (9.9999999e-05, "0.0001"),
            (-32768.0, "-32768"),
            (4294967295.0, "4.29497e+09"),
            (5e-324, "4.94066e-324"),
            (0.1, "0.1"),
            (100000.0, "100000"),
            (f64::INFINITY, "inf"),
            (f64::NAN, "nan"),
        ];
        for (v, expected) in cases {
            assert_eq!(printf_g(v), expected, "{v:e}");
        }
    }

    /// The kernel run's sink moves values off the output nodata unless GDAL runs a kernel without
    /// masks there: no source mask, and no output validity mask (one band whose part of the
    /// output starts without a nodata value), for a type and method that have one.
    #[test]
    fn sinks_avoid_the_nodata_unless_gdal_runs_a_kernel_without_masks() {
        use DataType::{F32, F64, U8};
        use Resampling::{Bilinear, Cubic, Lanczos};
        let avoids = |out_type, resampling, dst_nodata, bands, src_masked, holds_nodata| {
            let dst_nodata = vec![dst_nodata];
            Storage {
                work_type: out_type,
                out_type,
                dst_nodata,
                resampling,
                bands,
                src_masked,
                avoid_nodata: None,
                avoid_all_nodata: false,
            }
            .sink(holds_nodata)
            .avoid_nodata
        };
        assert!(!avoids(U8, Bilinear, Some(255.0), 1, false, false));
        assert!(avoids(U8, Bilinear, Some(255.0), 1, false, true));
        assert!(avoids(U8, Bilinear, Some(255.0), 2, false, false));
        assert!(avoids(F32, Cubic, Some(-1.0), 1, true, false));
        assert!(avoids(F64, Cubic, Some(-1.0), 1, false, false));
        assert!(avoids(F32, Lanczos, Some(-1.0), 1, false, false));
        assert!(!avoids(F32, Cubic, None, 1, true, true));
    }

    /// `GDALWarpResolveWorkingDataType()`: the union of the output's and the source's types and of
    /// the types holding the nodata values (expected types from GDAL 3.12's rules); source nodata
    /// values no source value can equal are dropped first.
    #[test]
    fn working_type_is_gdals() {
        use DataType::{F32, F64, I16, I32, U8, U16, U32};
        let w =
            |out, src, src_nd: Option<f64>, dst_nd| working_type(KernelVersion::Gdal312, out, src, &[src_nd, src_nd], &[dst_nd, dst_nd]);
        assert_eq!(w(F32, F64, Some(9999.0), Some(9999.0)), F64);
        assert_eq!(w(F64, F32, None, None), F64);
        assert_eq!(w(U8, F32, None, Some(255.0)), F32);
        assert_eq!(w(F32, U16, None, None), F32);
        assert_eq!(w(U16, I16, None, None), I32);
        assert_eq!(w(I16, U16, None, None), I32);
        assert_eq!(w(I16, U8, None, None), I16);
        assert_eq!(w(U8, U16, None, Some(200.0)), U16);
        assert_eq!(w(F32, I32, None, None), F64);
        assert_eq!(w(U8, U8, None, Some(-9999.0)), I16);
        assert_eq!(w(U8, U8, None, Some(-1.0)), I16);
        assert_eq!(w(U8, U8, None, Some(0.5)), F32);
        assert_eq!(w(U8, U8, None, Some(0.1)), F64);
        assert_eq!(w(U8, U8, None, Some(f64::NAN)), F64);
        assert_eq!(w(F32, F32, Some(f64::NAN), Some(f64::NAN)), F32);
        assert_eq!(w(U16, U16, None, Some(70000.0)), U32);
        // A Byte source's nodata of -1 can match no pixel: GDAL drops it, and the type with it.
        assert_eq!(usable_src_nodata(vec![Some(-1.0); 2], U8), vec![None, None]);
        assert_eq!(usable_src_nodata(vec![Some(0.0), Some(-1.0)], U8), vec![Some(0.0), Some(-1.0)]);
        assert_eq!(usable_src_nodata(vec![Some(0.5)], F32), vec![Some(0.5)]);
    }

    /// The types of warped VRTs created without one, as rasterio 1.5.0 (GDAL 3.12.1) reports
    /// them for a one-band source given `nodata=` (`dst`), `src_nodata=` (`both`: the output's
    /// defaults to it) or `src_nodata=` with `nodata=None` (`src`): the source's type widened to
    /// hold the nodata values, and source nodata values the source's type cannot hold dropped.
    #[test]
    fn warped_vrt_types_are_gdals() {
        use DataType::{F32, F64, I8, I16, I32, I64, U8, U16, U32, U64};
        let v312 = KernelVersion::Gdal312;
        let dst = |t, v: f64| warped_vrt_type(v312, t, vec![None], &[Some(v)]);
        let both = |t, v: f64| warped_vrt_type(v312, t, vec![Some(v)], &[Some(v)]);
        let src = |t, v: f64| warped_vrt_type(v312, t, vec![Some(v)], &[None]);
        let nan = f64::NAN;
        let measured = [
            (U8, 7.0, U8, U8, U8),
            (U8, 300.0, U16, U16, U8),
            (U8, -1.0, I16, I16, U8),
            (U8, -2.5, F32, F32, U8),
            (U8, 0.1, F64, F64, U8),
            (U8, nan, F64, F64, U8),
            (I8, -7.0, I16, I16, I16),
            (I8, 200.0, I16, I16, I16),
            (I8, -200.0, I16, I16, I16),
            (I8, -2.5, F32, F32, I16),
            (U16, 70000.0, U32, U32, U16),
            (U16, -1.0, I32, I32, U16),
            (U16, -2.5, F32, F32, U16),
            (I16, 40000.0, I32, I32, I16),
            (I16, -40000.0, I32, I32, I16),
            (I16, -2.5, F32, F32, I16),
            (U32, 5e9, U64, U64, U32),
            (U32, -1.0, I64, I64, U32),
            (U32, -2.5, F64, F64, U32),
            (I32, 3e9, I64, I64, I32),
            (I32, -3e9, I64, I64, I32),
            (I32, -2.5, F64, F64, I32),
            (I32, nan, F64, F64, I32),
            (F32, -7.0, F32, F32, F32),
            (F32, 1e40, F64, F64, F32),
            (F32, -2.5, F32, F32, F32),
            (F32, 0.1, F64, F64, F32),
            (F32, nan, F32, F32, F32),
        ];
        for (t, v, d, b, s) in measured {
            assert_eq!((dst(t, v).0, both(t, v).0, src(t, v).0), (d, b, s), "{t:?} with {v}");
        }
        assert_eq!(warped_vrt_type(v312, I8, vec![None], &[None]).0, I16);
        assert_eq!(warped_vrt_type(v312, U8, vec![None], &[None]).0, U8);
        // GDAL 3.13 starts the union at the source's type: an Int8 source stays Int8 unless a
        // nodata value needs more.
        let v313 = KernelVersion::Gdal313;
        assert_eq!(warped_vrt_type(v313, I8, vec![None], &[None]).0, I8);
        assert_eq!(warped_vrt_type(v313, I8, vec![Some(-7.0)], &[Some(-7.0)]).0, I8);
        assert_eq!(warped_vrt_type(v313, I8, vec![None], &[Some(200.0)]).0, I16);
        assert_eq!(warped_vrt_type(v313, U8, vec![None], &[Some(-1.0)]).0, I16);
        assert_eq!(working_type(v313, F32, I8, &[], &[]), U8);
        // The warp keeps a source nodata value its type holds (NaN in a float), not others.
        assert_eq!(src(U8, -1.0).1, vec![None]);
        assert_eq!(src(U8, 7.0).1, vec![Some(7.0)]);
        assert!(src(F32, nan).1[0].is_some_and(f64::is_nan));
        assert_eq!(src(F32, 1e40).1, vec![None]);
    }

    /// `GDALCopyWords()`: working-type values converted to the output type.
    #[test]
    fn copy_word_is_gdals() {
        use DataType::{F32, F64, I16, I32, U8, U16};
        assert_eq!(copy_word(f64::from_bits(9999.0f64.to_bits() + 1), F64, F32), 9999.0);
        assert_eq!(copy_word(f64::from(f32::from_bits(255.0f32.to_bits() + 1)), F32, U8), 255.0);
        assert_eq!(copy_word(254.5, F32, U8), 255.0);
        assert_eq!(copy_word(-0.7, F64, U8), 0.0);
        assert_eq!(copy_word(-2.5, F64, I16), -3.0);
        assert_eq!(copy_word(-2.5, F32, I16), -3.0);
        assert_eq!(copy_word(2.5, F64, I16), 3.0);
        assert_eq!(copy_word(-2.4, F64, I16), -2.0);
        assert_eq!(copy_word(65535.6, F64, U16), 65535.0);
        assert_eq!(copy_word(f64::NAN, F32, I16), 0.0);
        assert_eq!(copy_word(-5.0, I32, U16), 0.0);
        assert_eq!(copy_word(40000.0, I32, I16), 32767.0);
        assert_eq!(copy_word(0.1, F64, F32), f64::from(0.1f32));
    }

    /// A value equal to the nodata value is moved off it in the working type, then converted to
    /// the output type, which can bring it back (Float64 to Float32), and the kernel GDAL picks
    /// is the working type's (Float64 has none without masks).
    #[test]
    fn sinks_move_values_in_the_working_type() {
        use DataType::{F32, F64, U8};
        let storage = |work_type, out_type| Storage {
            work_type,
            out_type,
            dst_nodata: vec![Some(9999.0)],
            resampling: Resampling::Bilinear,
            bands: 1,
            src_masked: false,
            avoid_nodata: None,
            avoid_all_nodata: false,
        };
        let sink = storage(F64, F32).sink(true);
        assert_eq!(sink.value(9999.0, 0), 9999.0);
        assert!(sink.nudged.load(Ordering::Relaxed));
        assert_eq!(storage(F32, F32).sink(true).value(9999.0, 0), f64::from(f32::from_bits(9999.0f32.to_bits() + 1)));
        assert!(storage(F64, F32).sink(false).avoid_nodata);
        assert!(!storage(F32, F32).sink(false).avoid_nodata);
        let byte = Storage { dst_nodata: vec![Some(200.0)], ..storage(F32, U8) }.sink(true);
        assert_eq!((byte.value(200.0, 0), byte.value(199.6, 0), byte.value(199.4, 0)), (200.0, 200.0, 199.0));
    }

    /// A child forked while a warp's kernel run on another thread records a nodata warning
    /// records its own: the nodata warnings' lock is held by the forking thread across the fork,
    /// never left held in the child by a thread it does not have. In a process of its own
    /// (`par::alone`), so that no other test delays the fork until the lock is free anyway.
    #[test]
    #[cfg(unix)]
    fn a_child_forked_while_a_nodata_warning_is_recorded_records_its_own() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        crate::par::alone(60, || {
            let (holding, released) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
            let (h, r) = (holding.clone(), released.clone());
            let holder = std::thread::spawn(move || {
                let warnings = nodata_warnings();
                h.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(300));
                r.store(true, Ordering::Release);
                drop(warnings);
            });
            while !holding.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let exit = crate::par::in_child(10, move || {
                record_nodata_warnings(true);
                nodata_warning("77", "76");
                released.load(Ordering::Acquire) && take_nodata_warnings().iter().any(|w| w.starts_with("Value 77 "))
            });
            holder.join().is_ok() && exit == Some(0)
        });
    }

    /// An affine warp's source window from the corners of a region inside the source is the one
    /// found by bounding every pixel's taps, at any scale, rotation and point kernel.
    #[test]
    fn affine_source_window_from_corners() {
        let utm = SpatialRef::from_epsg(32633).unwrap();
        let src_gt = [600000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0];
        let grids = [
            [600110.0, 10.0, 0.0, 4999890.0, 0.0, -10.0],
            [600333.3, 7.3, 0.0, 4999701.7, 0.0, -7.3],
            [600040.0, 45.0, 0.0, 4999960.0, 0.0, -45.0],
            [601500.0, 9.0, 3.0, 4998500.0, 2.5, -9.5],
        ];
        let kernels = [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos];
        for (dst_gt, resampling) in grids.iter().flat_map(|g| kernels.iter().map(move |r| (*g, *r))) {
            let rw = RegionWarp::new((500, 400), src_gt, &utm, &utm, dst_gt, resampling, 0.125, DataType::U16, vec![Some(0.0)], Some(0.0))
                .unwrap();
            let ctx = rw.context();
            let nearest = resampling == Resampling::Nearest;
            for (dx, dy, dw, dh) in [(0, 0, 30, 20), (3, 5, 64, 48), (10, 2, 1, 1), (7, 9, 40, 1)] {
                let fast = ctx.affine_corner_taps(dx, dy, dw, dh, nearest).expect("the region is inside the source");
                let scale = (!nearest).then(|| ctx.pixel_scales_row(dx, dy, 1)[0]);
                let mut all = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
                for (i, j) in (0..dw).flat_map(|i| (0..dh).map(move |j| (i, j))) {
                    let (px, py) = ((dx + i) as f64 + 0.5, (dy + j) as f64 + 0.5);
                    let (mut x, mut y, mut ok) = ([px], [py], [false]);
                    ctx.t.transform(true, &mut x, &mut y, &mut ok);
                    let p = ctx.source_point(ctx.source_wrap(), ok[0].then_some((x[0], y[0])), px, py, (0, 0, 500, 400)).unwrap();
                    let b = ctx.tap_box(p.0, p.1, scale);
                    all = (all.0.min(b.0), all.1.min(b.1), all.2.max(b.2), all.3.max(b.3));
                }
                assert_eq!(fast, all, "{resampling:?} {dst_gt:?} region {:?}", (dx, dy, dw, dh));
            }
            // A region over the source's edge is bounded pixel by pixel.
            assert!(ctx.affine_corner_taps(0, 0, 4000, 10, nearest).is_none());
        }
    }

    /// `WarpOptions::progress` gets the fraction done, never decreasing, ending at 1; returning
    /// false cancels with `Error::Cancelled`. Reference: GDAL 3.13.3's progress callback.
    #[test]
    fn warp_reports_progress_and_cancels() {
        use std::sync::{Arc, Mutex};
        let src = raster(64, 64, [10.0, 0.01, 0.0, 50.0, 0.0, -0.01], 4326, |c, r| (c + 64 * r) as f64);
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::parse("EPSG:3857").unwrap()),
            size: Some((48, 48)),
            error_threshold: 0.0,
            ..Default::default()
        };

        // The in-memory warp reports per source, then 1.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut o_mem = o.clone();
        o_mem.progress = Some(ProgressCallback::from(move |f| {
            sink.lock().unwrap().push(f);
            true
        }));
        let out = warp(&[&src], &o_mem).unwrap();
        assert_eq!(out.raster.cols, 48);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.first(), Some(&0.0), "{seen:?}");
        assert_eq!(seen.last(), Some(&1.0), "{seen:?}");
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "never decreases: {seen:?}");
        assert!(seen.iter().all(|f| (0.0..=1.0).contains(f)), "{seen:?}");
        drop(seen);

        // The windowed (lazy) warp reports the output pixels warped per chunk.
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.tif");
        crate::write_raster_dataset(&src, input.to_str().unwrap(), &Default::default()).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut o_lazy = o.clone();
        o_lazy.progress = Some(ProgressCallback::from(move |f| {
            sink.lock().unwrap().push(f);
            true
        }));
        let out = warp_paths(&[input.to_str().unwrap().to_string()], &o_lazy).unwrap();
        assert_eq!(out.raster.cols, 48);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.first(), Some(&0.0), "{seen:?}");
        assert_eq!(seen.last(), Some(&1.0), "{seen:?}");
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "never decreases: {seen:?}");
        assert!(seen.len() > 2, "per chunk, not just the ends: {seen:?}");
        drop(seen);

        // Returning false cancels: the error is Error::Cancelled, on all paths, and a cancelled
        // warp_to_path leaves no output file (the StripWriter's drop removes the partial file).
        let mut o_cancel = o.clone();
        o_cancel.progress = Some(ProgressCallback::from(|_| false));
        assert!(matches!(warp(&[&src], &o_cancel), Err(Error::Cancelled)));
        let mut o_cancel_lazy = o.clone();
        o_cancel_lazy.progress = Some(ProgressCallback::from(|_| false));
        assert!(matches!(warp_paths(&[input.to_str().unwrap().to_string()], &o_cancel_lazy), Err(Error::Cancelled)));
        let cancelled_out = dir.path().join("cancelled.tif");
        let mut o_cancel_path = o.clone();
        o_cancel_path.progress = Some(ProgressCallback::from(|_| false));
        assert!(matches!(
            warp_to_path(&[input.to_str().unwrap().to_string()], &o_cancel_path, cancelled_out.to_str().unwrap(), &Default::default()),
            Err(Error::Cancelled)
        ));
        assert!(!cancelled_out.exists(), "a cancelled warp_to_path leaves no output file");
        // Cancelling at the first report (0) happens before the output file is created, so a file
        // already at the output path is left alone.
        let pre_existing = dir.path().join("pre.tif");
        std::fs::write(&pre_existing, b"keep me").unwrap();
        assert!(matches!(
            warp_to_path(&[input.to_str().unwrap().to_string()], &o_cancel_path, pre_existing.to_str().unwrap(), &Default::default()),
            Err(Error::Cancelled)
        ));
        assert_eq!(std::fs::read(&pre_existing).unwrap(), b"keep me", "a pre-existing output survives a cancel at 0");

        // warp_to_path reports too (the streamed single-source path).
        let output = dir.path().join("out.tif");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut o_path = o.clone();
        o_path.progress = Some(ProgressCallback::from(move |f| {
            sink.lock().unwrap().push(f);
            true
        }));
        warp_to_path(&[input.to_str().unwrap().to_string()], &o_path, output.to_str().unwrap(), &Default::default()).unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.first(), Some(&0.0), "{seen:?}");
        assert_eq!(seen.last(), Some(&1.0), "{seen:?}");
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "never decreases: {seen:?}");
    }

    #[test]
    fn wide_warps_report_partial_work_and_remove_cancelled_outputs() {
        use std::sync::{Arc, Mutex};
        let src = raster(256, 16, [10.0, 0.01, 0.0, 50.0, 0.0, -0.01], 4326, |c, r| (c + 256 * r) as f64);
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("wide.tif");
        crate::write_raster_dataset(&src, input.to_str().unwrap(), &Default::default()).unwrap();
        let paths = vec![input.to_str().unwrap().to_string()];
        let options = WarpOptions { size: Some((256, 16)), memory_limit: 2000.0, error_threshold: 0.0, ..Default::default() };
        for streamed in [false, true] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = seen.clone();
            let mut options = options.clone();
            options.progress = Some(ProgressCallback::from(move |fraction| {
                sink.lock().unwrap().push(fraction);
                true
            }));
            if streamed {
                warp_to_path(&paths, &options, dir.path().join("complete.tif").to_str().unwrap(), &Default::default()).unwrap();
            } else {
                warp_paths(&paths, &options).unwrap();
            }
            let seen = seen.lock().unwrap();
            assert!(seen.iter().find(|fraction| **fraction > 0.0).unwrap() < &1.0, "{seen:?}");
            assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]), "{seen:?}");
            assert_eq!(seen.last(), Some(&1.0));
        }
        for stop in [0.5, 1.0] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = seen.clone();
            let mut options = options.clone();
            let output = dir.path().join(format!("cancelled-{stop}.tif"));
            let partial = output.clone();
            options.progress = Some(ProgressCallback::from(move |fraction| {
                sink.lock().unwrap().push(fraction);
                if fraction >= stop {
                    assert!(partial.is_file(), "the streamed output must exist when cancelled, before cleanup");
                    return false;
                }
                true
            }));
            let result = warp_to_path(&paths, &options, output.to_str().unwrap(), &Default::default());
            assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
            assert!(seen.lock().unwrap().iter().any(|fraction| *fraction >= stop));
            assert!(!output.exists(), "late cancellation must remove the partial output");
        }
    }

    /// The thread that sums a strip while the next is read takes the caller's thread limit, a limit of
    /// 1 included; without one it has none.
    #[test]
    fn the_summing_thread_takes_the_callers_thread_limit() {
        let background_limit = || {
            let seen = std::sync::Mutex::new(None);
            let ran = alongside(|| *seen.lock().unwrap() = Some(crate::par::scoped_thread_limit()), || Ok(()));
            assert!(ran.is_ok());
            seen.into_inner().unwrap()
        };
        assert_eq!(crate::par::with_thread_limit(1, background_limit), Some(Some(1)));
        assert_eq!(crate::par::with_thread_limit(2, background_limit), Some(Some(2)));
        assert_eq!(background_limit(), Some(None));
    }
}

#[cfg(test)]
mod overview_tests {
    use super::*;

    #[test]
    fn loaded_shared_sources_do_not_read_or_clone_windows() {
        use std::cell::RefCell;
        use std::rc::Rc;
        struct Shared(Rc<RefCell<crate::LazyRaster>>);
        impl WarpSource for Shared {
            fn with_dataset(&self, visit: &mut dyn FnMut(&RasterDataset)) -> Result<bool> {
                self.0.borrow().with_dataset(visit)
            }
            fn info(&mut self) -> Result<WarpSourceInfo> {
                panic!("loaded source must not request metadata")
            }
            fn read_window(&mut self, _: crate::Window, _: &crate::WindowOptions) -> Result<RasterDataset> {
                panic!("loaded source must not copy windows")
            }
        }
        let grid = Grid { width: 4, height: 4, geo_transform: [0., 1., 0., 4., 0., -1.] };
        let ds = super::super::build_raster(
            grid,
            vec![(0..16).map(|i| i as f64).collect()],
            DataType::F64,
            None,
            &SpatialRef::from_epsg(3857).unwrap(),
            super::super::convert_value,
        )
        .unwrap();
        let lazy = Rc::new(RefCell::new(crate::LazyRaster::from(ds.clone())));
        let mut a = Shared(lazy.clone());
        let mut b = Shared(lazy);
        for overview in [OverviewSelection::Auto, OverviewSelection::None, OverviewSelection::Level(2)] {
            let options = WarpOptions { overview, size: Some((2, 2)), ..Default::default() };
            let expected = warp(&[&ds, &ds], &options).unwrap();
            let got = warp_sources(&mut [&mut a, &mut b], &options).unwrap();
            assert_eq!(got.geo_transform(), expected.geo_transform());
            assert_eq!(super::super::band_f64(&got.raster, 0), super::super::band_f64(&expected.raster, 0));
        }
    }

    #[test]
    fn selects_stored_pixels_without_changing_the_target_grid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overviews.tif");
        let grid = Grid { width: 32, height: 32, geo_transform: [0., 1., 0., 32., 0., -1.] };
        let values = (0..1024).map(|i| (i / 32 * (i / 32) + i % 32) as f64).collect();
        let ds = super::super::build_raster(
            grid,
            vec![values],
            DataType::F32,
            None,
            &SpatialRef::from_epsg(3857).unwrap(),
            super::super::convert_value,
        )
        .unwrap();
        crate::write_raster_dataset(
            &ds,
            path.to_str().unwrap(),
            &crate::RasterWriteOptions { overviews: vec![2, 4, 8], overview_resampling: Some("average".into()), ..Default::default() },
        )
        .unwrap();
        let mut lazy = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        let options = WarpOptions { size: Some((8, 8)), ..Default::default() };
        let full = warp_lazy(&mut lazy, &WarpOptions { overview: OverviewSelection::None, ..options.clone() }).unwrap();
        for (choice, level) in [(OverviewSelection::Auto, 1), (OverviewSelection::Level(1), 1), (OverviewSelection::AutoOffset(1), 0)] {
            let got = warp_lazy(&mut lazy, &WarpOptions { overview: choice, ..options.clone() }).unwrap();
            let (w, h) = lazy.overviews()[level];
            let selected =
                lazy.read_window(crate::Window::full(w, h), &crate::WindowOptions { overview: Some(level), bands: Vec::new() }).unwrap();
            let expected = warp(&[&selected], &options).unwrap();
            assert_eq!(got.geo_transform(), full.geo_transform());
            assert_eq!(super::super::band_f64(&got.raster, 0), super::super::band_f64(&expected.raster, 0));
            assert_ne!(super::super::band_f64(&got.raster, 0), super::super::band_f64(&full.raster, 0));
        }
        let paths = vec![path.to_str().unwrap().to_string(); 2];
        let many = warp_paths(&paths, &options).unwrap();
        let single = warp_lazy(&mut lazy, &options).unwrap();
        assert_eq!(super::super::band_f64(&many.raster, 0), super::super::band_f64(&single.raster, 0));
    }

    #[test]
    fn longitude_image_bounds_require_positive_overlap_and_preserve_wide_sources() {
        let crs = SpatialRef::from_epsg(4326).unwrap();
        let gt = [0., 1., 0., 6., 0., -1.];
        let regional = RegionWarp::new((359, 6), gt, &crs, &crs, gt, Resampling::Bilinear, 0.125, DataType::F64, vec![None], None).unwrap();
        assert_eq!(regional.context().wrap_source_bounds(-1., 3.), (-1., 3.));
        assert_eq!(regional.context().wrap_source_bounds(356., 360.), (356., 360.));
        assert_eq!(regional.context().wrap_source_bounds(359., 363.), (-1., 3.));
        assert_eq!(regional.context().wrap_source_bounds(-2., 3.), (0., 359.));
        assert_eq!(regional.context().wrap_source_bounds(360., 360.), (0., 0.));
        assert_eq!(regional.context().wrap_source_bounds(359., 359.), (359., 359.));
        let wide = RegionWarp::new((720, 6), gt, &crs, &crs, gt, Resampling::Average, 0.125, DataType::F64, vec![None], None).unwrap();
        assert_eq!(wide.context().longitude_turn(), None);
        let mut xs = [0., 300., 300., 0.];
        assert_eq!(wide.context().footprint_moves(&mut xs, (150., 0.5)), [Some(0.), None]);
        assert_eq!(xs, [0., 300., 300., 0.]);
    }

    #[test]
    fn empty_regions_return_typed_empty_outputs_even_with_nonempty_source_windows() {
        let src = SpatialRef::from_epsg(4326).unwrap();
        let dst = SpatialRef::from_epsg(3413).unwrap();
        let src_gt = [-180., 1., 0., 90., 0., -1.];
        let dst_gt = [-3_850_000., 25_000., 0., 5_850_000., 0., -25_000.];
        for invariant in [false, true] {
            for method in [
                Resampling::Nearest,
                Resampling::Bilinear,
                Resampling::Cubic,
                Resampling::Lanczos,
                Resampling::Average,
                Resampling::Mode,
                Resampling::Sum,
            ] {
                let warp = RegionWarp::new((360, 60), src_gt, &src, &dst, dst_gt, method, 0.125, DataType::F32, vec![None; 2], None)
                    .unwrap()
                    .with_grid_invariance(invariant);
                for region in [(154, 200, 0, 50), (100, 234, 50, 0), (0, 0, 0, 0)] {
                    assert_eq!(warp.source_window(region), Some((0, 0, 0, 0)));
                    // Include an explicitly nonempty window, independent of empty-region planning.
                    let data = RasterData::F32(vec![1.; 360 * 60 * 2]);
                    let (out, written) = warp.warp(region, (0, 0, 360, 60), &data, None, 0., false).unwrap();
                    assert_eq!(out.data_type(), DataType::F32);
                    assert_eq!(out.len(), 0);
                    assert!(written.is_empty());
                }
            }
        }
    }

    fn make_byte_dataset(w: usize, h: usize, gt: [f64; 6], epsg: u32, bands: &[&[u8]], color_interps: &[&str]) -> RasterDataset {
        let mut pixels = Vec::with_capacity(w * h * bands.len());
        for b in bands {
            assert_eq!(b.len(), w * h);
            pixels.extend_from_slice(b);
        }
        let srs = SpatialRef::from_epsg(epsg).unwrap();
        let grid = Grid { width: w, height: h, geo_transform: gt };
        let mut ds = output_dataset(grid, RasterData::U8(pixels), bands.len(), None, &srs).unwrap();
        ds.band_metadata =
            color_interps.iter().map(|c| crate::BandMetadata { color_interp: Some((*c).into()), ..Default::default() }).collect();
        ds
    }

    fn as_u8(ds: &RasterDataset) -> &[u8] {
        match &ds.raster.data {
            RasterData::U8(v) => v.as_slice(),
            other => panic!("expected U8 output, got {:?}", other.data_type()),
        }
    }

    /// Reference: GDAL 3.13.3 (`gdalwarp` / `GDALReprojectImage`).
    /// Warping a 4-band Byte RGBA raster with transparent holes, edges, and partial alpha
    /// produces byte-identical output across nearest, bilinear, cubic, cubicspline, lanczos,
    /// and average — in memory, windowed (`warp_lazy`), streamed (`warp_to_path`), and across
    /// memory chunks.
    #[test]
    fn rgba_alpha_warp_is_byte_identical_to_gdal_reference() {
        const GT: [f64; 6] = [-9_462_000.0, 100.0, 0.0, 4_300_000.0, 0.0, -100.0];
        const SRC_R: [u8; 64] = [
            10, 39, 68, 97, 126, 155, 184, 213, 23, 55, 87, 119, 151, 183, 215, 247, 36, 71, 250, 250, 176, 211, 246, 41, 49, 87, 250, 250,
            201, 239, 37, 75, 62, 103, 144, 185, 226, 27, 68, 109, 75, 119, 163, 207, 11, 55, 99, 143, 88, 135, 182, 229, 36, 83, 130, 177,
            101, 151, 201, 11, 61, 111, 161, 211,
        ];
        const SRC_G: [u8; 64] = [
            10, 28, 46, 64, 82, 100, 118, 136, 48, 52, 84, 88, 120, 124, 156, 160, 86, 104, 5, 5, 158, 176, 166, 184, 124, 128, 5, 5, 196,
            200, 204, 208, 162, 180, 198, 216, 178, 196, 214, 232, 200, 204, 236, 240, 216, 220, 12, 16, 238, 16, 246, 24, 14, 32, 22, 40,
            36, 40, 44, 48, 52, 56, 60, 64,
        ];
        const SRC_B: [u8; 64] = [
            20, 237, 214, 191, 168, 145, 122, 99, 37, 14, 231, 208, 185, 162, 139, 116, 54, 31, 250, 250, 202, 179, 156, 133, 71, 48, 250,
            250, 219, 196, 173, 150, 88, 65, 42, 19, 236, 213, 190, 167, 105, 82, 59, 36, 13, 230, 207, 184, 122, 99, 76, 53, 30, 247, 224,
            201, 139, 116, 93, 70, 47, 24, 241, 218,
        ];
        const SRC_A: [u8; 64] = [
            255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 0, 0, 255, 255, 255, 0, 255, 255, 0, 0,
            255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 0, 15, 16, 64, 128, 192, 255, 1, 0, 255, 255, 255, 255, 255, 255, 255, 0,
            0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        const GDAL_NEAR_12: [u8; 576] = [
            10, 39, 39, 68, 97, 97, 126, 155, 155, 184, 0, 0, 23, 55, 55, 87, 119, 119, 151, 183, 183, 215, 0, 0, 23, 55, 55, 87, 119, 119, 151, 183, 183, 215, 0, 0, 36, 71, 71, 0, 0, 0, 176, 211, 211, 246, 0, 0, 49, 87, 87, 0, 0, 0, 201, 239, 239, 37, 0, 0, 49, 87, 87, 0, 0, 0, 201, 239, 239, 37, 0, 0, 62, 103, 103, 144, 185, 185, 226, 27, 27, 68, 0, 0, 75, 119, 119, 163, 207, 207, 11, 55, 55, 99, 0, 0, 75, 119, 119, 163, 207, 207, 11, 55, 55, 99, 0, 0, 88, 135, 135, 182, 229, 229, 36, 83, 83, 130, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            10, 28, 28, 46, 64, 64, 82, 100, 100, 118, 0, 0, 48, 52, 52, 84, 88, 88, 120, 124, 124, 156, 0, 0, 48, 52, 52, 84, 88, 88, 120, 124, 124, 156, 0, 0, 86, 104, 104, 0, 0, 0, 158, 176, 176, 166, 0, 0, 124, 128, 128, 0, 0, 0, 196, 200, 200, 204, 0, 0, 124, 128, 128, 0, 0, 0, 196, 200, 200, 204, 0, 0, 162, 180, 180, 198, 216, 216, 178, 196, 196, 214, 0, 0, 200, 204, 204, 236, 240, 240, 216, 220, 220, 12, 0, 0, 200, 204, 204, 236, 240, 240, 216, 220, 220, 12, 0, 0, 238, 16, 16, 246, 24, 24, 14, 32, 32, 22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            20, 237, 237, 214, 191, 191, 168, 145, 145, 122, 0, 0, 37, 14, 14, 231, 208, 208, 185, 162, 162, 139, 0, 0, 37, 14, 14, 231, 208, 208, 185, 162, 162, 139, 0, 0, 54, 31, 31, 0, 0, 0, 202, 179, 179, 156, 0, 0, 71, 48, 48, 0, 0, 0, 219, 196, 196, 173, 0, 0, 71, 48, 48, 0, 0, 0, 219, 196, 196, 173, 0, 0, 88, 65, 65, 42, 19, 19, 236, 213, 213, 190, 0, 0, 105, 82, 82, 59, 36, 36, 13, 230, 230, 207, 0, 0, 105, 82, 82, 59, 36, 36, 13, 230, 230, 207, 0, 0, 122, 99, 99, 76, 53, 53, 30, 247, 247, 224, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 1, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 1, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        const GDAL_BILINEAR_12: [u8; 576] = [
            10, 25, 44, 63, 83, 102, 121, 140, 160, 179, 0, 0, 17, 32, 52, 72, 93, 113, 133, 154, 174, 194, 0, 0, 25, 41, 62, 81, 103, 126, 150, 171, 193, 215, 0, 0, 34, 51, 69, 0, 0, 0, 170, 189, 212, 235, 0, 0, 43, 61, 79, 0, 0, 0, 189, 207, 211, 155, 0, 0, 51, 70, 91, 0, 0, 0, 205, 204, 177, 69, 0, 0, 60, 80, 107, 136, 165, 192, 217, 142, 62, 63, 0, 0, 69, 90, 118, 146, 175, 183, 131, 80, 48, 76, 0, 0, 77, 99, 129, 159, 188, 178, 48, 37, 67, 97, 0, 0, 86, 109, 140, 171, 202, 193, 64, 55, 86, 117, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            10, 19, 31, 43, 55, 67, 79, 91, 103, 115, 0, 0, 29, 35, 44, 61, 71, 80, 97, 106, 116, 133, 0, 0, 54, 58, 64, 79, 86, 95, 121, 130, 137, 153, 0, 0, 80, 87, 95, 0, 0, 0, 150, 159, 167, 165, 0, 0, 105, 111, 116, 0, 0, 0, 177, 182, 188, 186, 0, 0, 130, 134, 139, 0, 0, 0, 194, 196, 200, 205, 0, 0, 156, 163, 175, 193, 207, 209, 186, 189, 199, 210, 0, 0, 181, 187, 196, 213, 223, 223, 202, 202, 192, 129, 0, 0, 206, 189, 183, 227, 221, 200, 186, 185, 160, 43, 0, 0, 232, 139, 80, 212, 152, 58, 50, 56, 56, 28, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            20, 129, 233, 218, 202, 187, 172, 157, 141, 126, 0, 0, 29, 77, 142, 206, 211, 196, 180, 165, 150, 134, 0, 0, 40, 28, 47, 190, 219, 204, 191, 176, 161, 146, 0, 0, 51, 40, 35, 0, 0, 0, 199, 188, 172, 157, 0, 0, 63, 51, 40, 0, 0, 0, 211, 199, 184, 168, 0, 0, 74, 62, 51, 0, 0, 0, 215, 210, 195, 180, 0, 0, 85, 74, 59, 46, 30, 60, 203, 222, 206, 191, 0, 0, 97, 85, 70, 54, 39, 44, 108, 173, 218, 202, 0, 0, 108, 96, 81, 66, 50, 35, 20, 124, 229, 214, 0, 0, 119, 108, 92, 77, 62, 46, 31, 136, 240, 225, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 1, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 1, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        const GDAL_CUBICSPLINE_12: [u8; 576] = [
            16, 27, 46, 66, 85, 105, 124, 144, 164, 179, 0, 0, 21, 33, 52, 72, 93, 113, 134, 155, 175, 192, 0, 0, 29, 42, 60, 79, 101, 126, 150, 172, 193, 211, 0, 0, 38, 51, 66, 0, 0, 0, 171, 189, 206, 214, 0, 0, 47, 61, 75, 0, 0, 0, 192, 203, 196, 164, 0, 0, 56, 71, 90, 0, 0, 0, 200, 190, 153, 99, 0, 0, 65, 81, 106, 135, 166, 188, 185, 141, 90, 70, 0, 0, 74, 91, 118, 147, 173, 172, 132, 85, 63, 73, 0, 0, 83, 101, 129, 159, 184, 161, 86, 53, 69, 91, 0, 0, 90, 109, 138, 169, 195, 167, 84, 57, 82, 108, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            17, 24, 35, 47, 59, 71, 83, 95, 107, 117, 0, 0, 32, 36, 46, 60, 71, 82, 97, 108, 119, 131, 0, 0, 56, 59, 66, 74, 83, 98, 119, 131, 140, 149, 0, 0, 81, 86, 90, 0, 0, 0, 148, 158, 164, 166, 0, 0, 106, 111, 115, 0, 0, 0, 177, 181, 185, 186, 0, 0, 132, 135, 143, 0, 0, 0, 191, 193, 197, 201, 0, 0, 157, 163, 174, 193, 209, 207, 195, 193, 196, 194, 0, 0, 182, 185, 194, 210, 219, 215, 202, 197, 179, 139, 0, 0, 199, 181, 179, 208, 206, 181, 166, 162, 132, 73, 0, 0, 206, 151, 131, 183, 161, 98, 78, 78, 68, 39, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            46, 117, 192, 212, 204, 189, 174, 159, 143, 131, 0, 0, 41, 79, 140, 194, 208, 196, 181, 166, 150, 138, 0, 0, 40, 43, 79, 165, 212, 202, 189, 176, 161, 149, 0, 0, 48, 41, 48, 0, 0, 0, 197, 187, 172, 160, 0, 0, 59, 51, 44, 0, 0, 0, 206, 198, 184, 171, 0, 0, 71, 62, 53, 0, 0, 0, 202, 208, 195, 183, 0, 0, 82, 73, 61, 48, 38, 85, 171, 207, 204, 194, 0, 0, 93, 84, 70, 55, 42, 56, 109, 171, 206, 205, 0, 0, 105, 96, 81, 66, 51, 41, 58, 135, 208, 216, 0, 0, 114, 105, 90, 75, 60, 44, 52, 134, 215, 226, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 1, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 1, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        const GDAL_LANCZOS_12: [u8; 576] = [
            7, 20, 44, 62, 80, 99, 120, 137, 159, 180, 0, 0, 13, 25, 52, 73, 93, 112, 131, 149, 171, 188, 0, 0, 23, 38, 64, 85, 105, 127, 152, 168, 197, 227, 0, 0, 30, 51, 74, 0, 0, 0, 171, 178, 214, 255, 0, 0, 37, 62, 83, 0, 0, 0, 173, 225, 241, 157, 0, 0, 47, 69, 95, 0, 0, 0, 208, 238, 181, 44, 0, 0, 57, 76, 109, 137, 154, 202, 251, 156, 37, 47, 0, 0, 65, 83, 118, 142, 179, 190, 142, 45, 18, 75, 0, 0, 75, 94, 131, 155, 221, 184, 22, 1, 83, 104, 0, 0, 84, 104, 142, 168, 232, 202, 49, 22, 98, 125, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            6, 16, 30, 39, 51, 64, 77, 89, 103, 114, 0, 0, 24, 25, 39, 61, 72, 78, 94, 99, 111, 132, 0, 0, 56, 56, 65, 86, 89, 96, 124, 130, 137, 157, 0, 0, 79, 89, 100, 0, 0, 0, 149, 160, 169, 165, 0, 0, 103, 111, 117, 0, 0, 0, 182, 189, 193, 181, 0, 0, 129, 131, 135, 0, 0, 0, 193, 194, 202, 214, 0, 0, 156, 159, 171, 189, 209, 202, 177, 173, 199, 227, 0, 0, 174, 201, 225, 212, 235, 253, 224, 239, 215, 129, 0, 0, 213, 186, 181, 234, 235, 199, 182, 215, 161, 21, 0, 0, 255, 122, 53, 227, 178, 27, 30, 57, 50, 19, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 131, 255, 230, 191, 186, 170, 157, 139, 123, 0, 0, 19, 64, 160, 218, 219, 193, 178, 164, 147, 130, 0, 0, 51, 0, 15, 197, 255, 199, 191, 179, 160, 144, 0, 0, 56, 33, 19, 0, 0, 0, 200, 193, 170, 155, 0, 0, 64, 56, 40, 0, 0, 0, 208, 198, 182, 167, 0, 0, 76, 62, 49, 0, 0, 0, 228, 222, 191, 177, 0, 0, 87, 76, 59, 52, 0, 53, 228, 255, 198, 188, 0, 0, 97, 88, 68, 54, 26, 31, 103, 190, 221, 203, 0, 0, 110, 100, 81, 66, 61, 24, 0, 112, 249, 222, 0, 0, 122, 112, 93, 78, 70, 37, 4, 130, 255, 234, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 1, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 1, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        const GDAL_AVERAGE_12: [u8; 576] = [
            10, 24, 39, 68, 82, 97, 126, 141, 155, 184, 184, 0, 17, 32, 47, 78, 93, 108, 139, 154, 169, 200, 200, 0, 23, 39, 55, 87, 103, 119, 151, 167, 183, 215, 215, 0, 36, 53, 71, 0, 0, 0, 176, 194, 211, 246, 246, 0, 43, 61, 79, 0, 0, 0, 189, 207, 225, 142, 142, 0, 49, 68, 87, 0, 0, 0, 201, 220, 239, 37, 37, 0, 62, 82, 103, 144, 164, 185, 226, 126, 27, 68, 68, 0, 69, 90, 111, 154, 175, 196, 119, 80, 41, 84, 84, 0, 75, 97, 119, 163, 185, 207, 11, 33, 55, 99, 99, 0, 88, 111, 135, 182, 205, 229, 36, 60, 83, 130, 130, 0, 88, 111, 135, 182, 205, 229, 36, 60, 83, 130, 130, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            10, 19, 28, 46, 55, 64, 82, 91, 100, 118, 118, 0, 29, 34, 40, 65, 70, 76, 101, 107, 112, 137, 137, 0, 48, 50, 52, 84, 86, 88, 120, 122, 124, 156, 156, 0, 86, 95, 104, 0, 0, 0, 158, 167, 176, 166, 166, 0, 105, 110, 116, 0, 0, 0, 177, 183, 188, 185, 185, 0, 124, 126, 128, 0, 0, 0, 196, 198, 200, 204, 204, 0, 162, 171, 180, 198, 207, 216, 178, 187, 196, 214, 214, 0, 181, 186, 192, 217, 222, 228, 197, 203, 208, 113, 113, 0, 200, 202, 204, 236, 238, 240, 216, 218, 220, 12, 12, 0, 238, 127, 16, 246, 135, 24, 14, 23, 32, 22, 22, 0, 238, 127, 16, 246, 135, 24, 14, 23, 32, 22, 22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            20, 128, 237, 214, 203, 191, 168, 156, 145, 122, 122, 0, 29, 77, 126, 223, 211, 200, 177, 165, 154, 131, 131, 0, 37, 26, 14, 231, 220, 208, 185, 173, 162, 139, 139, 0, 54, 43, 31, 0, 0, 0, 202, 190, 179, 156, 156, 0, 63, 51, 40, 0, 0, 0, 211, 199, 188, 165, 165, 0, 71, 60, 48, 0, 0, 0, 219, 207, 196, 173, 173, 0, 88, 77, 65, 42, 31, 19, 236, 224, 213, 190, 190, 0, 97, 85, 74, 51, 39, 28, 125, 173, 222, 199, 199, 0, 105, 94, 82, 59, 48, 36, 13, 122, 230, 207, 207, 0, 122, 111, 99, 76, 65, 53, 30, 139, 247, 224, 224, 0, 122, 111, 99, 76, 65, 53, 30, 139, 247, 224, 224, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        const GDAL_BILINEAR_3: [u8; 36] = [
            53, 138, 190, 94, 159, 118, 131, 128, 91,
            61, 106, 143, 158, 191, 175, 167, 129, 71,
            102, 187, 154, 63, 138, 189, 87, 86, 204,
            255, 255, 255, 255, 255, 255, 255, 255, 255,
        ];
        #[rustfmt::skip]
        const GDAL_CUBIC_3: [u8; 36] = [
            42, 140, 203, 91, 167, 112, 136, 125, 77,
            49, 101, 145, 161, 201, 178, 178, 126, 53,
            100, 198, 147, 53, 139, 197, 89, 77, 222,
            255, 255, 255, 255, 255, 255, 255, 255, 255,
        ];
        #[rustfmt::skip]
        const GDAL_REPROJ_BILINEAR: [u8; 252] = [
            11, 36, 63, 89, 116, 142, 169, 186, 0, 25, 54, 79, 109, 143, 172, 202, 221, 0, 40, 71, 0, 0, 184, 202, 204, 181, 0, 55, 89, 0, 0, 206, 179, 107, 50, 0, 69, 106, 145, 184, 143, 74, 60, 85, 0, 84, 124, 166, 207, 107, 51, 93, 120, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            12, 27, 44, 60, 77, 93, 109, 120, 0, 55, 61, 78, 87, 113, 130, 144, 158, 0, 98, 110, 0, 0, 170, 177, 181, 178, 0, 141, 149, 0, 0, 195, 193, 202, 208, 0, 183, 192, 213, 226, 212, 204, 165, 101, 0, 226, 96, 205, 140, 84, 85, 62, 19, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            21, 196, 217, 199, 178, 157, 137, 123, 0, 40, 20, 175, 215, 195, 177, 156, 142, 0, 59, 39, 0, 0, 207, 196, 175, 161, 0, 78, 59, 0, 0, 179, 215, 194, 180, 0, 98, 78, 57, 36, 78, 167, 213, 200, 0, 117, 97, 76, 55, 34, 134, 232, 219, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 0, 15, 16, 64, 128, 192, 255, 255, 1, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];

        let src = make_byte_dataset(8, 8, GT, 3857, &[&SRC_R, &SRC_G, &SRC_B, &SRC_A], &["Red", "Green", "Blue", "Alpha"]);
        let base = WarpOptions { kernel_version: KernelVersion::Gdal313, grid_invariant: false, ..Default::default() };

        for (resampling, expected) in [
            (Resampling::Nearest, &GDAL_NEAR_12[..]),
            (Resampling::Bilinear, &GDAL_BILINEAR_12[..]),
            (Resampling::CubicSpline, &GDAL_CUBICSPLINE_12[..]),
            (Resampling::Lanczos, &GDAL_LANCZOS_12[..]),
            (Resampling::Average, &GDAL_AVERAGE_12[..]),
        ] {
            let o = WarpOptions { size: Some((12, 12)), resampling, ..base.clone() };
            let out = warp(&[&src], &o).unwrap();
            assert_eq!(as_u8(&out), expected, "upsample {resampling:?}");
            assert_eq!((1..=4).map(|b| out.band_color_interp(b)).collect::<Vec<_>>(), ["Red", "Green", "Blue", "Alpha"]);
            // Grid-invariant multi-chunk must match single-chunk byte-for-byte.
            let invariant = WarpOptions { grid_invariant: true, ..o };
            let whole_inv = warp(&[&src], &invariant).unwrap();
            let chunked = warp(&[&src], &WarpOptions { memory_limit: 512.0, ..invariant }).unwrap();
            assert_eq!(as_u8(&chunked), as_u8(&whole_inv), "chunked {resampling:?}");
        }

        // Downsampling (scale <= 0.5, general separable kernel) for bilinear & cubic.
        for (resampling, expected) in [(Resampling::Bilinear, &GDAL_BILINEAR_3[..]), (Resampling::Cubic, &GDAL_CUBIC_3[..])] {
            let o = WarpOptions { size: Some((3, 3)), resampling, ..base.clone() };
            let out = warp(&[&src], &o).unwrap();
            assert_eq!(as_u8(&out), expected, "downsample {resampling:?}");
        }

        // Reprojection EPSG:3857 -> EPSG:4326 matches GDAL 3.13.3 byte-for-byte.
        let reproj_opts =
            WarpOptions { dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()), resampling: Resampling::Bilinear, ..base.clone() };
        let reproj = warp(&[&src], &reproj_opts).unwrap();
        assert_eq!(as_u8(&reproj), &GDAL_REPROJ_BILINEAR[..]);

        // Windowed (`warp_lazy`) and streamed (`warp_to_path`) paths match in-memory `warp`.
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("rgba.tif");
        let dst_path = dir.path().join("warped.tif");
        crate::write_raster_dataset(&src, src_path.to_str().unwrap(), &Default::default()).unwrap();
        let mut lazy = crate::open_raster_lazy(src_path.to_str().unwrap()).unwrap();
        let lazy_out = warp_lazy(&mut lazy, &reproj_opts).unwrap();
        assert_eq!(as_u8(&lazy_out), &GDAL_REPROJ_BILINEAR[..]);
        warp_to_path(&[src_path.to_str().unwrap().into()], &reproj_opts, dst_path.to_str().unwrap(), &Default::default()).unwrap();
        let streamed = crate::open_raster(dst_path.to_str().unwrap()).unwrap();
        assert_eq!(as_u8(&streamed), &GDAL_REPROJ_BILINEAR[..]);
        assert_eq!((1..=4).map(|b| streamed.band_color_interp(b)).collect::<Vec<_>>(), ["Red", "Green", "Blue", "Alpha"]);

        // 10x10 -> 15x15 RGBA where 4x4 interior cubic differs from bilinear on 208 pixels.
        #[rustfmt::skip]
        const C10_R: [u8; 100] = [10, 40, 108, 214, 118, 60, 40, 58, 114, 208, 47, 77, 145, 11, 155, 97, 77, 95, 151, 245, 84, 114, 182, 48, 192, 134, 114, 132, 188, 42, 121, 151, 219, 85, 229, 171, 151, 169, 225, 79, 158, 188, 16, 122, 26, 208, 188, 206, 22, 116, 195, 225, 53, 159, 63, 245, 225, 243, 59, 153, 232, 22, 90, 196, 100, 42, 22, 40, 96, 190, 29, 59, 127, 233, 137, 79, 59, 250, 250, 227, 66, 96, 164, 30, 174, 116, 96, 250, 250, 24, 103, 133, 201, 67, 211, 153, 133, 151, 207, 61];
        #[rustfmt::skip]
        const C10_G: [u8; 100] = [10, 52, 94, 136, 178, 220, 22, 64, 106, 148, 40, 56, 124, 140, 208, 224, 52, 68, 136, 152, 104, 146, 136, 178, 32, 74, 64, 106, 200, 242, 202, 218, 234, 10, 130, 146, 162, 178, 58, 74, 94, 136, 178, 220, 158, 200, 242, 44, 190, 232, 20, 36, 104, 120, 84, 100, 168, 184, 116, 132, 220, 22, 12, 54, 44, 86, 76, 118, 76, 118, 214, 230, 246, 22, 38, 54, 70, 5, 5, 86, 242, 44, 86, 128, 170, 212, 14, 5, 5, 172, 64, 80, 148, 164, 232, 248, 76, 92, 192, 208];
        #[rustfmt::skip]
        const C10_B: [u8; 100] = [20, 239, 218, 197, 176, 155, 134, 113, 92, 71, 29, 248, 227, 206, 185, 164, 143, 122, 101, 80, 56, 35, 14, 233, 212, 191, 170, 149, 128, 107, 101, 80, 59, 38, 17, 236, 215, 194, 173, 152, 164, 143, 122, 101, 80, 59, 38, 17, 236, 215, 245, 224, 203, 182, 161, 140, 119, 98, 77, 56, 104, 83, 62, 41, 20, 239, 218, 197, 176, 155, 221, 200, 179, 158, 137, 116, 95, 250, 250, 32, 116, 95, 74, 53, 32, 11, 230, 250, 250, 167, 29, 248, 227, 206, 185, 164, 143, 122, 101, 80];
        #[rustfmt::skip]
        const C10_A: [u8; 100] = [255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 15, 16, 64, 128, 192, 255, 64, 128, 1, 0, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        #[rustfmt::skip]
        const GDAL_C10_BILINEAR_15: [u8; 900] = [10, 25, 51, 97, 161, 198, 134, 89, 57, 43, 49, 67, 105, 0, 0, 29, 44, 70, 115, 119, 117, 133, 108, 75, 62, 67, 86, 123, 0, 0, 53, 68, 95, 140, 84, 41, 137, 132, 100, 87, 92, 110, 148, 0, 0, 78, 93, 119, 165, 109, 66, 162, 157, 124, 111, 117, 135, 172, 0, 0, 103, 118, 144, 189, 133, 91, 187, 182, 149, 136, 141, 160, 197, 0, 0, 127, 142, 162, 180, 138, 109, 178, 186, 174, 161, 166, 178, 188, 0, 0, 152, 167, 160, 72, 83, 106, 69, 131, 198, 185, 191, 176, 80, 0, 0, 177, 192, 178, 63, 88, 124, 60, 136, 223, 210, 215, 194, 71, 0, 0, 201, 196, 169, 81, 112, 149, 85, 140, 208, 194, 200, 185, 89, 0, 0, 226, 141, 61, 79, 137, 174, 110, 85, 73, 59, 65, 77, 87, 0, 0, 131, 85, 52, 97, 162, 198, 134, 90, 57, 44, 0, 0, 0, 0, 0, 35, 50, 77, 122, 166, 190, 152, 114, 82, 69, 0, 0, 0, 0, 0, 60, 75, 101, 147, 111, 81, 151, 139, 106, 93, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 31, 59, 87, 115, 143, 171, 199, 187, 55, 43, 71, 99, 0, 0, 25, 40, 63, 100, 124, 147, 184, 208, 191, 68, 51, 75, 112, 0, 0, 51, 61, 80, 117, 136, 152, 173, 189, 175, 78, 64, 86, 135, 0, 0, 93, 112, 131, 133, 153, 153, 80, 80, 93, 68, 81, 115, 174, 0, 0, 153, 168, 183, 185, 139, 92, 83, 96, 110, 112, 127, 140, 131, 0, 0, 184, 194, 208, 221, 135, 60, 120, 145, 158, 172, 165, 143, 93, 0, 0, 112, 131, 156, 181, 186, 180, 159, 172, 197, 222, 148, 83, 151, 0, 0, 57, 72, 95, 132, 156, 162, 129, 136, 159, 196, 160, 120, 146, 0, 0, 53, 44, 43, 79, 99, 104, 83, 87, 107, 143, 163, 162, 120, 0, 0, 187, 105, 25, 27, 46, 63, 53, 70, 89, 91, 110, 121, 90, 0, 0, 217, 171, 127, 129, 83, 39, 41, 56, 70, 72, 0, 0, 0, 0, 0, 219, 209, 202, 216, 129, 43, 57, 70, 77, 64, 0, 0, 0, 0, 0, 237, 156, 81, 106, 112, 117, 142, 167, 159, 50, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 20, 130, 235, 221, 207, 193, 179, 166, 152, 138, 124, 110, 96, 0, 0, 25, 134, 240, 226, 212, 198, 184, 170, 156, 142, 128, 114, 100, 0, 0, 34, 123, 209, 195, 201, 207, 193, 179, 165, 151, 137, 123, 109, 0, 0, 51, 61, 67, 53, 139, 225, 211, 197, 183, 169, 155, 141, 127, 0, 0, 79, 68, 54, 40, 86, 132, 118, 164, 210, 196, 182, 168, 154, 0, 0, 112, 101, 87, 73, 59, 45, 31, 117, 203, 189, 175, 168, 180, 0, 0, 153, 143, 129, 115, 101, 87, 73, 79, 85, 71, 57, 76, 196, 0, 0, 205, 194, 180, 166, 152, 138, 124, 110, 96, 82, 68, 74, 140, 0, 0, 221, 211, 197, 183, 169, 155, 141, 147, 153, 139, 125, 111, 97, 0, 0, 128, 117, 103, 89, 75, 61, 47, 133, 219, 205, 191, 177, 163, 0, 0, 163, 152, 138, 124, 110, 96, 82, 128, 174, 160, 0, 0, 0, 0, 0, 203, 193, 179, 165, 151, 137, 123, 109, 102, 114, 0, 0, 0, 0, 0, 134, 123, 109, 95, 81, 67, 53, 39, 58, 178, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 64, 128, 128, 1, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        #[rustfmt::skip]
        const GDAL_C10_CUBIC_15: [u8; 900] = [10, 25, 51, 97, 161, 198, 134, 89, 57, 43, 49, 67, 105, 0, 0, 29, 44, 70, 115, 119, 117, 133, 108, 75, 62, 67, 86, 123, 0, 0, 53, 68, 95, 152, 72, 14, 144, 143, 97, 84, 87, 110, 148, 0, 0, 78, 93, 119, 176, 103, 49, 170, 167, 122, 109, 112, 135, 172, 0, 0, 103, 118, 146, 214, 136, 78, 209, 200, 146, 133, 136, 160, 197, 0, 0, 127, 142, 165, 198, 139, 99, 193, 200, 173, 158, 163, 178, 188, 0, 0, 152, 167, 165, 52, 73, 110, 49, 122, 208, 185, 199, 176, 80, 0, 0, 177, 192, 198, 37, 74, 132, 32, 130, 251, 225, 243, 194, 71, 0, 0, 201, 196, 184, 70, 109, 158, 73, 141, 208, 194, 200, 185, 89, 0, 0, 226, 141, 37, 71, 145, 185, 108, 75, 73, 59, 65, 77, 87, 0, 0, 131, 85, 28, 90, 181, 224, 137, 76, 57, 44, 0, 0, 0, 0, 0, 35, 50, 77, 122, 166, 190, 152, 114, 82, 69, 0, 0, 0, 0, 0, 60, 75, 101, 147, 111, 81, 151, 139, 106, 93, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 31, 59, 87, 115, 143, 171, 199, 187, 55, 43, 71, 99, 0, 0, 25, 40, 63, 100, 124, 147, 184, 208, 191, 68, 51, 75, 112, 0, 0, 51, 61, 74, 118, 138, 153, 182, 208, 188, 71, 49, 86, 135, 0, 0, 93, 112, 133, 127, 165, 170, 62, 61, 86, 59, 69, 115, 174, 0, 0, 153, 168, 195, 196, 137, 75, 67, 81, 100, 105, 133, 140, 131, 0, 0, 184, 194, 219, 244, 124, 28, 123, 155, 161, 177, 179, 143, 93, 0, 0, 112, 131, 159, 186, 199, 194, 162, 175, 209, 244, 140, 83, 151, 0, 0, 57, 72, 91, 134, 173, 182, 132, 132, 165, 215, 163, 120, 146, 0, 0, 53, 44, 32, 77, 102, 104, 78, 78, 107, 143, 163, 162, 120, 0, 0, 187, 105, 0, 4, 36, 64, 48, 68, 89, 91, 110, 121, 90, 0, 0, 217, 171, 132, 139, 80, 21, 27, 44, 70, 72, 0, 0, 0, 0, 0, 219, 209, 202, 216, 129, 43, 57, 70, 77, 64, 0, 0, 0, 0, 0, 237, 156, 81, 106, 112, 117, 142, 167, 159, 50, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 20, 130, 235, 221, 207, 193, 179, 166, 152, 138, 124, 110, 96, 0, 0, 25, 134, 240, 226, 212, 198, 184, 170, 156, 142, 128, 114, 100, 0, 0, 34, 123, 231, 205, 207, 210, 195, 179, 164, 150, 136, 123, 109, 0, 0, 51, 61, 54, 28, 139, 251, 227, 203, 181, 168, 154, 141, 127, 0, 0, 79, 68, 34, 15, 76, 136, 109, 169, 231, 210, 196, 168, 154, 0, 0, 112, 101, 86, 73, 51, 26, 3, 114, 226, 201, 183, 168, 180, 0, 0, 153, 143, 128, 114, 98, 82, 67, 71, 74, 59, 31, 76, 196, 0, 0, 205, 194, 193, 179, 165, 151, 138, 108, 77, 64, 42, 74, 140, 0, 0, 221, 211, 207, 193, 179, 164, 149, 153, 153, 139, 125, 111, 97, 0, 0, 128, 117, 91, 77, 63, 46, 22, 133, 219, 205, 191, 177, 163, 0, 0, 163, 152, 136, 122, 108, 92, 72, 134, 174, 160, 0, 0, 0, 0, 0, 203, 193, 179, 165, 151, 137, 123, 109, 102, 114, 0, 0, 0, 0, 0, 134, 123, 109, 95, 81, 67, 53, 39, 58, 178, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 15, 16, 16, 64, 128, 128, 192, 255, 255, 64, 128, 128, 1, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let src10 = make_byte_dataset(10, 10, GT, 3857, &[&C10_R, &C10_G, &C10_B, &C10_A], &["Red", "Green", "Blue", "Alpha"]);
        let bil15 = warp(&[&src10], &WarpOptions { size: Some((15, 15)), resampling: Resampling::Bilinear, ..base.clone() }).unwrap();
        let cub15 = warp(&[&src10], &WarpOptions { size: Some((15, 15)), resampling: Resampling::Cubic, ..base }).unwrap();
        assert_eq!(as_u8(&bil15), &GDAL_C10_BILINEAR_15[..]);
        assert_eq!(as_u8(&cub15), &GDAL_C10_CUBIC_15[..]);
        assert_ne!(as_u8(&bil15), as_u8(&cub15));
    }

    /// Reference: GDAL 3.13.3. Covers `AlphaBand::None` (`-nosrcalpha`), `AlphaBand::Last`
    /// (`-dstalpha` on RGB and `-srcalpha` on untagged RGB), explicit `AlphaBand::Band`,
    /// multi-source Porter-Duff compositing (`warp` and `warp_onto`), `dst_nodata` interaction,
    /// non-alpha invariance, and invalid alpha band errors.
    #[test]
    fn alpha_band_options_compositing_and_validation() {
        const GT: [f64; 6] = [-9_462_000.0, 100.0, 0.0, 4_300_000.0, 0.0, -100.0];
        const SRC_R: [u8; 64] = [
            10, 39, 68, 97, 126, 155, 184, 213, 23, 55, 87, 119, 151, 183, 215, 247, 36, 71, 250, 250, 176, 211, 246, 41, 49, 87, 250, 250,
            201, 239, 37, 75, 62, 103, 144, 185, 226, 27, 68, 109, 75, 119, 163, 207, 11, 55, 99, 143, 88, 135, 182, 229, 36, 83, 130, 177,
            101, 151, 201, 11, 61, 111, 161, 211,
        ];
        const SRC_G: [u8; 64] = [
            10, 28, 46, 64, 82, 100, 118, 136, 48, 52, 84, 88, 120, 124, 156, 160, 86, 104, 5, 5, 158, 176, 166, 184, 124, 128, 5, 5, 196,
            200, 204, 208, 162, 180, 198, 216, 178, 196, 214, 232, 200, 204, 236, 240, 216, 220, 12, 16, 238, 16, 246, 24, 14, 32, 22, 40,
            36, 40, 44, 48, 52, 56, 60, 64,
        ];
        const SRC_B: [u8; 64] = [
            20, 237, 214, 191, 168, 145, 122, 99, 37, 14, 231, 208, 185, 162, 139, 116, 54, 31, 250, 250, 202, 179, 156, 133, 71, 48, 250,
            250, 219, 196, 173, 150, 88, 65, 42, 19, 236, 213, 190, 167, 105, 82, 59, 36, 13, 230, 207, 184, 122, 99, 76, 53, 30, 247, 224,
            201, 139, 116, 93, 70, 47, 24, 241, 218,
        ];
        const SRC_A: [u8; 64] = [
            255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 0, 0, 255, 255, 255, 0, 255, 255, 0, 0,
            255, 255, 255, 0, 255, 255, 255, 255, 255, 255, 255, 0, 15, 16, 64, 128, 192, 255, 1, 0, 255, 255, 255, 255, 255, 255, 255, 0,
            0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        const GDAL_NOSRCALPHA_12: [u8; 576] = [
            10, 25, 44, 63, 83, 102, 121, 140, 160, 179, 198, 213, 17, 32, 52, 72, 93, 113, 133, 154, 174, 194, 215, 230, 25, 41, 67, 105, 128, 143, 153, 171, 193, 215, 216, 213, 34, 51, 94, 197, 225, 219, 181, 189, 212, 235, 158, 75, 43, 61, 108, 222, 250, 240, 199, 207, 211, 155, 100, 58, 51, 70, 113, 209, 236, 233, 211, 204, 177, 69, 61, 81, 60, 80, 111, 151, 179, 200, 217, 142, 62, 63, 83, 103, 69, 90, 118, 146, 175, 183, 131, 80, 48, 76, 105, 126, 77, 99, 129, 159, 188, 178, 48, 37, 67, 97, 126, 149, 86, 109, 140, 171, 202, 193, 64, 55, 86, 117, 148, 171, 95, 119, 151, 183, 156, 108, 60, 73, 105, 137, 170, 194, 101, 126, 159, 193, 106, 19, 53, 86, 119, 153, 186, 211,
            10, 19, 31, 43, 55, 67, 79, 91, 103, 115, 127, 136, 29, 35, 44, 61, 71, 80, 97, 106, 116, 133, 142, 148, 54, 58, 62, 69, 72, 83, 118, 130, 137, 153, 161, 164, 80, 87, 82, 31, 19, 41, 130, 159, 167, 165, 172, 180, 105, 111, 97, 23, 5, 34, 148, 182, 188, 186, 190, 196, 130, 134, 120, 54, 39, 66, 168, 196, 200, 205, 209, 212, 156, 163, 170, 167, 173, 181, 181, 189, 199, 210, 220, 228, 181, 187, 196, 213, 223, 223, 202, 202, 192, 129, 118, 124, 206, 189, 183, 227, 221, 200, 186, 185, 160, 43, 17, 20, 232, 139, 80, 212, 152, 58, 50, 56, 56, 28, 28, 36, 137, 82, 48, 126, 90, 35, 34, 38, 44, 42, 46, 52, 36, 38, 41, 43, 46, 49, 51, 54, 57, 59, 62, 64,
            20, 129, 233, 218, 202, 187, 172, 157, 141, 126, 111, 99, 29, 77, 142, 206, 211, 196, 180, 165, 150, 134, 119, 108, 40, 28, 53, 198, 225, 210, 192, 176, 161, 146, 130, 119, 51, 40, 65, 210, 245, 236, 206, 188, 172, 157, 142, 130, 63, 51, 75, 215, 250, 243, 217, 199, 184, 168, 153, 142, 74, 62, 78, 188, 213, 213, 220, 210, 195, 180, 164, 153, 85, 74, 65, 74, 67, 87, 204, 222, 206, 191, 176, 164, 97, 85, 70, 54, 39, 44, 108, 173, 218, 202, 187, 176, 108, 96, 81, 66, 50, 35, 20, 124, 229, 214, 198, 187, 119, 108, 92, 77, 62, 46, 31, 136, 240, 225, 210, 198, 131, 119, 104, 88, 73, 58, 42, 87, 152, 216, 221, 210, 139, 127, 112, 97, 81, 66, 51, 36, 60, 205, 230, 218,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 128, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 128, 0, 255, 255, 248, 220, 212, 220, 248, 255, 255, 255, 128, 0, 255, 255, 220, 78, 43, 78, 220, 255, 255, 255, 128, 0, 255, 255, 212, 42, 0, 43, 212, 255, 255, 255, 128, 0, 255, 255, 220, 78, 43, 78, 220, 255, 255, 255, 128, 0, 255, 255, 248, 220, 212, 220, 248, 255, 255, 255, 128, 0, 135, 135, 140, 156, 176, 197, 218, 239, 234, 149, 64, 0, 55, 55, 63, 89, 123, 158, 194, 229, 220, 79, 22, 0, 215, 215, 216, 222, 228, 236, 243, 250, 248, 220, 106, 0, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 64, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        const GDAL_RGB_DSTALPHA_REPROJ: [u8; 252] = [
            11, 36, 63, 89, 116, 142, 169, 195, 215, 25, 54, 104, 135, 151, 172, 202, 217, 209, 40, 71, 211, 250, 211, 202, 204, 139, 52, 55, 89, 179, 216, 216, 179, 107, 63, 90, 69, 106, 145, 184, 143, 74, 60, 99, 128, 84, 124, 166, 207, 107, 51, 93, 135, 166, 98, 141, 186, 99, 55, 81, 126, 171, 204,
            12, 27, 44, 60, 77, 93, 109, 126, 137, 55, 61, 68, 72, 105, 130, 144, 160, 164, 98, 110, 29, 5, 103, 177, 181, 182, 191, 141, 149, 103, 94, 151, 193, 202, 212, 218, 183, 192, 213, 226, 212, 204, 165, 104, 111, 226, 96, 205, 140, 84, 85, 62, 23, 32, 75, 41, 72, 56, 44, 48, 52, 55, 59,
            21, 196, 217, 199, 178, 157, 137, 116, 100, 40, 20, 185, 222, 199, 177, 156, 135, 119, 59, 39, 202, 250, 225, 196, 175, 154, 138, 78, 59, 136, 153, 195, 215, 194, 173, 157, 98, 78, 57, 36, 78, 167, 213, 192, 177, 117, 97, 76, 55, 34, 134, 232, 211, 196, 136, 116, 95, 74, 53, 55, 137, 230, 215,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
        ];
        #[rustfmt::skip]
        const SRC2_A: [u8; 64] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 255, 255, 128, 128, 128, 128, 128, 128, 255, 255, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128];
        #[rustfmt::skip]
        const GDAL_COMP_BILINEAR_12: [u8; 576] = [
            10, 25, 44, 63, 83, 102, 121, 140, 160, 179, 0, 0, 17, 32, 52, 72, 93, 113, 133, 154, 174, 194, 0, 0, 25, 41, 62, 81, 103, 126, 150, 171, 193, 215, 0, 0, 34, 51, 69, 0, 0, 0, 170, 189, 212, 235, 0, 0, 125, 124, 110, 32, 5, 13, 117, 121, 130, 170, 199, 180, 128, 128, 116, 46, 19, 22, 113, 114, 121, 129, 194, 174, 128, 128, 126, 120, 120, 114, 65, 115, 173, 137, 172, 152, 180, 161, 136, 116, 112, 101, 124, 175, 194, 178, 150, 129, 172, 152, 126, 109, 107, 105, 188, 203, 170, 158, 129, 106, 128, 128, 127, 127, 127, 125, 136, 140, 133, 128, 107, 84, 161, 136, 104, 72, 99, 147, 195, 182, 150, 118, 85, 61, 154, 129, 96, 62, 149, 236, 202, 169, 136, 102, 69, 44,
            10, 19, 31, 43, 55, 67, 79, 91, 103, 115, 0, 0, 29, 35, 44, 61, 71, 80, 97, 106, 116, 133, 0, 0, 54, 58, 64, 79, 86, 95, 121, 130, 137, 153, 0, 0, 80, 87, 95, 0, 0, 0, 150, 159, 167, 165, 0, 0, 118, 120, 132, 230, 250, 218, 134, 119, 121, 119, 49, 47, 127, 128, 137, 201, 216, 189, 133, 116, 117, 125, 46, 43, 128, 127, 130, 140, 144, 132, 91, 76, 78, 116, 35, 27, 80, 75, 67, 76, 96, 82, 62, 53, 74, 126, 137, 131, 57, 73, 78, 68, 96, 94, 83, 79, 105, 212, 238, 235, 127, 127, 128, 127, 127, 130, 139, 140, 138, 131, 227, 219, 118, 173, 207, 129, 165, 220, 221, 217, 211, 213, 209, 203, 219, 217, 214, 212, 209, 206, 204, 201, 198, 196, 193, 191,
            20, 129, 233, 218, 202, 187, 172, 157, 141, 126, 0, 0, 29, 77, 142, 206, 211, 196, 180, 165, 150, 134, 0, 0, 40, 28, 47, 190, 219, 204, 191, 176, 161, 146, 0, 0, 51, 40, 35, 0, 0, 0, 199, 188, 172, 157, 0, 0, 124, 124, 107, 39, 5, 10, 121, 123, 123, 123, 93, 105, 128, 128, 114, 67, 42, 42, 112, 113, 118, 126, 91, 102, 128, 128, 125, 114, 109, 122, 74, 49, 73, 118, 79, 91, 155, 165, 179, 171, 157, 167, 144, 82, 52, 53, 68, 80, 145, 155, 169, 165, 153, 169, 210, 130, 57, 42, 57, 68, 127, 128, 127, 128, 128, 130, 141, 126, 111, 124, 45, 57, 125, 136, 151, 167, 182, 197, 213, 168, 103, 39, 34, 46, 116, 128, 143, 158, 174, 189, 204, 219, 195, 50, 25, 37,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 255, 255, 128, 128, 128, 255, 255, 255, 255, 128, 128, 255, 255, 255, 128, 128, 128, 255, 255, 255, 255, 128, 128, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 128, 128, 135, 136, 136, 159, 191, 191, 255, 255, 255, 128, 128, 128, 135, 136, 136, 159, 191, 191, 255, 255, 255, 128, 128, 128, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128,
        ];

        let src_rgba = make_byte_dataset(8, 8, GT, 3857, &[&SRC_R, &SRC_G, &SRC_B, &SRC_A], &["Red", "Green", "Blue", "Alpha"]);
        let src_rgb = make_byte_dataset(8, 8, GT, 3857, &[&SRC_R, &SRC_G, &SRC_B], &["Red", "Green", "Blue"]);
        let base = WarpOptions { kernel_version: KernelVersion::Gdal313, grid_invariant: false, ..Default::default() };

        // 1. Explicit opt-out (`AlphaBand::None`, matching `-nosrcalpha`).
        let no_alpha = warp(
            &[&src_rgba],
            &WarpOptions { size: Some((12, 12)), resampling: Resampling::Bilinear, src_alpha: AlphaBand::None, ..base.clone() },
        )
        .unwrap();
        assert_eq!(as_u8(&no_alpha), &GDAL_NOSRCALPHA_12[..]);

        // 2. Adding destination alpha (`AlphaBand::Last`, matching `-dstalpha`) to 3-band RGB.
        let rgb_da = warp(
            &[&src_rgb],
            &WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                resampling: Resampling::Bilinear,
                dst_alpha: AlphaBand::Last,
                ..base.clone()
            },
        )
        .unwrap();
        assert_eq!(rgb_da.raster.bands, 4);
        assert_eq!(rgb_da.band_color_interp(4), "Alpha");
        assert_eq!(as_u8(&rgb_da), &GDAL_RGB_DSTALPHA_REPROJ[..]);

        // 3. Source alpha without destination alpha drops the alpha band and blends onto opaque background.
        let src_only = warp(
            &[&src_rgb],
            &WarpOptions { size: Some((12, 12)), resampling: Resampling::Bilinear, src_alpha: AlphaBand::Last, ..base.clone() },
        )
        .unwrap();
        assert_eq!(src_only.raster.bands, 2);

        // 4. Multi-source Porter-Duff compositing via `warp(&[&s1, &s2])` and `warp_onto`.
        let r2: Vec<u8> = SRC_R.iter().map(|v| 255 - v).collect();
        let g2: Vec<u8> = SRC_G.iter().map(|v| 255 - v).collect();
        let b2: Vec<u8> = SRC_B.iter().map(|v| 255 - v).collect();
        let src2 = make_byte_dataset(8, 8, GT, 3857, &[&r2, &g2, &b2, &SRC2_A], &["Red", "Green", "Blue", "Alpha"]);
        let comp_opts = WarpOptions { size: Some((12, 12)), resampling: Resampling::Bilinear, ..base.clone() };
        let comp = warp(&[&src_rgba, &src2], &comp_opts).unwrap();
        assert_eq!(as_u8(&comp), &GDAL_COMP_BILINEAR_12[..]);
        let after_s1 = warp(&[&src_rgba], &comp_opts).unwrap();
        let onto = warp_onto(&[&src2], &comp_opts, &after_s1.raster.data).unwrap();
        assert_eq!(as_u8(&onto), &GDAL_COMP_BILINEAR_12[..]);

        // 5. Explicit 1-based band index for non-last alpha band (band 2 of 4).
        let mid_alpha = make_byte_dataset(8, 8, GT, 3857, &[&SRC_R, &SRC_A, &SRC_G, &SRC_B], &["Red", "Alpha", "Green", "Blue"]);
        // Auto only detects the last band, so mid-band alpha is ignored by default.
        let mid_auto = warp(&[&mid_alpha], &comp_opts).unwrap();
        let mid_none = warp(&[&mid_alpha], &WarpOptions { src_alpha: AlphaBand::None, ..comp_opts.clone() }).unwrap();
        assert_eq!(as_u8(&mid_auto), as_u8(&mid_none));
        // Explicit Band(2) treats band 2 as alpha and preserves the same data bands as RGBA.
        let mid_explicit =
            warp(&[&mid_alpha], &WarpOptions { src_alpha: AlphaBand::Band(2), dst_alpha: AlphaBand::Band(2), ..comp_opts.clone() })
                .unwrap();
        let rgba_ref = warp(&[&src_rgba], &comp_opts).unwrap();
        let n = 12 * 12;
        assert_eq!(&as_u8(&mid_explicit)[0..n], &as_u8(&rgba_ref)[0..n]);
        assert_eq!(&as_u8(&mid_explicit)[n..2 * n], &as_u8(&rgba_ref)[3 * n..4 * n]);
        assert_eq!(&as_u8(&mid_explicit)[2 * n..3 * n], &as_u8(&rgba_ref)[n..2 * n]);
        assert_eq!(&as_u8(&mid_explicit)[3 * n..4 * n], &as_u8(&rgba_ref)[2 * n..3 * n]);

        // 6. Rasters without an alpha band (untagged 4-band and 1-band tagged Alpha) are unchanged.
        let untagged = make_byte_dataset(8, 8, GT, 3857, &[&SRC_R, &SRC_G, &SRC_B, &SRC_A], &["Undefined"; 4]);
        assert_eq!(
            as_u8(&warp(&[&untagged], &comp_opts).unwrap()),
            as_u8(
                &warp(&[&untagged], &WarpOptions { src_alpha: AlphaBand::None, dst_alpha: AlphaBand::None, ..comp_opts.clone() }).unwrap()
            ),
        );
        let one_alpha = make_byte_dataset(8, 8, GT, 3857, &[&SRC_A], &["Alpha"]);
        assert_eq!(
            as_u8(&warp(&[&one_alpha], &comp_opts).unwrap()),
            as_u8(&warp(&[&one_alpha], &WarpOptions { src_alpha: AlphaBand::None, dst_alpha: AlphaBand::None, ..comp_opts }).unwrap()),
        );

        // 7. Invalid alpha band indices return errors.
        assert!(warp(&[&src_rgba], &WarpOptions { src_alpha: AlphaBand::Band(0), ..Default::default() }).is_err());
        assert!(warp(&[&src_rgba], &WarpOptions { src_alpha: AlphaBand::Band(5), ..Default::default() }).is_err());
        assert!(warp(&[&one_alpha], &WarpOptions { src_alpha: AlphaBand::Last, ..Default::default() }).is_err());
        assert!(warp(&[&src_rgba], &WarpOptions { dst_alpha: AlphaBand::Band(5), ..Default::default() }).is_err());
    }

    /// Reference: GDAL 3.13.3. Float32/Float64 alpha bands default to `SRC_ALPHA_MAX = DST_ALPHA_MAX = 255`.
    #[test]
    fn float_rgba_alpha_uses_gdal_255_scale() {
        let gt = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let make_f32 = |bands: &[&[f32]], interps: &[&str]| {
            let data: Vec<f32> = bands.iter().flat_map(|b| b.iter().copied()).collect();
            let grid = Grid { width: 2, height: 2, geo_transform: gt };
            let mut ds = output_dataset(grid, RasterData::F32(data), bands.len(), None, &srs).unwrap();
            ds.band_metadata =
                interps.iter().map(|&ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() }).collect();
            ds
        };
        fn as_f32(ds: &RasterDataset) -> &[f32] {
            match &ds.raster.data {
                RasterData::F32(v) => v.as_slice(),
                other => panic!("expected F32, got {:?}", other.data_type()),
            }
        }

        // 1-band Float32 + dst_alpha=Last writes 255.0 in the alpha band.
        let one = make_f32(&[&[42.0; 4]], &["Gray"]);
        let out_da = warp(&[&one], &WarpOptions { dst_alpha: AlphaBand::Last, ..Default::default() }).unwrap();
        assert_eq!(out_da.raster.bands, 2);
        assert_eq!(&as_f32(&out_da)[0..4], &[42.0; 4]);
        assert_eq!(&as_f32(&out_da)[4..8], &[255.0; 4]);

        // Float32 RGBA partial compositing scales alpha on 0..255, matching GDAL 3.13.3.
        let bg = make_f32(&[&[0.0; 4], &[0.0; 4], &[0.0; 4], &[255.0; 4]], &["Red", "Green", "Blue", "Alpha"]);
        let fg = make_f32(&[&[200.0; 4], &[0.0; 4], &[0.0; 4], &[128.0, 1.0, 0.5, 255.0]], &["Red", "Green", "Blue", "Alpha"]);
        let comp = warp(&[&bg, &fg], &WarpOptions { resampling: Resampling::Nearest, ..Default::default() }).unwrap();
        let vals = as_f32(&comp);
        let expected_b0 = [200.0 * 128.0 / 255.0, 200.0 * 1.0 / 255.0, 200.0 * 0.5 / 255.0, 200.0];
        for (got, exp) in vals[0..4].iter().zip(expected_b0) {
            assert!((got - exp).abs() < 1e-4, "got {got}, expected {exp}");
        }
        assert_eq!(&vals[12..16], &[255.0; 4]);
    }

    /// Reference: GDAL 3.13.3. Packed `NBITS` alpha bands (e.g., `UInt16` with `NBITS=12`) scale
    /// full opacity to `2^NBITS - 1` (`4095`), not the full container width (`65535`).
    #[test]
    fn uint16_nbits12_alpha_scales_to_4095() {
        let gt = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let make_u16_12 = |b0: &[u16; 4], alpha: &[u16; 4]| {
            let mut data = Vec::with_capacity(16);
            data.extend_from_slice(b0);
            data.extend_from_slice(&[0u16; 4]);
            data.extend_from_slice(&[0u16; 4]);
            data.extend_from_slice(alpha);
            let grid = Grid { width: 2, height: 2, geo_transform: gt };
            let mut ds = output_dataset(grid, RasterData::U16(data), 4, None, &srs).unwrap();
            ds.band_metadata = ["Red", "Green", "Blue", "Alpha"]
                .into_iter()
                .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
                .collect();
            ds.set_sample_bits(12);
            ds
        };
        fn as_u16(ds: &RasterDataset) -> &[u16] {
            match &ds.raster.data {
                RasterData::U16(v) => v.as_slice(),
                other => panic!("expected U16, got {:?}", other.data_type()),
            }
        }

        let bg = make_u16_12(&[1000; 4], &[4095; 4]);
        let fg = make_u16_12(&[3000; 4], &[4095, 2048, 0, 4095]);

        // Single warp without destination NBITS writes full 16-bit alpha (GDAL 3.13.3: 65535, 32775, 0, 65535).
        let single = warp(&[&fg], &WarpOptions { resampling: Resampling::Nearest, ..Default::default() }).unwrap();
        assert_eq!(&as_u16(&single)[0..4], &[3000, 3000, 0, 3000]);
        assert_eq!(&as_u16(&single)[12..16], &[65535, 32775, 0, 65535]);

        // Mosaic blends at 4095 full opacity: alpha=4095 replaces, alpha=2048 blends to 2000, alpha=0 keeps bg.
        let mosaic = warp(&[&bg, &fg], &WarpOptions { resampling: Resampling::Nearest, ..Default::default() }).unwrap();
        assert_eq!(&as_u16(&mosaic)[0..4], &[3000, 2000, 1000, 3000]);
        assert_eq!(&as_u16(&mosaic)[12..16], &[65535; 4]);

        // Streaming `warp_to_path` with `NBITS=12` preserves 12-bit destination alpha (4095, 2048, 0, 4095).
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("fg12.tif");
        let dst_path = dir.path().join("dst12.tif");
        let nbits_opts = crate::RasterWriteOptions { creation_options: vec![("NBITS".into(), "12".into())], ..Default::default() };
        crate::write_raster_dataset(&fg, src_path.to_str().unwrap(), &nbits_opts).unwrap();
        warp_to_path(
            &[src_path.to_string_lossy().into_owned()],
            &WarpOptions { resampling: Resampling::Nearest, ..Default::default() },
            dst_path.to_str().unwrap(),
            &nbits_opts,
        )
        .unwrap();
        let read_back = crate::open_raster(dst_path.to_str().unwrap()).unwrap();
        assert_eq!(&as_u16(&read_back)[0..4], &[3000, 3000, 0, 3000]);
        assert_eq!(&as_u16(&read_back)[12..16], &[4095, 2048, 0, 4095]);
    }

    /// Reference: GDAL 3.13.3. Mosaic sources resolve `Auto` alpha individually before checking
    /// compatibility, rejecting an RGBA tile paired with an untagged 4-data-band tile.
    #[test]
    fn mosaic_rejects_incompatible_auto_alpha_layouts() {
        let gt1 = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let gt2 = [2.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let rgba1 = make_byte_dataset(2, 2, gt1, 3857, &[&[200; 4], &[150; 4], &[100; 4], &[255; 4]], &["Red", "Green", "Blue", "Alpha"]);
        let rgba2 = make_byte_dataset(2, 2, gt2, 3857, &[&[50; 4], &[60; 4], &[70; 4], &[255; 4]], &["Red", "Green", "Blue", "Alpha"]);
        let four_data = make_byte_dataset(2, 2, gt2, 3857, &[&[100; 4], &[100; 4], &[100; 4], &[0; 4]], &["Undefined"; 4]);

        // Matching RGBA tiles remain valid.
        let ok = warp(&[&rgba1, &rgba2], &WarpOptions::default()).unwrap();
        assert_eq!(ok.raster.bands, 4);
        assert_eq!((ok.raster.cols, ok.raster.rows), (4, 2));

        // RGBA + 4-band untagged (either order) fails closed under Auto.
        assert!(warp(&[&rgba1, &four_data], &WarpOptions::default()).is_err());
        assert!(warp(&[&four_data, &rgba1], &WarpOptions::default()).is_err());

        // Explicit opt-out treats both as 4 data bands.
        let explicit_none = warp(&[&rgba1, &four_data], &WarpOptions { src_alpha: AlphaBand::None, ..Default::default() }).unwrap();
        assert_eq!(explicit_none.raster.bands, 4);
    }

    /// Reference: GDAL 3.13.3 (`alg/gdalwarpoperation.cpp`). `UNIFIED_SRC_NODATA=NO` allows
    /// per-band resampling to use valid neighboring taps when source alpha is opaque at the center,
    /// while still skipping pixels whose source alpha is transparent.
    #[test]
    fn unified_src_nodata_no_honored_with_source_alpha() {
        let gt = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let mut b0 = [99u8; 16];
        let mut b1 = [99u8; 16];
        for r in 0..4 {
            for c in 2..4 {
                b0[r * 4 + c] = 100;
                b1[r * 4 + c] = 200;
            }
        }
        let opaque_a = [255u8; 16];
        let mut transparent_left_a = [255u8; 16];
        for r in 0..4 {
            transparent_left_a[r * 4] = 0;
            transparent_left_a[r * 4 + 1] = 0;
        }
        let make = |a: &[u8; 16]| {
            let mut ds = make_byte_dataset(4, 4, gt, 3857, &[&b0, &b1, a], &["Gray", "Undefined", "Alpha"]);
            ds.band_nodata = vec![Some(99.0), Some(99.0), None];
            ds.raster.nodata = 99.0;
            ds.has_nodata = true;
            ds
        };

        let opts = |unified: bool| WarpOptions {
            resampling: Resampling::Bilinear,
            extent: Some((1.25, -2.0, 2.25, -1.0)),
            size: Some((1, 1)),
            unified_src_nodata: Some(unified),
            kernel_version: KernelVersion::Gdal313,
            grid_invariant: false,
            ..Default::default()
        };

        let src_opaque = make(&opaque_a);
        assert_eq!(as_u8(&warp(&[&src_opaque], &opts(false)).unwrap()), &[100, 200, 255]);
        assert_eq!(as_u8(&warp(&[&src_opaque], &opts(true)).unwrap()), &[0, 0, 0]);

        let src_transparent = make(&transparent_left_a);
        assert_eq!(as_u8(&warp(&[&src_transparent], &opts(false)).unwrap()), &[0, 0, 0]);
        assert_eq!(as_u8(&warp(&[&src_transparent], &opts(true)).unwrap()), &[0, 0, 0]);
    }

    /// Reference: GDAL 3.13.3 (`apps/gdalwarp_lib.cpp`). Adding a destination alpha band to a
    /// single-band Byte palette raster preserves its color table on the surviving palette band.
    #[test]
    fn dst_alpha_preserves_palette_color_table() {
        let gt = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let mut src = make_byte_dataset(2, 2, gt, 3857, &[&[0, 1, 1, 0]], &["Palette"]);
        src.color_table = vec![[10, 20, 30, 255], [200, 100, 50, 255]];

        let out_last = warp(&[&src], &WarpOptions { dst_alpha: AlphaBand::Last, ..Default::default() }).unwrap();
        assert_eq!(out_last.raster.bands, 2);
        assert_eq!(out_last.color_table, src.color_table);
        assert_eq!(out_last.band_color_interp(1), "Palette");
        assert_eq!(out_last.band_color_interp(2), "Alpha");

        let out_first = warp(&[&src], &WarpOptions { dst_alpha: AlphaBand::Band(1), ..Default::default() }).unwrap();
        assert_eq!(out_first.raster.bands, 2);
        assert_eq!(out_first.color_table, src.color_table);
        assert_eq!(out_first.band_color_interp(1), "Alpha");
        assert_eq!(out_first.band_color_interp(2), "Palette");
    }

    /// Reference: GDAL 3.13.3 (`alg/gdalwarpkernel.cpp`). The source-center density test uses
    /// `1e-9` so a low-density center still reaches the resampling kernel, while `0.0001` gates
    /// data writes and destination-density overlay separately.
    #[test]
    fn center_density_uses_1e9_threshold_before_write_threshold() {
        let gt = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let make = |left_alpha: f32| {
            let mut b0 = [100.0f32; 16];
            let mut a = [left_alpha; 16];
            for r in 0..4 {
                for c in 2..4 {
                    b0[r * 4 + c] = 200.0;
                    a[r * 4 + c] = 255.0;
                }
            }
            let mut data = Vec::with_capacity(32);
            data.extend_from_slice(&b0);
            data.extend_from_slice(&a);
            let grid = Grid { width: 4, height: 4, geo_transform: gt };
            let mut ds = output_dataset(grid, RasterData::F32(data), 2, None, &srs).unwrap();
            ds.band_metadata = ["Gray", "Alpha"]
                .into_iter()
                .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
                .collect();
            ds
        };
        fn as_f32(ds: &RasterDataset) -> &[f32] {
            match &ds.raster.data {
                RasterData::F32(v) => v.as_slice(),
                other => panic!("expected F32, got {:?}", other.data_type()),
            }
        }

        let bil_opts = WarpOptions {
            resampling: Resampling::Bilinear,
            extent: Some((1.375, -2.0, 2.375, -1.0)),
            size: Some((1, 1)),
            kernel_version: KernelVersion::Gdal313,
            grid_invariant: false,
            ..Default::default()
        };
        // Center density 0.01/255 ≈ 3.92e-5 >= 1e-9 reaches bilinear (writing 137.5) while staying
        // below 0.0001 at destination-density overlay (alpha stays 0.0), matching GDAL 3.13.3.
        assert_eq!(as_f32(&warp(&[&make(0.01)], &bil_opts).unwrap()), &[137.5, 0.0]);
        // Zero center density (< 1e-9) is skipped completely.
        assert_eq!(as_f32(&warp(&[&make(0.0)], &bil_opts).unwrap()), &[0.0, 0.0]);
        // Nearest with density 0.01/255 (< 0.0001) does not write data or alpha.
        let near_opts = WarpOptions { resampling: Resampling::Nearest, ..bil_opts };
        assert_eq!(as_f32(&warp(&[&make(0.01)], &near_opts).unwrap()), &[0.0, 0.0]);
    }

    /// Reference: GDAL 3.13.3 (`alg/gdalwarpoperation.cpp`). Without an explicit destination alpha
    /// band, destination nodata pixels have density 0 (overwritten, not blended) while valid
    /// destination pixels have density 1 (participating in partial-alpha blending).
    #[test]
    fn partial_alpha_excludes_dst_nodata_without_dst_alpha() {
        let gt = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];

        // Single-band: src=(200, alpha=128), no dst alpha, dst_nodata=100 -> writes 200 (not 150).
        let src1 = make_byte_dataset(1, 1, gt, 3857, &[&[200], &[128]], &["Gray", "Alpha"]);
        let out_nd = warp(
            &[&src1],
            &WarpOptions {
                resampling: Resampling::Nearest,
                dst_alpha: AlphaBand::None,
                dst_nodata: Nodata::Values(vec![100.0]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(as_u8(&out_nd), &[200]);

        // Over a valid destination pixel 100 (dst_nodata=0), blending writes 150.
        let out_valid = warp_onto(
            &[&src1],
            &WarpOptions {
                resampling: Resampling::Nearest,
                dst_alpha: AlphaBand::None,
                dst_nodata: Nodata::Values(vec![0.0]),
                ..Default::default()
            },
            &RasterData::U8(vec![100]),
        )
        .unwrap();
        assert_eq!(as_u8(&out_valid), &[150]);

        // Two data bands: both nodata -> overwrite (200, 200); one valid -> blend (150, 125).
        let src2 = make_byte_dataset(1, 1, gt, 3857, &[&[200], &[200], &[128]], &["Gray", "Undefined", "Alpha"]);
        let opts2 = WarpOptions {
            resampling: Resampling::Nearest,
            dst_alpha: AlphaBand::None,
            dst_nodata: Nodata::Values(vec![100.0, 100.0]),
            ..Default::default()
        };
        assert_eq!(as_u8(&warp_onto(&[&src2], &opts2, &RasterData::U8(vec![100, 100])).unwrap()), &[200, 200]);
        assert_eq!(as_u8(&warp_onto(&[&src2], &opts2, &RasterData::U8(vec![100, 50])).unwrap()), &[150, 125]);
    }

    /// Reference: GDAL 3.13.3 (`alg/gdalwarpkernel.cpp`, `alg/gdalwarpoperation.cpp`). Covers
    /// partial-alpha `sum` compositing over existing data, strip-chunked `sum` with binary-alpha
    /// strips (`OverviewSelection::None`), and cutline exclusion from `sum` density accumulation.
    #[test]
    fn sum_alpha_compositing_strips_and_cutline_match_gdal() {
        fn as_f32(ds: &RasterDataset) -> &[f32] {
            match &ds.raster.data {
                RasterData::F32(v) => v.as_slice(),
                other => panic!("expected F32, got {:?}", other.data_type()),
            }
        }

        // 1. Partial-alpha `sum` composites over opaque destination (bg=100,a=255 + fg=200,a=128 -> 150,255).
        let gt1 = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let srs3857 = SpatialRef::from_epsg(3857).unwrap();
        let bg = make_byte_dataset(1, 1, gt1, 3857, &[&[100], &[255]], &["Gray", "Alpha"]);
        let fg = make_byte_dataset(1, 1, gt1, 3857, &[&[200], &[128]], &["Gray", "Alpha"]);
        let sum_comp = warp(&[&bg, &fg], &WarpOptions { resampling: Resampling::Sum, ..Default::default() }).unwrap();
        assert_eq!(as_u8(&sum_comp), &[150, 255]);

        // Opaque `sum` still replaces destination directly.
        let fg_opaque = make_byte_dataset(1, 1, gt1, 3857, &[&[200], &[255]], &["Gray", "Alpha"]);
        let sum_opaque = warp(&[&bg, &fg_opaque], &WarpOptions { resampling: Resampling::Sum, ..Default::default() }).unwrap();
        assert_eq!(as_u8(&sum_opaque), &[200, 255]);

        // 2. Per-band resampled density in `sum` (GDAL 3.13.3: [200.0, 162.54903, 255.0] and fresh [200.0, 200.0, 159.0]).
        let mut bg_f = output_dataset(
            Grid { width: 1, height: 1, geo_transform: [0.0, 2.0, 0.0, 0.0, 0.0, -1.0] },
            RasterData::F32(vec![100.0, 100.0, 255.0]),
            3,
            None,
            &srs3857,
        )
        .unwrap();
        bg_f.band_metadata = ["Gray", "Undefined", "Alpha"]
            .into_iter()
            .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
            .collect();
        let mut fg_f = output_dataset(
            Grid { width: 2, height: 1, geo_transform: [0.0, 1.0, 0.0, 0.0, 0.0, -1.0] },
            RasterData::F32(vec![99.0, 200.0, 100.0, 100.0, 64.0, 255.0]),
            3,
            Some(99.0),
            &srs3857,
        )
        .unwrap();
        fg_f.band_nodata = vec![Some(99.0), Some(99.0), None];
        fg_f.band_metadata = bg_f.band_metadata.clone();
        let sum_f_opts =
            WarpOptions { resampling: Resampling::Sum, extent: Some((0.0, -1.0, 2.0, 0.0)), size: Some((1, 1)), ..Default::default() };
        let comp_f = warp(&[&bg_f, &fg_f], &sum_f_opts).unwrap();
        let comp_vals = as_f32(&comp_f);
        assert_eq!(comp_vals[0], 200.0);
        assert!((comp_vals[1] - 162.54903).abs() < 1e-4, "got {}", comp_vals[1]);
        assert_eq!(comp_vals[2], 255.0);
        let fresh_f = warp(&[&fg_f], &sum_f_opts).unwrap();
        assert_eq!(as_f32(&fresh_f), &[200.0, 200.0, 159.0]);

        // 3. Strip-chunked `sum` with a binary-alpha top strip (255, 255) and partial bottom strip
        //    (128, 128) matches whole-window `sum` at full resolution (`OverviewSelection::None`): [100, 191].
        let dir = tempfile::tempdir().unwrap();
        let strip_src_path = dir.path().join("sum_strip.tif");
        let strip_ds = make_byte_dataset(2, 2, gt1, 3857, &[&[10, 20, 30, 40], &[255, 255, 128, 128]], &["Gray", "Alpha"]);
        crate::write_raster_dataset(&strip_ds, strip_src_path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
        let whole_opts = WarpOptions {
            resampling: Resampling::Sum,
            extent: Some((0.0, -2.0, 2.0, 0.0)),
            size: Some((1, 1)),
            overview: OverviewSelection::None,
            ..Default::default()
        };
        let whole = warp(&[&strip_ds], &whole_opts).unwrap();
        assert_eq!(as_u8(&whole), &[100, 191]);
        let strip_opts = WarpOptions { memory_limit: 1.0, ..whole_opts };
        let mut lazy = crate::open_raster_lazy(strip_src_path.to_str().unwrap()).unwrap();
        let striped = warp_sources(&mut [&mut lazy], &strip_opts).unwrap();
        assert_eq!(as_u8(&striped), &[100, 191]);

        // Binary strip with one transparent cell ([255, 0] + [128, 128]) excludes the transparent cell.
        let strip_t_path = dir.path().join("sum_strip_t.tif");
        let strip_t = make_byte_dataset(2, 2, gt1, 3857, &[&[10, 20, 30, 40], &[255, 0, 128, 128]], &["Gray", "Alpha"]);
        crate::write_raster_dataset(&strip_t, strip_t_path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
        let whole_t = warp(&[&strip_t], &WarpOptions { memory_limit: 64.0 * 1024.0 * 1024.0, ..strip_opts.clone() }).unwrap();
        let mut lazy_t = crate::open_raster_lazy(strip_t_path.to_str().unwrap()).unwrap();
        let striped_t = warp_sources(&mut [&mut lazy_t], &strip_opts).unwrap();
        assert_eq!(as_u8(&striped_t), as_u8(&whole_t));

        // 4. Cutline-rejected cells are excluded from `sum` density accumulation (GDAL 3.13.3: [50, 255]).
        let cut_src = make_byte_dataset(2, 1, [0.0, 1.0, 0.0, 1.0, 0.0, -1.0], 4326, &[&[50, 80], &[255, 128]], &["Gray", "Alpha"]);
        let cutline = Cutline {
            polygons: vec![vec![vec![(0.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0), (0.0, 1.0)]]],
            srs: Some(SpatialRef::from_epsg(4326).unwrap()),
        };
        let cut_out = warp(
            &[&cut_src],
            &WarpOptions {
                resampling: Resampling::Sum,
                extent: Some((0.0, 0.0, 2.0, 1.0)),
                size: Some((1, 1)),
                cutline: Some(cutline),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(as_u8(&cut_out), &[50, 255]);
    }

    /// Reference: GDAL 3.13.3 `gdalwarp -cutline tri.geojson -wo CUTLINE_ALL_TOUCHED=YES` on a 10x10
    /// raster over [0,10]x[0,10] and a triangle (1.2,1.3), (8.7,1.3), (8.7,8.8): 36 pixels without
    /// the option, 43 with it.
    #[test]
    fn cutline_all_touched_keeps_pixels_the_cutline_touches() {
        let src = make_byte_dataset(10, 10, [0.0, 1.0, 0.0, 10.0, 0.0, -1.0], 4326, &[&[1u8; 100]], &["Gray"]);
        let cutline = Cutline { polygons: vec![vec![vec![(1.2, 1.3), (8.7, 1.3), (8.7, 8.8), (1.2, 1.3)]]], srs: None };
        let run = |all_touched| {
            let o = WarpOptions {
                cutline: Some(cutline.clone()),
                cutline_all_touched: all_touched,
                dst_nodata: Nodata::Values(vec![0.0]),
                ..Default::default()
            };
            as_u8(&warp(&[&src], &o).unwrap()).iter().map(|&v| v != 0).collect::<Vec<_>>()
        };
        let (centre, touched) = (run(false), run(true));
        assert_eq!(centre.iter().filter(|&&v| v).count(), 36);
        assert_eq!(touched.iter().filter(|&&v| v).count(), 43);
        assert!(centre.iter().zip(&touched).all(|(&c, &t)| !c || t));
    }

    /// Reference: GDAL 3.13.3 cross-CRS cutline densification. A sparse EPSG:4326 rectangle over
    /// a conic CRS (EPSG:5070) has curved parallels whose midpoint lies outside the straight chord
    /// connecting the transformed corners.
    #[test]
    fn sparse_cross_crs_cutline_mask_densifies_curved_edges() {
        let dst_srs = SpatialRef::from_epsg(5070).unwrap();
        let cut_srs = SpatialRef::from_epsg(4326).unwrap();
        let to_src = Transformer::new(&cut_srs, &dst_srs).unwrap();
        let corners = [(-112.0, 35.0), (-80.0, 35.0), (-80.0, 45.0), (-112.0, 45.0)];
        let t_corners: Vec<(f64, f64)> = corners.iter().map(|&(x, y)| to_src.transform(x, y).unwrap()).collect();
        let (min_x, max_x) = t_corners.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), p| (a.min(p.0), b.max(p.0)));
        let (min_y, max_y) = t_corners.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), p| (a.min(p.1), b.max(p.1)));
        let pad = 400_000.0;
        let (w, h) = (64usize, 64usize);
        let px = (max_x - min_x + 2.0 * pad) / w as f64;
        let py = (max_y - min_y + 2.0 * pad) / h as f64;
        let gt = [min_x - pad, px, 0.0, max_y + pad, 0.0, -py];
        let src = make_byte_dataset(w, h, gt, 5070, &[&vec![1u8; w * h]], &["Gray"]);
        let cutline = Cutline { polygons: vec![vec![corners.into_iter().chain([corners[0]]).collect()]], srs: Some(cut_srs) };

        let s = Source {
            ds: &src,
            grid: Grid { width: w, height: h, geo_transform: gt },
            srs: dst_srs,
            transform_options: TransformOptions::default(),
            gcp: None,
            pixel_scale: (1.0, 1.0),
            sum_scale: 1.0,
        };
        let dense_mask = cutline_mask(&cutline, &s, false).unwrap();
        let inv = invert_gt(&gt).unwrap();
        let undensified: Polygons = vec![vec![t_corners.iter().map(|&(x, y)| apply_gt(&inv, x, y)).collect()]];
        let chord_mask = rasterize_polygons(&undensified, w, h);

        let mid_s = to_src.transform(-96.0, 35.0).unwrap();
        let mid_px = apply_gt(&inv, mid_s.0, mid_s.1);
        let (mc, mr) = (mid_px.0.floor() as usize, mid_px.1.floor() as usize);
        assert!(dense_mask[mr * w + mc], "southern parallel midpoint ({mc}, {mr}) must be inside densified mask");
        assert!(!chord_mask[mr * w + mc], "southern parallel midpoint ({mc}, {mr}) must lie outside straight chord");
    }

    fn make_triangle_cutline() -> Cutline {
        Cutline { polygons: vec![vec![vec![(1.0, 1.0), (9.0, 1.0), (5.0, 9.0), (1.0, 1.0)]]], srs: None }
    }

    fn make_no_nodata_cutline_source(dtype: DataType) -> RasterDataset {
        let (w, h) = (10usize, 10usize);
        let mut data = vec![42.0f64; w * h];
        // Valid data zeros inside the triangle (rows 6..8, cols 4..6 -> y in 2..4, x in 4..6).
        for r in 6..8 {
            for c in 4..6 {
                data[r * w + c] = 0.0;
            }
        }
        let mut ds = make_byte_dataset(w, h, [0.0, 1.0, 0.0, 10.0, 0.0, -1.0], 4326, &[&vec![0u8; w * h]], &["Gray"]);
        ds.has_nodata = false;
        ds.band_nodata = vec![None];
        ds.raster.data_type = dtype;
        ds.raster.data = match dtype {
            DataType::U8 => RasterData::U8(data.iter().map(|&v| v as u8).collect()),
            DataType::I16 => RasterData::I16(data.iter().map(|&v| v as i16).collect()),
            DataType::F32 => RasterData::F32(data.iter().map(|&v| v as f32).collect()),
            _ => unreachable!("unsupported test dtype"),
        };
        ds
    }

    fn read_band_f64(ds: &RasterDataset, band: usize) -> Vec<f64> {
        let n = ds.raster.cols * ds.raster.rows;
        let off = band * n;
        match &ds.raster.data {
            RasterData::U8(v) => v[off..off + n].iter().map(|&x| x as f64).collect(),
            RasterData::I16(v) => v[off..off + n].iter().map(|&x| x as f64).collect(),
            RasterData::F32(v) => v[off..off + n].iter().map(|&x| x as f64).collect(),
            other => panic!("unexpected data variant: {other:?}"),
        }
    }

    /// Reference: GDAL 3.13.3 (`gdalwarp`). On no-nodata `UInt8`, `Int16`, and `Float32` sources
    /// with a triangular cutline and no explicit `dst_nodata`/`dst_alpha`, `gdalwarp` writes a
    /// single band with `nodata=None`, `GMF_ALL_VALID`, and `0` outside the cutline.
    #[test]
    fn cutline_no_nodata_matches_gdal_default_fill() {
        let cutline = make_triangle_cutline();
        for dtype in [DataType::U8, DataType::I16, DataType::F32] {
            let src = make_no_nodata_cutline_source(dtype);
            let o = WarpOptions { cutline: Some(cutline.clone()), ..Default::default() };
            let out = warp(&[&src], &o).unwrap();
            assert_eq!(out.band_count(), 1, "dtype={dtype:?}");
            assert!(!out.has_nodata, "dtype={dtype:?}");
            assert_eq!(out.band_nodata, vec![None], "dtype={dtype:?}");
            let b0 = read_band_f64(&out, 0);
            assert_eq!(b0[0], 0.0, "outside corner should be 0 for {dtype:?}");
            assert_eq!(b0[7 * 10 + 5], 0.0, "inside data zero should be 0 for {dtype:?}");
            assert_eq!(b0[3 * 10 + 5], 42.0, "inside value should be 42 for {dtype:?}");
        }
    }

    /// Reference: GDAL 3.13.3 (`gdalwarp`). With explicit `dst_nodata` or `dst_alpha`, cells
    /// outside a cutline on a no-nodata source are distinguishable from valid data zeros.
    #[test]
    fn cutline_no_nodata_explicit_dst_nodata_and_dst_alpha_distinguish_outside() {
        let cutline = make_triangle_cutline();
        for (dtype, full_alpha) in [(DataType::U8, 255.0), (DataType::I16, 32767.0), (DataType::F32, 255.0)] {
            let src = make_no_nodata_cutline_source(dtype);

            let o_nd = WarpOptions { cutline: Some(cutline.clone()), dst_nodata: Nodata::Values(vec![255.0]), ..Default::default() };
            let out_nd = warp(&[&src], &o_nd).unwrap();
            assert_eq!(out_nd.band_count(), 1, "dst_nodata dtype={dtype:?}");
            assert!(out_nd.has_nodata, "dst_nodata dtype={dtype:?}");
            assert_eq!(out_nd.band_nodata, vec![Some(255.0)], "dst_nodata dtype={dtype:?}");
            let b0 = read_band_f64(&out_nd, 0);
            assert_eq!(b0[0], 255.0, "outside corner should be dst_nodata for {dtype:?}");
            assert_eq!(b0[7 * 10 + 5], 0.0, "inside data zero must stay 0 for {dtype:?}");
            assert_eq!(b0[3 * 10 + 5], 42.0, "inside value should be 42 for {dtype:?}");

            let o_a = WarpOptions { cutline: Some(cutline.clone()), dst_alpha: AlphaBand::Last, ..Default::default() };
            let out_a = warp(&[&src], &o_a).unwrap();
            assert_eq!(out_a.band_count(), 2, "dst_alpha dtype={dtype:?}");
            let a = read_band_f64(&out_a, 1);
            assert_eq!(a[0], 0.0, "outside corner alpha should be 0 for {dtype:?}");
            assert_eq!(a[7 * 10 + 5], full_alpha, "inside data zero alpha should be opaque for {dtype:?}");
            assert_eq!(a[3 * 10 + 5], full_alpha, "inside value alpha should be opaque for {dtype:?}");
        }
    }

    #[test]
    fn warp_lazy_cutline_reads_only_cutline_window() {
        struct CountingSource {
            inner: crate::LazyRaster,
            bytes_read: usize,
        }
        impl WarpSource for CountingSource {
            fn info(&mut self) -> Result<WarpSourceInfo> {
                self.inner.info()
            }
            fn has_mask(&mut self) -> Result<bool> {
                Ok(self.inner.has_mask())
            }
            fn read_mask(&mut self, window: crate::Window, overview: Option<usize>) -> Result<Option<Vec<u8>>> {
                self.inner.read_mask(window, overview)
            }
            fn overview_geo_transform(&mut self, overview: usize) -> Option<[f64; 6]> {
                self.inner.overview_geo_transform(overview)
            }
            fn read_window(&mut self, window: crate::Window, options: &crate::WindowOptions) -> Result<RasterDataset> {
                let ds = self.inner.read_window(window, options)?;
                self.bytes_read += ds.raster.cols * ds.raster.rows * ds.band_count() * ds.raster.data_type.size_bytes();
                Ok(ds)
            }
        }

        let (w, h) = (100usize, 100usize);
        let values: Vec<u8> = (0..w * h).map(|i| ((i % 250) + 1) as u8).collect();
        let src = make_byte_dataset(w, h, [0.0, 1.0, 0.0, 100.0, 0.0, -1.0], 4326, &[&values], &["Gray"]);
        let cutline = Cutline { polygons: vec![vec![vec![(20.0, 60.0), (40.0, 60.0), (30.0, 80.0), (20.0, 60.0)]]], srs: None };
        let full_level_bytes = w * h;

        for all_touched in [false, true] {
            let o = WarpOptions {
                cutline: Some(cutline.clone()),
                crop_to_cutline: true,
                cutline_all_touched: all_touched,
                ..Default::default()
            };
            let expected = warp(&[&src], &o).unwrap();
            let mut counting = CountingSource { inner: crate::LazyRaster::from(src.clone()), bytes_read: 0 };
            let actual = warp_sources(&mut [&mut counting], &o).unwrap();
            assert!(
                counting.bytes_read < full_level_bytes,
                "all_touched={all_touched}: fetched {} bytes, expected strictly less than full level {full_level_bytes}",
                counting.bytes_read
            );
            assert_eq!(actual.raster.cols, expected.raster.cols, "all_touched={all_touched}");
            assert_eq!(actual.raster.rows, expected.raster.rows, "all_touched={all_touched}");
            assert_eq!(actual.geo_transform(), expected.geo_transform(), "all_touched={all_touched}");
            assert_eq!(actual.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "all_touched={all_touched}");
        }
    }

    /// Reference: GDAL 3.13.3 cross-CRS cutline envelope calculation. With a sparse EPSG:4326
    /// rectangle projected into EPSG:5070, the envelope must capture the curved parallel excursion
    /// beyond the transformed corner coordinates.
    #[test]
    fn sparse_cross_crs_cutline_extent_captures_curved_edge() {
        let src_srs = SpatialRef::from_epsg(5070).unwrap();
        let cut_srs = SpatialRef::from_epsg(4326).unwrap();
        let to_src = Transformer::new(&cut_srs, &src_srs).unwrap();
        let corners = [(-112.0, 35.0), (-80.0, 35.0), (-80.0, 45.0), (-112.0, 45.0)];
        let corner_min_y = corners.iter().map(|&(x, y)| to_src.transform(x, y).unwrap().1).fold(f64::INFINITY, f64::min);
        let gt = [-2_000_000.0, 10_000.0, 0.0, 3_000_000.0, 0.0, -10_000.0];
        let src = make_byte_dataset(400, 300, gt, 5070, &[&vec![1u8; 400 * 300]], &["Gray"]);
        let s = Source {
            ds: &src,
            grid: Grid { width: 400, height: 300, geo_transform: gt },
            srs: src_srs.clone(),
            transform_options: TransformOptions::default(),
            gcp: None,
            pixel_scale: (1.0, 1.0),
            sum_scale: 1.0,
        };
        let cutline = Cutline { polygons: vec![vec![corners.into_iter().chain([corners[0]]).collect()]], srs: Some(cut_srs) };

        let (_x0, y0, _x1, _y1) = cutline_extent(&cutline, &s, &src_srs, true).unwrap();
        assert!(y0 < corner_min_y - 10_000.0, "expected curved southern edge below corners: y0={y0}, corner_min_y={corner_min_y}");
    }

    #[test]
    fn warp_lazy_cutline_with_mask_and_multi_chunk_matches_warp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("masked.tif");
        let (w, h) = (64usize, 64usize);
        let values: Vec<u8> = (0..w * h).map(|i| ((i % 250) + 1) as u8).collect();
        let mut mask = vec![255u8; w * h];
        // Mask out a vertical strip crossing the cutline so both dataset mask and cutline apply.
        for r in 0..h {
            for c in 24..32 {
                mask[r * w + c] = 0;
            }
        }
        let src = make_byte_dataset(w, h, [0.0, 1.0, 0.0, h as f64, 0.0, -1.0], 4326, &[&values], &["Gray"]);
        let write_opts = crate::RasterWriteOptions { mask: Some(mask.clone()), ..Default::default() };
        crate::write_raster_dataset(&src, path.to_str().unwrap(), &write_opts).unwrap();

        let cutline = Cutline { polygons: vec![vec![vec![(12.0, 12.0), (52.0, 12.0), (32.0, 52.0), (12.0, 12.0)]]], srs: None };
        let bool_mask: Vec<bool> = mask.iter().map(|&v| v != 0).collect();

        for all_touched in [false, true] {
            let o = WarpOptions {
                cutline: Some(cutline.clone()),
                crop_to_cutline: true,
                cutline_all_touched: all_touched,
                dst_alpha: AlphaBand::Last,
                memory_limit: 2048.0,
                ..Default::default()
            };
            let p = Plan::new(&[&src], &o).unwrap();
            let expected = warp_data_masked(&p, &[&src], &o, None, p.out_type, &[Some(bool_mask.clone())], None).unwrap();
            let mut lazy = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            assert!(lazy.has_mask());
            let actual = warp_lazy(&mut lazy, &o).unwrap();
            assert_eq!(actual.raster.cols, expected.raster.cols, "all_touched={all_touched}");
            assert_eq!(actual.raster.rows, expected.raster.rows, "all_touched={all_touched}");
            assert_eq!(actual.geo_transform(), expected.geo_transform(), "all_touched={all_touched}");
            assert_eq!(actual.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "all_touched={all_touched}");
        }
    }

    #[test]
    fn densify_ring_to_src_warns_on_out_of_domain_interior_and_respects_budget() {
        // Orthographic projection centered at (180, 0): both (-170, 0) and (170, 0) are within 10 deg
        // of the center (visible), while the linear midpoint in EPSG:4326 is (0, 0) on the far side.
        let cut_srs = SpatialRef::from_epsg(4326).unwrap();
        let src_srs = SpatialRef::parse("+proj=ortho +lat_0=0 +lon_0=180 +R=6371000 +units=m +no_defs").unwrap();
        let to_src = Transformer::new(&cut_srs, &src_srs).unwrap();
        let inv_gt = invert_gt(&[-2_000_000.0, 10_000.0, 0.0, 2_000_000.0, 0.0, -10_000.0]).unwrap();
        let ring = vec![(-170.0, 0.0), (170.0, 0.0), (170.0, 5.0), (-170.0, 0.0)];

        let (densified, warnings) = crate::warnings::capture(|| densify_ring_to_src(&ring, &to_src, &inv_gt, 1).unwrap());
        assert!(
            warnings.iter().any(|w| w.contains("skipped") && w.contains("source projection domain")),
            "expected warning for skipped interior points, got: {warnings:?}"
        );
        assert!(densified.len() >= ring.len(), "endpoints must be preserved");

        // Budget check: a 200-edge ring whose edges each span > 1000 source pixels stays within
        // MAX_CUTLINE_RING_POINTS and distributes subdivisions across all edges.
        let src_5070 = SpatialRef::from_epsg(5070).unwrap();
        let to_5070 = Transformer::new(&cut_srs, &src_5070).unwrap();
        let fine_inv = invert_gt(&[-2_000_000.0, 100.0, 0.0, 3_000_000.0, 0.0, -100.0]).unwrap();
        let n_edges = 200usize;
        let mut big_ring: Vec<(f64, f64)> = (0..n_edges)
            .map(|i| {
                let angle = 2.0 * std::f64::consts::PI * (i as f64) / (n_edges as f64);
                (-96.0 + 10.0 * angle.cos(), 40.0 + 5.0 * angle.sin())
            })
            .collect();
        big_ring.push(big_ring[0]);
        let capped = densify_ring_to_src(&big_ring, &to_5070, &fine_inv, 1).unwrap();
        assert!(capped.len() <= MAX_CUTLINE_RING_POINTS, "len {} exceeded cap {MAX_CUTLINE_RING_POINTS}", capped.len());
        assert!(capped.len() > n_edges * 100, "expected substantial densification within budget, got {}", capped.len());
    }

    #[test]
    fn cutline_all_touched_without_a_cutline_warns_and_changes_nothing() {
        let src = make_byte_dataset(10, 10, [0.0, 1.0, 0.0, 10.0, 0.0, -1.0], 4326, &[&[1u8; 100]], &["Gray"]);
        let plain = warp(&[&src], &WarpOptions::default()).unwrap();
        let o = WarpOptions { cutline_all_touched: true, ..Default::default() };
        let (out, warnings) = crate::warnings::capture(|| warp(&[&src], &o).unwrap());
        assert_eq!(as_u8(&out), as_u8(&plain));
        assert!(warnings.iter().any(|w| w.contains("cutline_all_touched does nothing without a cutline")), "{warnings:?}");
    }

    /// Reference: GDAL 3.13.3 (`alg/gdalwarpoperation.cpp`). With `UNIFIED_SRC_NODATA=NO` and
    /// opaque source alpha, centers outside a cutline are still rejected before resampling while
    /// centers inside the cutline that are nodata in every data band can still use valid neighbors.
    #[test]
    fn cutline_active_with_unified_src_nodata_no_and_source_alpha() {
        let gt = [0.0, 1.0, 0.0, 2.0, 0.0, -1.0];
        let b0 = [10, 100, 99, 50, 10, 100, 99, 50];
        let b1 = [20, 200, 99, 60, 20, 200, 99, 60];
        let a = [255u8; 8];
        let mut src = make_byte_dataset(4, 2, gt, 3857, &[&b0, &b1, &a], &["Gray", "Undefined", "Alpha"]);
        src.band_nodata = vec![Some(99.0), Some(99.0), None];
        src.raster.nodata = 99.0;
        src.has_nodata = true;

        let cutline = Cutline {
            polygons: vec![vec![vec![(1.0, 0.0), (4.0, 0.0), (4.0, 2.0), (1.0, 2.0), (1.0, 0.0)]]],
            srs: Some(SpatialRef::from_epsg(3857).unwrap()),
        };
        let opts = |unified: bool| WarpOptions {
            resampling: Resampling::Bilinear,
            extent: Some((0.25, 0.0, 4.25, 2.0)),
            size: Some((4, 2)),
            cutline: Some(cutline.clone()),
            unified_src_nodata: Some(unified),
            kernel_version: KernelVersion::Gdal313,
            grid_invariant: false,
            ..Default::default()
        };

        // UNIFIED_SRC_NODATA=NO (GDAL 3.13.3): col 0 rejected by cutline; col 2 uses valid neighbor.
        let out_no = warp(&[&src], &opts(false)).unwrap();
        let px_no = as_u8(&out_no);
        assert_eq!(&px_no[0..4], &[0, 100, 50, 50]);
        assert_eq!(&px_no[8..12], &[0, 200, 60, 60]);
        assert_eq!(&px_no[16..20], &[0, 255, 255, 255]);

        // UNIFIED_SRC_NODATA=YES (GDAL 3.13.3): col 0 rejected by cutline; col 2 rejected by nodata.
        let out_yes = warp(&[&src], &opts(true)).unwrap();
        let px_yes = as_u8(&out_yes);
        assert_eq!(&px_yes[0..4], &[0, 100, 0, 50]);
        assert_eq!(&px_yes[8..12], &[0, 200, 0, 60]);
        assert_eq!(&px_yes[16..20], &[0, 255, 0, 255]);
    }

    /// Reference: GDAL 3.13.3 (`gdalwarp -dstalpha palette.tif out.tif`). Streamed `warp_to_path`
    /// writes a 2-band Palette + ExtraSamples=UnassociatedAlpha GeoTIFF with its ColorMap intact,
    /// while single-band palette output and `dst_alpha=Band(1)` file output both succeed cleanly.
    #[test]
    fn warp_to_path_palette_with_dst_alpha_writes_geotiff() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("palette.tif");
        let dst_last = dir.path().join("palette_alpha_last.tif");
        let dst_first = dir.path().join("palette_alpha_first.tif");
        let dst_plain = dir.path().join("palette_plain.tif");

        let gt = [0.0, 1.0, 0.0, 2.0, 0.0, -1.0];
        let mut src = make_byte_dataset(2, 2, gt, 3857, &[&[0, 1, 2, 1]], &["Palette"]);
        src.color_table = vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        crate::write_raster_dataset(&src, src_path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();

        // 2-band Palette + Alpha GeoTIFF (matches GDAL 3.13.3).
        warp_to_path(
            &[src_path.to_string_lossy().into_owned()],
            &WarpOptions { dst_alpha: AlphaBand::Last, extent: Some((-1.0, 0.0, 2.0, 2.0)), size: Some((3, 2)), ..Default::default() },
            dst_last.to_str().unwrap(),
            &crate::RasterWriteOptions::default(),
        )
        .unwrap();
        let read_last = crate::open_raster(dst_last.to_str().unwrap()).unwrap();
        assert_eq!(read_last.raster.bands, 2);
        assert_eq!(read_last.band_color_interp(1), "Palette");
        assert_eq!(read_last.band_color_interp(2), "Alpha");
        assert_eq!(&read_last.color_table[..3], &src.color_table[..]);
        assert_eq!(as_u8(&read_last), &[0, 0, 1, 0, 2, 1, 0, 255, 255, 0, 255, 255]);

        // Alpha in band 1 cannot use TIFF PHOTOMETRIC=PALETTE (band 1 is Alpha); drops table cleanly.
        warp_to_path(
            &[src_path.to_string_lossy().into_owned()],
            &WarpOptions { dst_alpha: AlphaBand::Band(1), ..Default::default() },
            dst_first.to_str().unwrap(),
            &crate::RasterWriteOptions::default(),
        )
        .unwrap();
        let read_first = crate::open_raster(dst_first.to_str().unwrap()).unwrap();
        assert_eq!(read_first.raster.bands, 2);
        assert_eq!(read_first.band_color_interp(1), "Alpha");
        assert_eq!(read_first.band_color_interp(2), "Gray");
        assert!(read_first.color_table.is_empty());

        // Single-band palette output stays unchanged.
        warp_to_path(
            &[src_path.to_string_lossy().into_owned()],
            &WarpOptions::default(),
            dst_plain.to_str().unwrap(),
            &crate::RasterWriteOptions::default(),
        )
        .unwrap();
        let read_plain = crate::open_raster(dst_plain.to_str().unwrap()).unwrap();
        assert_eq!(read_plain.raster.bands, 1);
        assert_eq!(read_plain.band_color_interp(1), "Palette");
        assert_eq!(&read_plain.color_table[..3], &src.color_table[..]);
    }

    /// Reference: GDAL 3.13.3 (`NBITS` per overview level). Selecting a full-width UInt16 overview
    /// of a 12-bit UInt16 source must not restore the base's 12-bit `NBITS` when scaling alpha,
    /// while a packed overview's own `NBITS` is still honored.
    #[test]
    fn full_width_overview_does_not_reuse_packed_base_nbits() {
        fn as_u16(ds: &RasterDataset) -> &[u16] {
            match &ds.raster.data {
                RasterData::U16(v) => v.as_slice(),
                other => panic!("expected U16, got {:?}", other.data_type()),
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let srs = SpatialRef::from_epsg(3857).unwrap();

        let make_pair = |name: &str, ovr_nbits: Option<&str>| {
            let base_path = dir.path().join(format!("{name}.tif"));
            let ovr_path = dir.path().join(format!("{name}.tif.ovr"));
            let base_grid = Grid { width: 4, height: 4, geo_transform: [0.0, 1.0, 0.0, 4.0, 0.0, -1.0] };
            let mut base_data = vec![1000u16; 16];
            base_data.extend_from_slice(&[4095u16; 16]);
            let mut base = output_dataset(base_grid, RasterData::U16(base_data), 2, None, &srs).unwrap();
            base.band_metadata = ["Gray", "Alpha"]
                .into_iter()
                .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
                .collect();
            let base_opts = crate::RasterWriteOptions { creation_options: vec![("NBITS".into(), "12".into())], ..Default::default() };
            crate::write_raster_dataset(&base, base_path.to_str().unwrap(), &base_opts).unwrap();

            let ovr_grid = Grid { width: 2, height: 2, geo_transform: [0.0, 2.0, 0.0, 4.0, 0.0, -2.0] };
            let mut ovr_data = vec![1000u16; 4];
            ovr_data.extend_from_slice(&[2048u16; 4]);
            let mut ovr = output_dataset(ovr_grid, RasterData::U16(ovr_data), 2, None, &srs).unwrap();
            ovr.band_metadata = base.band_metadata.clone();
            let ovr_opts = crate::RasterWriteOptions {
                driver: Some(crate::formats::RasterDriver::GTiff),
                creation_options: ovr_nbits.map(|bits| vec![("NBITS".into(), bits.into())]).unwrap_or_default(),
                ..Default::default()
            };
            crate::write_raster_dataset(&ovr, ovr_path.to_str().unwrap(), &ovr_opts).unwrap();
            base_path
        };

        // Full-width 16-bit overview on 12-bit base: alpha=2048 stays 2048 (not 32775).
        let full_ovr_base = make_pair("full_ovr", None);
        let near_opts = WarpOptions {
            resampling: Resampling::Nearest,
            extent: Some((0.0, 0.0, 4.0, 4.0)),
            size: Some((2, 2)),
            overview: OverviewSelection::Level(0),
            ..Default::default()
        };
        let mut lazy = crate::open_raster_lazy(full_ovr_base.to_str().unwrap()).unwrap();
        let via_lazy = warp_lazy(&mut lazy, &near_opts).unwrap();
        assert_eq!(&as_u16(&via_lazy)[4..8], &[2048; 4]);

        let out_stream = dir.path().join("full_ovr_stream.tif");
        warp_to_path(
            &[full_ovr_base.to_string_lossy().into_owned()],
            &near_opts,
            out_stream.to_str().unwrap(),
            &crate::RasterWriteOptions::default(),
        )
        .unwrap();
        let read_stream = crate::open_raster(out_stream.to_str().unwrap()).unwrap();
        assert_eq!(&as_u16(&read_stream)[4..8], &[2048; 4]);

        // Streamed sum-in-strips path also preserves full-width overview alpha (2048, not 32775).
        let out_sum = dir.path().join("full_ovr_sum.tif");
        let sum_opts = WarpOptions {
            resampling: Resampling::Sum,
            extent: Some((0.0, 0.0, 4.0, 4.0)),
            size: Some((1, 1)),
            overview: OverviewSelection::Level(0),
            memory_limit: 1.0,
            ..Default::default()
        };
        warp_to_path(
            &[full_ovr_base.to_string_lossy().into_owned()],
            &sum_opts,
            out_sum.to_str().unwrap(),
            &crate::RasterWriteOptions::default(),
        )
        .unwrap();
        let read_sum = crate::open_raster(out_sum.to_str().unwrap()).unwrap();
        assert_eq!(as_u16(&read_sum)[1], 2048);

        // Packed 12-bit overview keeps its own 12-bit scaling: 2048/4095 -> 32775 on 16-bit output.
        let packed_ovr_base = make_pair("packed_ovr", Some("12"));
        let mut lazy_packed = crate::open_raster_lazy(packed_ovr_base.to_str().unwrap()).unwrap();
        let via_packed = warp_lazy(&mut lazy_packed, &near_opts).unwrap();
        assert_eq!(&as_u16(&via_packed)[4..8], &[32775; 4]);
    }

    /// Reference: GDAL 3.13.3 (`NBITS`). Both streamed and non-streamed `warp_to_path` branches
    /// parse trimmed destination `NBITS` with last-option precedence, encoding and decoding packed
    /// destination alpha without clipping, while ordinary `warp()` stays full-width.
    #[test]
    fn warp_to_path_trimmed_and_non_streamed_destination_nbits() {
        fn as_u16(ds: &RasterDataset) -> &[u16] {
            match &ds.raster.data {
                RasterData::U16(v) => v.as_slice(),
                other => panic!("expected U16, got {:?}", other.data_type()),
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let gt = [0.0, 1.0, 0.0, 2.0, 0.0, -1.0];
        let make = |b0: &[u16; 4], alpha: &[u16; 4]| {
            let mut data = Vec::with_capacity(16);
            data.extend_from_slice(b0);
            data.extend_from_slice(&[0u16; 4]);
            data.extend_from_slice(&[0u16; 4]);
            data.extend_from_slice(alpha);
            let mut ds = output_dataset(Grid { width: 2, height: 2, geo_transform: gt }, RasterData::U16(data), 4, None, &srs).unwrap();
            ds.band_metadata = ["Red", "Green", "Blue", "Alpha"]
                .into_iter()
                .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
                .collect();
            ds
        };

        let bg = make(&[1000; 4], &[2048; 4]);
        let fg = make(&[3000; 4], &[4095, 2048, 0, 4095]);
        let bg_path = dir.path().join("bg12.tif");
        let fg_path = dir.path().join("fg12.tif");
        let src_write = crate::RasterWriteOptions { creation_options: vec![("NBITS".into(), "12".into())], ..Default::default() };
        crate::write_raster_dataset(&bg, bg_path.to_str().unwrap(), &src_write).unwrap();
        crate::write_raster_dataset(&fg, fg_path.to_str().unwrap(), &src_write).unwrap();

        // Trimmed NBITS with last-option precedence on the streamed branch.
        let trimmed_opts = crate::RasterWriteOptions {
            creation_options: vec![("NBITS".into(), "10".into()), ("NBITS".into(), " 12 ".into())],
            ..Default::default()
        };
        let dst_streamed = dir.path().join("streamed_trimmed12.tif");
        warp_to_path(
            &[fg_path.to_string_lossy().into_owned()],
            &WarpOptions { resampling: Resampling::Nearest, ..Default::default() },
            dst_streamed.to_str().unwrap(),
            &trimmed_opts,
        )
        .unwrap();
        assert_eq!(&as_u16(&crate::open_raster(dst_streamed.to_str().unwrap()).unwrap())[12..16], &[4095, 2048, 0, 4095]);

        // Non-streamed cutline branch scales destination alpha to 12-bit (2048, not clipped to 4095).
        let cutline =
            Cutline { polygons: vec![vec![vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0), (0.0, 0.0)]]], srs: Some(srs.clone()) };
        let dst_cutline = dir.path().join("cutline12.tif");
        warp_to_path(
            &[fg_path.to_string_lossy().into_owned()],
            &WarpOptions { resampling: Resampling::Nearest, cutline: Some(cutline), ..Default::default() },
            dst_cutline.to_str().unwrap(),
            &trimmed_opts,
        )
        .unwrap();
        assert_eq!(&as_u16(&crate::open_raster(dst_cutline.to_str().unwrap()).unwrap())[12..16], &[4095, 2048, 0, 4095]);

        // Non-streamed mosaic branch decodes and re-encodes destination alpha on the 12-bit scale.
        // Pixel 1: bg alpha 2048/4095 + fg alpha 2048/4095 -> 1 - (1 - d)^2 -> 3071 on 12-bit scale.
        let dst_mosaic = dir.path().join("mosaic12.tif");
        warp_to_path(
            &[bg_path.to_string_lossy().into_owned(), fg_path.to_string_lossy().into_owned()],
            &WarpOptions { resampling: Resampling::Nearest, ..Default::default() },
            dst_mosaic.to_str().unwrap(),
            &trimmed_opts,
        )
        .unwrap();
        assert_eq!(&as_u16(&crate::open_raster(dst_mosaic.to_str().unwrap()).unwrap())[12..16], &[4095, 3071, 2048, 4095]);

        // Ordinary in-memory `warp_paths` keeps full 16-bit width despite 12-bit source NBITS.
        let mem_out =
            warp_paths(&[fg_path.to_string_lossy().into_owned()], &WarpOptions { resampling: Resampling::Nearest, ..Default::default() })
                .unwrap();
        assert_eq!(&as_u16(&mem_out)[12..16], &[65535, 32775, 0, 65535]);
    }

    /// Reference: GDAL 3.13.3 (`alg/gdalwarpkernel.cpp`). `sum` rejects cells whose normalized
    /// source density is below `1e-9` before updating either band sums or shared density, while
    /// keeping valid opaque cells from binary-alpha strips without a density plane.
    #[test]
    fn sum_excludes_below_threshold_density_from_both_accumulators() {
        fn as_f32(ds: &RasterDataset) -> &[f32] {
            match &ds.raster.data {
                RasterData::F32(v) => v.as_slice(),
                other => panic!("expected F32, got {:?}", other.data_type()),
            }
        }
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let make = |a0: f32, a1: f32| {
            let mut ds = output_dataset(
                Grid { width: 2, height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] },
                RasterData::F32(vec![50.0, 80.0, a0, a1]),
                2,
                None,
                &srs,
            )
            .unwrap();
            ds.band_metadata = ["Gray", "Alpha"]
                .into_iter()
                .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
                .collect();
            ds
        };
        let opts =
            WarpOptions { resampling: Resampling::Sum, extent: Some((0.0, 0.0, 2.0, 1.0)), size: Some((1, 1)), ..Default::default() };

        // Second cell density 1e-7 / 255 < 1e-9 is excluded from both sum and density (GDAL 3.13.3).
        assert_eq!(as_f32(&warp(&[&make(255.0, 1e-7)], &opts).unwrap()), &[50.0, 255.0]);
        assert_eq!(as_f32(&warp(&[&make(128.0, 1e-7)], &opts).unwrap()), &[50.0, 128.0]);
        assert_eq!(as_f32(&warp(&[&make(1e-7, 1e-7)], &opts).unwrap()), &[0.0, 0.0]);
        // Second cell density 1e-6 / 255 >= 1e-9 contributes to both (GDAL 3.13.3: [130.0, 127.0]).
        assert_eq!(as_f32(&warp(&[&make(255.0, 1e-6)], &opts).unwrap()), &[130.0, 127.0]);

        // Strip-chunked `sum`: binary opaque top strip (no density plane) still contributes while
        // the below-threshold cell in the bottom strip is excluded from both accumulators.
        let dir = tempfile::tempdir().unwrap();
        let strip_path = dir.path().join("sum_threshold_strip.tif");
        let mut strip_ds = output_dataset(
            Grid { width: 2, height: 2, geo_transform: [0.0, 1.0, 0.0, 2.0, 0.0, -1.0] },
            RasterData::F32(vec![10.0, 20.0, 30.0, 80.0, 255.0, 255.0, 128.0, 1e-7]),
            2,
            None,
            &srs,
        )
        .unwrap();
        strip_ds.band_metadata =
            ["Gray", "Alpha"].into_iter().map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() }).collect();
        crate::write_raster_dataset(&strip_ds, strip_path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
        let strip_opts = WarpOptions {
            resampling: Resampling::Sum,
            extent: Some((0.0, 0.0, 2.0, 2.0)),
            size: Some((1, 1)),
            overview: OverviewSelection::None,
            memory_limit: 1.0,
            ..Default::default()
        };
        let whole = warp(&[&strip_ds], &WarpOptions { memory_limit: 64.0 * 1024.0 * 1024.0, ..strip_opts.clone() }).unwrap();
        let mut lazy = crate::open_raster_lazy(strip_path.to_str().unwrap()).unwrap();
        let striped = warp_sources(&mut [&mut lazy], &strip_opts).unwrap();
        assert_eq!(as_f32(&whole), &[60.0, 212.0]);
        assert_eq!(as_f32(&striped), as_f32(&whole));
    }

    /// Reference: GDAL 3.13.3 (`alg/gdalwarpoperation.cpp`, `alg/gdalwarpkernel.cpp`).
    /// Cutline validity is applied to `panUnifiedSrcValid` regardless of `UNIFIED_SRC_NODATA=NO`
    /// and regardless of whether the source has an alpha band: destination pixels whose source
    /// center falls outside the cutline are skipped before bilinear/cubic resampling, while
    /// inside-cutline pixels still honor per-band nodata interpolation under
    /// `UNIFIED_SRC_NODATA=NO`.
    #[test]
    fn non_alpha_cutline_unified_src_nodata_no_matches_gdal() {
        fn band_row(ds: &RasterDataset, band: usize, row: usize) -> &[u8] {
            let w = ds.raster.cols;
            let n = w * ds.raster.rows;
            match &ds.raster.data {
                RasterData::U8(v) => &v[band * n + row * w..band * n + (row + 1) * w],
                other => panic!("expected U8, got {:?}", other.data_type()),
            }
        }
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let grid = Grid { width: 8, height: 8, geo_transform: [0.0, 10.0, 0.0, 80.0, 0.0, -10.0] };
        let cutline = Cutline {
            polygons: vec![vec![vec![(20.0, 20.0), (60.0, 20.0), (60.0, 60.0), (20.0, 60.0), (20.0, 20.0)]]],
            srs: Some(srs.clone()),
        };

        // 1. Non-alpha 3-band raster with no nodata, cutline [20,60]^2, UNIFIED_SRC_NODATA=NO.
        // Upsampled 2x (16x16) so col 3 (x=17.5 -> sx=1.75, center ix=1 outside cutline, right
        // neighbor ix=2 inside cutline) tests the shared_valid center check.
        let mut data = Vec::with_capacity(3 * 64);
        data.extend_from_slice(&[100u8; 64]);
        data.extend_from_slice(&[120u8; 64]);
        data.extend_from_slice(&[140u8; 64]);
        let src = output_dataset(grid, RasterData::U8(data), 3, None, &srs).unwrap();
        let expected_b0 = [0, 0, 0, 0, 100, 100, 100, 100, 100, 100, 100, 100, 0, 0, 0, 0];
        for resampling in [Resampling::Bilinear, Resampling::Cubic] {
            let out = warp(
                &[&src],
                &WarpOptions {
                    extent: Some((0.0, 0.0, 80.0, 80.0)),
                    size: Some((16, 16)),
                    resampling,
                    cutline: Some(cutline.clone()),
                    unified_src_nodata: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(band_row(&out, 0, 8), &expected_b0, "resampling={resampling:?}");
        }

        // 2. Same cutline + UNIFIED_SRC_NODATA=NO with per-band nodata: band 0 is nodata (99)
        // at source col 2 (inside cutline) while bands 1 & 2 remain valid.
        // GDAL 3.13.3 skips col 3 in all bands (center outside cutline), leaves band 0 at col 4
        // nodata (0) while writing bands 1 & 2 (120, 140), and interpolates band 0 at col 5
        // (100) from valid neighbor col 3 inside the cutline.
        let mut pb_data = Vec::with_capacity(3 * 64);
        let mut b0 = vec![100u8; 64];
        for r in 0..8 {
            b0[r * 8 + 2] = 99;
        }
        pb_data.extend_from_slice(&b0);
        pb_data.extend_from_slice(&[120u8; 64]);
        pb_data.extend_from_slice(&[140u8; 64]);
        let pb_src = output_dataset(grid, RasterData::U8(pb_data), 3, None, &srs).unwrap();
        let expected_pb0 = [0, 0, 0, 0, 0, 100, 100, 100, 100, 100, 100, 100, 0, 0, 0, 0];
        let expected_pb1 = [0, 0, 0, 0, 120, 120, 120, 120, 120, 120, 120, 120, 0, 0, 0, 0];
        let expected_pb2 = [0, 0, 0, 0, 140, 140, 140, 140, 140, 140, 140, 140, 0, 0, 0, 0];
        for resampling in [Resampling::Bilinear, Resampling::Cubic] {
            let out = warp(
                &[&pb_src],
                &WarpOptions {
                    extent: Some((0.0, 0.0, 80.0, 80.0)),
                    size: Some((16, 16)),
                    resampling,
                    cutline: Some(cutline.clone()),
                    src_nodata: Nodata::Values(vec![99.0, 99.0, 99.0]),
                    dst_nodata: Nodata::Values(vec![0.0]),
                    unified_src_nodata: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(band_row(&out, 0, 8), &expected_pb0, "band0 resampling={resampling:?}");
            assert_eq!(band_row(&out, 1, 8), &expected_pb1, "band1 resampling={resampling:?}");
            assert_eq!(band_row(&out, 2, 8), &expected_pb2, "band2 resampling={resampling:?}");
        }
    }

    /// Untouched destination alpha pixels in `warp_onto` must keep their existing sample verbatim
    /// rather than being normalized and re-encoded (which would floor Float32 `0.5` to `0.0`),
    /// while pixels overlaid by a source continue to encode their updated density.
    #[test]
    fn warp_onto_preserves_untouched_dst_alpha() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let grid = Grid { width: 3, height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
        // Pixel 0: fully transparent source -> destination untouched ([42.0, 0.5] preserved).
        // Pixel 1: half-opaque source -> destination blended and alpha re-encoded from updated density.
        // Pixel 2: opaque source -> destination replaced and alpha encoded to 255.0.
        let mut src = output_dataset(grid, RasterData::F32(vec![99.0, 100.0, 200.0, 0.0, 127.5, 255.0]), 2, None, &srs).unwrap();
        src.band_metadata =
            ["Gray", "Alpha"].into_iter().map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() }).collect();
        let initial = RasterData::F32(vec![42.0, 42.0, 42.0, 0.5, 0.5, 0.5]);
        let opts = WarpOptions {
            extent: Some((0.0, 0.0, 3.0, 1.0)),
            size: Some((3, 1)),
            src_alpha: AlphaBand::Last,
            dst_alpha: AlphaBand::Last,
            ..Default::default()
        };
        let out = warp_onto(&[&src], &opts, &initial).unwrap();
        let RasterData::F32(v) = &out.raster.data else {
            panic!("expected F32");
        };
        // Pixel 0 untouched: data 42.0, alpha 0.5 preserved verbatim.
        assert_eq!(v[0], 42.0);
        assert_eq!(v[3], 0.5);
        // Pixel 1 overlaid with density 0.5 over dst density 0.5/255:
        // blended = (100 * 0.5 + 42 * 0.5 * (0.5/255)) / (0.5 + 0.5 * (0.5/255)) ≈ 99.8865;
        // updated density = 1 - 0.5 * (1 - 0.5/255) ≈ 0.5009804 -> floor(d * 255) = 127.0.
        assert!((v[1] - 99.8865).abs() < 1e-3, "got {}", v[1]);
        assert_eq!(v[4], 127.0);
        // Pixel 2 replaced by opaque source: [200.0, 255.0].
        assert_eq!(v[2], 200.0);
        assert_eq!(v[5], 255.0);
    }

    /// Reference: GDAL 3.13.3 (`alg/gdalwarpkernel.cpp`). Density-aware interpolation kernels
    /// (`bilinear`, `cubic` with fallback to bilinear, and general kernels such as `cubicspline`)
    /// exclude source taps whose normalized density is below `1e-9` before accumulating value,
    /// weight, or density, while keeping center-validity (`1e-9`) and destination-write (`0.0001`)
    /// thresholds separate.
    #[test]
    fn density_interpolation_excludes_below_threshold_source_taps() {
        fn as_f32(ds: &RasterDataset) -> &[f32] {
            match &ds.raster.data {
                RasterData::F32(v) => v.as_slice(),
                other => panic!("expected F32, got {:?}", other.data_type()),
            }
        }
        let srs = SpatialRef::from_epsg(3857).unwrap();

        // 1. Bilinear (2x2 source, identical rows): sample at source (0.75, 0.5) has opaque center
        // at col 0 (50) and neighbor at col 1 (250). Alpha 1e-7 -> density 1e-7/255 < 1e-9 is
        // excluded (GDAL 3.13.3 writes 50.0, density 1.0); alpha 1e-6 -> density >= 1e-9 contributes
        // 1/4 of the value (100.0) and lowers interpolated density to 0.75 (blending to 75.0 over
        // an opaque 0.0 destination).
        let make_2x2 = |a1: f32| {
            let mut ds = output_dataset(
                Grid { width: 2, height: 2, geo_transform: [0.0, 1.0, 0.0, 2.0, 0.0, -1.0] },
                RasterData::F32(vec![50.0, 250.0, 50.0, 250.0, 255.0, a1, 255.0, a1]),
                2,
                None,
                &srs,
            )
            .unwrap();
            ds.band_metadata = ["Gray", "Alpha"]
                .into_iter()
                .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
                .collect();
            ds
        };
        let bilinear_opts = WarpOptions {
            resampling: Resampling::Bilinear,
            extent: Some((0.25, 1.0, 1.25, 2.0)),
            size: Some((1, 1)),
            ..Default::default()
        };
        let opaque_zero = RasterData::F32(vec![0.0, 255.0]);
        assert_eq!(as_f32(&warp(&[&make_2x2(1e-7)], &bilinear_opts).unwrap()), &[50.0, 255.0]);
        assert_eq!(as_f32(&warp_onto(&[&make_2x2(1e-7)], &bilinear_opts, &opaque_zero).unwrap()), &[50.0, 255.0]);
        assert_eq!(as_f32(&warp(&[&make_2x2(1e-6)], &bilinear_opts).unwrap()), &[100.0, 255.0]);
        let onto_above = warp_onto(&[&make_2x2(1e-6)], &bilinear_opts, &opaque_zero).unwrap();
        assert!((as_f32(&onto_above)[0] - 75.0).abs() < 1e-4, "got {:?}", as_f32(&onto_above));

        // 2. Cubic (4x4 source, identical rows) and general kernel (CubicSpline):
        // cols [50, 50, 250, 50] with col 2 alpha = 1e-7 vs 1e-6, sampled at (1.75, 1.5).
        let make_4x4 = |a2: f32| {
            let mut data = Vec::with_capacity(32);
            for _ in 0..4 {
                data.extend_from_slice(&[50.0, 50.0, 250.0, 50.0]);
            }
            for _ in 0..4 {
                data.extend_from_slice(&[255.0, 255.0, a2, 255.0]);
            }
            let mut ds = output_dataset(
                Grid { width: 4, height: 4, geo_transform: [0.0, 1.0, 0.0, 4.0, 0.0, -1.0] },
                RasterData::F32(data),
                2,
                None,
                &srs,
            )
            .unwrap();
            ds.band_metadata = ["Gray", "Alpha"]
                .into_iter()
                .map(|ci| crate::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
                .collect();
            ds
        };
        for resampling in [Resampling::Cubic, Resampling::CubicSpline] {
            let opts = WarpOptions { resampling, extent: Some((1.25, 2.0, 2.25, 3.0)), size: Some((1, 1)), ..Default::default() };
            // Below-threshold tap at col 2 is excluded (cubic falls back to bilinear; general
            // skips the tap), leaving only taps with value 50.0 and density 1.0.
            let below_ds = warp(&[&make_4x4(1e-7)], &opts).unwrap();
            let below = as_f32(&below_ds);
            assert!((below[0] - 50.0).abs() < 1e-5, "{resampling:?}: got {below:?}");
            assert_eq!(below[1], 255.0, "{resampling:?}: got {below:?}");
            let below_onto_ds = warp_onto(&[&make_4x4(1e-7)], &opts, &opaque_zero).unwrap();
            let below_onto = as_f32(&below_onto_ds);
            assert!((below_onto[0] - 50.0).abs() < 1e-5, "{resampling:?} onto: got {below_onto:?}");
            // Above-threshold tap at col 2 contributes to both value and interpolated density.
            let above_ds = warp(&[&make_4x4(1e-6)], &opts).unwrap();
            let above = as_f32(&above_ds);
            assert!(above[0] > 70.0, "{resampling:?}: expected col 2 to contribute, got {above:?}");
            let above_onto_ds = warp_onto(&[&make_4x4(1e-6)], &opts, &opaque_zero).unwrap();
            let above_onto = as_f32(&above_onto_ds);
            assert!(
                above_onto[0] < above[0] - 10.0,
                "{resampling:?}: expected interpolated density drop when col 2 contributes, got onto={above_onto:?} vs warp={above:?}"
            );
        }
    }

    #[test]
    fn direct_cubic_u8_path_preserves_sequential_tap_accumulation() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let data = vec![1u8, 1, 0, 0, 0, 1, 1, 1, 1, 0, 0, 0, 0, 0, 1, 1];
        let src = output_dataset(
            Grid { width: 4, height: 4, geo_transform: [0.0, 1.0, 0.0, 4.0, 0.0, -1.0] },
            RasterData::U8(data),
            1,
            None,
            &srs,
        )
        .unwrap();
        // Destination pixel center maps to source (1.5 + 1/31, 2.0), where the 16 cubic taps
        // cancel to ~0.5: sequential tap accumulation evaluates slightly below 0.5 (rounding to 0),
        // whereas 2D factored row-then-col accumulation evaluates slightly above 0.5 (rounding to 1).
        let dx = 1.0 / 31.0;
        let opts = WarpOptions {
            resampling: Resampling::Cubic,
            extent: Some((1.0 + dx, 1.5, 2.0 + dx, 2.5)),
            size: Some((1, 1)),
            dst_nodata: Nodata::None,
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("src.tif");
        crate::write_raster_dataset(&src, path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
        let mut lazy = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
        let direct = warp_lazy_bands_working(&mut lazy, &[1], &opts, None, false, None, None).unwrap();
        let eager = warp(&[&src], &opts).unwrap();
        let RasterData::U8(values) = &direct.raster.data else {
            panic!("expected U8 output, got {:?}", direct.raster.data.data_type());
        };
        assert_eq!(values.as_slice(), &[0]);
        assert_eq!(direct.raster.data.to_f64_vec(), eager.raster.data.to_f64_vec());
    }

    #[test]
    fn region_warp_subset_bands_match_full_warp() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let (sw, sh) = (24, 20);
        let src_gt = [0.0, 10.0, 0.0, 200.0, 0.0, -10.0];
        let dst_gt = [5.0, 13.0, 0.0, 195.0, 0.0, -13.0];
        let region = (0, 0, 16, 14);
        let total = 4usize;

        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average, Resampling::Sum] {
            for (dst_nodata, init) in [(None, 0.0), (Some(255.0), 255.0), (Some(255.0), 0.0)] {
                let rw =
                    RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, resampling, 0.125, DataType::U8, vec![None; total], dst_nodata)
                        .unwrap();
                let win = rw.source_window(region).unwrap();
                let sn = win.2 * win.3;
                let mut full_data = Vec::with_capacity(total * sn);
                for b in 0..total {
                    for i in 0..sn {
                        full_data.push(((i * 17 + b * 53) % 256) as u8);
                    }
                }
                let (full_out, full_written) = rw.warp(region, win, &RasterData::U8(full_data.clone()), None, init, false).unwrap();
                let RasterData::U8(full_vals) = full_out else {
                    panic!("expected U8 output");
                };
                let n = region.2 * region.3;
                for subset in [vec![0], vec![2], vec![1, 3]] {
                    let mut sub_data = Vec::with_capacity(subset.len() * sn);
                    for &b in &subset {
                        sub_data.extend_from_slice(&full_data[b * sn..(b + 1) * sn]);
                    }
                    let (sub_out, sub_written) =
                        rw.warp_bands(region, win, &RasterData::U8(sub_data), None, &vec![None; subset.len()], init, false).unwrap();
                    let RasterData::U8(sub_vals) = sub_out else {
                        panic!("expected U8 output");
                    };
                    assert_eq!(sub_written, full_written, "{resampling:?} dst_nodata={dst_nodata:?} init={init}");
                    for (local, &b) in subset.iter().enumerate() {
                        assert_eq!(
                            &sub_vals[local * n..(local + 1) * n],
                            &full_vals[b * n..(b + 1) * n],
                            "{resampling:?} dst_nodata={dst_nodata:?} init={init} band={b}"
                        );
                    }
                }
            }
        }
        let rw = RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, Resampling::Nearest, 0.125, DataType::U8, vec![None; total], None)
            .unwrap();
        let win = rw.source_window(region).unwrap();
        assert!(rw.warp_bands(region, win, &RasterData::U8(Vec::new()), None, &[], 0.0, false).is_err());

        // Subset warp with a unified mask and destination nodata must be rejected rather than
        // diverging from full-band `avoid_all_nodata` semantics.
        let rw_nd =
            RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, Resampling::Nearest, 0.125, DataType::U8, vec![None; total], Some(255.0))
                .unwrap();
        let win_nd = rw_nd.source_window(region).unwrap();
        let sn = win_nd.2 * win_nd.3;
        let mask = vec![true; sn];
        assert!(rw_nd.warp_bands(region, win_nd, &RasterData::U8(vec![1u8; sn]), Some(&mask), &[None], 255.0, false).is_err());
    }

    #[test]
    fn region_warp_resolved_working_type_matches_warp_across_chunks_with_multiband_nodata() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let (w, h, bands) = (32, 16, 3);
        let gt = [0.0, 1.0, 0.0, h as f64, 0.0, -1.0];
        let mut pixels = vec![9u8; bands * w * h];
        // Band 0 holds 7 everywhere (equal to dst_nodata); one unified nodata pixel sits in the
        // right half only so the left half has zero source nodata pixels.
        pixels[..w * h].fill(7);
        for b in 0..bands {
            pixels[b * w * h + 8 * w + 24] = 255;
        }
        let src = crate::ops::build_raster_data(
            Grid { width: w, height: h, geo_transform: gt },
            RasterData::U8(pixels.clone()),
            bands,
            Some(255.0),
            &srs,
        )
        .unwrap();
        let opts = WarpOptions {
            dst_srs: Some(srs.clone()),
            dst_transform: Some(gt),
            size: Some((w, h)),
            resampling: Resampling::Nearest,
            src_nodata: Nodata::Values(vec![255.0]),
            dst_nodata: Nodata::Values(vec![7.0]),
            ..Default::default()
        };
        let expected = warp(&[&src], &opts).unwrap();
        let RasterData::U8(expected_vals) = &expected.raster.data else {
            panic!("expected U8 output");
        };

        let rw = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![Some(255.0); bands], Some(7.0))
            .unwrap()
            .with_resolved_working_type(true);
        let mut assembled = vec![7u8; bands * w * h];
        for half in [(0, 0, w / 2, h), (w / 2, 0, w - w / 2, h)] {
            let win = rw.source_window(half).unwrap();
            let (sx, sy, sw, sh) = win;
            let mut win_data = Vec::with_capacity(bands * sw * sh);
            for b in 0..bands {
                for r in sy..sy + sh {
                    let row_start = b * w * h + r * w + sx;
                    win_data.extend_from_slice(&pixels[row_start..row_start + sw]);
                }
            }
            let (part_out, _) = rw.warp(half, win, &RasterData::U8(win_data), None, 7.0, false).unwrap();
            let RasterData::U8(part_vals) = part_out else {
                panic!("expected U8 output");
            };
            let (dx, dy, dw, dh) = half;
            for b in 0..bands {
                for r in 0..dh {
                    let dst_off = b * w * h + (dy + r) * w + dx;
                    let src_off = b * dw * dh + r * dw;
                    assembled[dst_off..dst_off + dw].copy_from_slice(&part_vals[src_off..src_off + dw]);
                }
            }
        }
        assert_eq!(assembled, *expected_vals);
        // Band 0 stays 7 in the left half because bands 1..2 are 9 (multi-band nodata avoidance).
        assert_eq!(assembled[8 * w + 4], 7);
    }

    #[test]
    fn region_warp_resolved_working_type_matches_warp_for_narrowing_cast() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let (w, h) = (16, 16);
        let gt = [0.0, 1.0, 0.0, h as f64, 0.0, -1.0];
        let pixels: Vec<f32> = (0..w * h).map(|i| (i % 5) as f32).collect();
        let src =
            crate::ops::build_raster_data(Grid { width: w, height: h, geo_transform: gt }, RasterData::F32(pixels.clone()), 1, None, &srs)
                .unwrap();
        let opts = WarpOptions {
            dst_srs: Some(srs.clone()),
            dst_transform: Some(gt),
            size: Some((w, h)),
            resampling: Resampling::Nearest,
            src_nodata: Nodata::None,
            dst_nodata: Nodata::Values(vec![0.0]),
            output_type: Some(DataType::U8),
            ..Default::default()
        };
        let expected = warp(&[&src], &opts).unwrap();
        let RasterData::U8(expected_vals) = &expected.raster.data else {
            panic!("expected U8 output");
        };

        let rw = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], Some(0.0))
            .unwrap()
            .with_resolved_working_type(true);
        let region = (0, 0, w, h);
        let win = rw.source_window(region).unwrap();
        let (out, _) = rw.warp(region, win, &RasterData::F32(pixels), None, 0.0, false).unwrap();
        let RasterData::U8(got) = out else {
            panic!("expected U8 output");
        };
        assert_eq!(got, *expected_vals);
    }

    #[test]
    fn region_warp_source_extra_widens_source_window() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let (w, h) = (64, 64);
        let gt = [0.0, 1.0, 0.0, h as f64, 0.0, -1.0];
        let base = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], None)
            .unwrap()
            .with_grid_invariance(false);
        let widened = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], None)
            .unwrap()
            .with_grid_invariance(false)
            .with_source_extra(Some(4))
            .with_sample_steps_all(true);
        let region = (20, 20, 10, 10);
        let (bx, by, bw, bh) = base.source_window(region).unwrap();
        let (wx, wy, ww, wh) = widened.source_window(region).unwrap();
        assert_eq!((wx, wy, ww, wh), (bx - 4, by - 4, bw + 8, bh + 8));
    }

    #[test]
    fn region_warp_sample_steps_all_accepts_single_pixel_window_and_rejects_invalid_transform() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let (w, h) = (16, 16);
        let gt = [0.0, 1.0, 0.0, h as f64, 0.0, -1.0];
        let base = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], None)
            .unwrap()
            .with_grid_invariance(false);
        let all = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], None)
            .unwrap()
            .with_grid_invariance(false)
            .with_sample_steps_all(true);
        let region = (5, 7, 1, 1);
        let win = all.source_window(region).expect("1x1 window with SAMPLE_STEPS=ALL must succeed");
        assert_eq!(win, base.source_window(region).unwrap());
        let data = vec![42u8; win.2 * win.3];
        let (out, written) = all.warp(region, win, &RasterData::U8(data), None, 0.0, false).unwrap();
        assert_eq!(written, vec![true]);
        let RasterData::U8(vals) = out else { panic!("expected U8 output") };
        assert_eq!(vals, vec![42]);

        // A transform whose reverse fails everywhere must still be rejected even after grid retry.
        let geo = SpatialRef::from_epsg(4326).unwrap();
        let out_of_domain = RegionWarp::new(
            (w, h),
            [0.0, 1000.0, 0.0, 16000.0, 0.0, -1000.0],
            &srs,
            &geo,
            [0.0, 1.0, 0.0, 95.0, 0.0, -1.0],
            Resampling::Nearest,
            0.125,
            DataType::U8,
            vec![None],
            None,
        )
        .unwrap()
        .with_grid_invariance(false)
        .with_sample_steps_all(true);
        assert_eq!(out_of_domain.source_window((0, 0, 1, 1)), None);
    }

    #[test]
    fn region_warp_resolved_mode_rejects_partial_subset_with_dst_nodata() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let (w, h) = (8, 8);
        let gt = [0.0, 1.0, 0.0, h as f64, 0.0, -1.0];
        let region = (0, 0, w, h);

        let rw = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None, None], Some(7.0))
            .unwrap()
            .with_resolved_working_type(true);
        let win = rw.source_window(region).unwrap();
        let sn = win.2 * win.3;

        // Full 2-band selection succeeds and keeps [7, 9] intact (avoid_all_nodata across both bands).
        let mut full = Vec::with_capacity(2 * sn);
        full.extend(std::iter::repeat_n(7u8, sn));
        full.extend(std::iter::repeat_n(9u8, sn));
        let (out, _) = rw.warp_bands(region, win, &RasterData::U8(full), None, &[None, None], 7.0, false).unwrap();
        let RasterData::U8(vals) = out else { panic!("expected U8 output") };
        assert_eq!(&vals[..sn], &vec![7u8; sn]);
        assert_eq!(&vals[sn..], &vec![9u8; sn]);

        // Partial 1-band selection with dst_nodata is rejected (would nudge 7 to 6).
        assert!(rw.warp_bands(region, win, &RasterData::U8(vec![7u8; sn]), None, &[None], 7.0, false).is_err());

        // Partial 1-band selection without dst_nodata still succeeds.
        let rw_no_nd = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None, None], None)
            .unwrap()
            .with_resolved_working_type(true);
        let (sub_out, _) = rw_no_nd.warp_bands(region, win, &RasterData::U8(vec![7u8; sn]), None, &[None], 0.0, false).unwrap();
        let RasterData::U8(sub_vals) = sub_out else { panic!("expected U8 output") };
        assert_eq!(sub_vals, vec![7u8; sn]);
    }

    #[test]
    fn region_warp_resolved_working_type_drops_unusable_src_nodata() {
        let srs = SpatialRef::from_epsg(3857).unwrap();
        let (w, h) = (8, 8);
        let gt = [0.0, 1.0, 0.0, h as f64, 0.0, -1.0];
        let region = (0, 0, w, h);

        // Unusable src_nodata (-9999 on U8) must be dropped before working-type resolution so
        // dst_nodata=0 avoidance nudges valid 0s to 1 in U8 instead of -1 in I16 clamped to 0.
        let zeros = vec![0u8; w * h];
        let src =
            crate::ops::build_raster_data(Grid { width: w, height: h, geo_transform: gt }, RasterData::U8(zeros.clone()), 1, None, &srs)
                .unwrap();
        let opts = WarpOptions {
            dst_srs: Some(srs.clone()),
            dst_transform: Some(gt),
            size: Some((w, h)),
            resampling: Resampling::Nearest,
            src_nodata: Nodata::Values(vec![-9999.0]),
            dst_nodata: Nodata::Values(vec![0.0]),
            output_type: Some(DataType::U8),
            ..Default::default()
        };
        let expected = warp(&[&src], &opts).unwrap();
        let RasterData::U8(expected_vals) = &expected.raster.data else { panic!("expected U8 output") };
        assert_eq!(*expected_vals, vec![1u8; w * h]);

        let rw = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![Some(-9999.0)], Some(0.0))
            .unwrap()
            .with_resolved_working_type(true);
        let win = rw.source_window(region).unwrap();
        let (out, written) = rw.warp(region, win, &RasterData::U8(zeros.clone()), None, 0.0, false).unwrap();
        let RasterData::U8(got) = out else { panic!("expected U8 output") };
        assert_eq!(got, *expected_vals);
        assert!(written.iter().all(|w| *w));

        // Explicit validity mask is still honored when unusable src_nodata is dropped.
        let mut mask = vec![true; w * h];
        mask[0] = false;
        let mut mixed = zeros;
        mixed[0] = 10;
        let (masked_out, masked_written) = rw.warp(region, win, &RasterData::U8(mixed), Some(&mask), 0.0, false).unwrap();
        let RasterData::U8(masked_vals) = masked_out else { panic!("expected U8 output") };
        assert_eq!(masked_vals[0], 0);
        assert!(!masked_written[0]);
        assert!(masked_vals[1..].iter().all(|&v| v == 1));
        assert!(masked_written[1..].iter().all(|w| *w));

        // Representable src_nodata stays active and combines with an explicit validity mask.
        let mut rep_data = vec![20u8; w * h];
        rep_data[0] = 10;
        rep_data[1] = 5;
        let rw_rep = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![Some(5.0)], Some(0.0))
            .unwrap()
            .with_resolved_working_type(true);
        let win_rep = rw_rep.source_window(region).unwrap();
        let (rep_out, rep_written) = rw_rep.warp(region, win_rep, &RasterData::U8(rep_data), Some(&mask), 0.0, false).unwrap();
        let RasterData::U8(rep_vals) = rep_out else { panic!("expected U8 output") };
        assert_eq!(rep_vals[0], 0);
        assert!(!rep_written[0]);
        assert_eq!(rep_vals[1], 0);
        assert!(!rep_written[1]);
        assert!(rep_vals[2..].iter().all(|&v| v == 20));
        assert!(rep_written[2..].iter().all(|w| *w));
    }

    #[test]
    fn region_warp_and_warp_options_cancel_by_token_and_deadline() {
        use crate::cancel::{CancelToken, Cancellation};
        let (w, h) = (64usize, 64usize);
        let gt = [10.0, 0.01, 0.0, 50.0, 0.0, -0.01];
        let src_srs = SpatialRef::parse("EPSG:4326").unwrap();
        let dst_srs = SpatialRef::parse("EPSG:3857").unwrap();
        let src_data: Vec<u8> = (0..w * h).map(|i| (i % 251) as u8).collect();
        let src_ds = {
            let mut ds = super::super::build_raster_data(
                Grid { width: w, height: h, geo_transform: gt },
                RasterData::U8(src_data.clone()),
                1,
                None,
                &src_srs,
            )
            .unwrap();
            ds.set_geo_transform(gt);
            ds
        };

        // Pre-cancelled token and zero timeout stop RegionWarp across every resampling family.
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average, Resampling::Sum] {
            let rw = RegionWarp::new((w, h), gt, &src_srs, &src_srs, gt, resampling, 0.125, DataType::U8, vec![None], None).unwrap();
            let region = (0, 0, w, h);
            let win = rw.source_window(region).unwrap();
            let token = CancelToken::new();
            token.cancel();
            let cancel = Cancellation::from_token(token);
            let err = rw.warp_with_progress(region, win, &RasterData::U8(src_data.clone()), None, 0.0, false, Some(&cancel), None);
            assert!(matches!(err, Err(Error::Cancelled)), "{resampling:?}: {err:?}");

            let expired = Cancellation::from_timeout(std::time::Duration::ZERO);
            let err = rw.warp_with_progress(region, win, &RasterData::U8(src_data.clone()), None, 0.0, false, Some(&expired), None);
            assert!(matches!(err, Err(Error::Cancelled)), "{resampling:?}: {err:?}");

            // Active token + uncancelled progress succeeds and matches uncancelled output.
            let active = Cancellation::from_token(CancelToken::new());
            let (got, written) =
                rw.warp_with_progress(region, win, &RasterData::U8(src_data.clone()), None, 0.0, false, Some(&active), None).unwrap();
            let (expected, expected_written) = rw.warp(region, win, &RasterData::U8(src_data.clone()), None, 0.0, false).unwrap();
            assert_eq!(got.to_f64_vec(), expected.to_f64_vec(), "{resampling:?}");
            assert_eq!(written, expected_written, "{resampling:?}");
        }

        // WarpOptions::cancel cancels in-memory, windowed, and streamed warps and cleans partial output.
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.tif");
        crate::write_raster_dataset(&src_ds, input.to_str().unwrap(), &Default::default()).unwrap();
        let output = dir.path().join("cancelled.tif");
        let token = CancelToken::new();
        token.cancel();
        let opts = WarpOptions {
            dst_srs: Some(dst_srs),
            size: Some((48, 48)),
            cancel: Some(Cancellation::from_token(token)),
            ..Default::default()
        };
        assert!(matches!(warp(&[&src_ds], &opts), Err(Error::Cancelled)));
        assert!(matches!(warp_paths(&[input.to_str().unwrap().to_string()], &opts), Err(Error::Cancelled)));
        assert!(matches!(
            warp_to_path(&[input.to_str().unwrap().to_string()], &opts, output.to_str().unwrap(), &Default::default()),
            Err(Error::Cancelled)
        ));
        assert!(!output.exists(), "cancelled warp_to_path must not leave an output file");
    }

    #[test]
    fn streamed_sum_in_strips_reports_progress_on_calling_thread_and_cancels() {
        use std::sync::{Arc, Mutex};
        let (w, h) = (64usize, 64usize);
        let gt = [10.0, 0.01, 0.0, 50.0, 0.0, -0.01];
        let src_srs = SpatialRef::parse("EPSG:4326").unwrap();
        let src_data: Vec<u8> = (0..w * h).map(|i| ((i % 200) + 1) as u8).collect();
        let src_ds = {
            let mut ds = super::super::build_raster_data(
                Grid { width: w, height: h, geo_transform: gt },
                RasterData::U8(src_data),
                1,
                None,
                &src_srs,
            )
            .unwrap();
            ds.set_geo_transform(gt);
            ds
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("sum_in.tif");
        let output = dir.path().join("sum_out.tif");
        crate::write_raster_dataset(&src_ds, input.to_str().unwrap(), &Default::default()).unwrap();

        let caller_tid = std::thread::current().id();
        let seen = Arc::new(Mutex::new(Vec::<(f64, std::thread::ThreadId)>::new()));
        let seen_cb = seen.clone();
        let opts = WarpOptions {
            size: Some((1, 1)),
            resampling: Resampling::Sum,
            // Force `sum_strip_rows` to split the 64-row source window into multiple strips.
            memory_limit: 1024.0,
            progress: Some(ProgressCallback::from(move |frac| {
                let mut g = seen_cb.lock().unwrap();
                g.push((frac, std::thread::current().id()));
                if g.len() == 1 {
                    // Exceed INTRA_CHUNK_PROGRESS_INTERVAL so the very first strip triggers a report.
                    std::thread::sleep(INTRA_CHUNK_PROGRESS_INTERVAL + std::time::Duration::from_millis(10));
                    true
                } else {
                    false
                }
            })),
            ..Default::default()
        };
        let err = warp_to_path(&[input.to_str().unwrap().to_string()], &opts, output.to_str().unwrap(), &Default::default());
        assert!(matches!(err, Err(Error::Cancelled)), "expected Cancelled from streamed sum_in_strips, got: {err:?}");
        assert!(!output.exists(), "cancelled streamed sum_in_strips must not leave output file");
        let reports = seen.lock().unwrap();
        assert!(reports.len() >= 2, "expected at least 0.0 and one intermediate strip report, got: {reports:?}");
        assert_eq!(reports[0].0, 0.0);
        assert!(reports[1].0 > 0.0 && reports[1].0 < 1.0, "expected intermediate fraction in (0, 1), got: {:?}", reports[1]);
        assert!(reports.iter().all(|(_, tid)| *tid == caller_tid), "progress callback must run on calling thread");
    }

    /// Warping onto the source grid itself or onto a whole-pixel translation in the same CRS
    /// copies source pixels unchanged, matching GDAL 3.12's
    /// `GDALTransformIsTranslationOnPixelBoundaries()` fast path for `cubic_spline`, `lanczos`,
    /// `rms`, and the other resampling methods in both grid-invariant and chunk-dependent modes.
    #[test]
    fn cubic_spline_whole_pixel_aligned_grid_copies_source() {
        let srs = SpatialRef::from_epsg(32630).unwrap();
        let src_gt = [500_000.0, 10.0, 0.0, 4_000_000.0, 0.0, -10.0];
        let (w, h) = (16usize, 16usize);
        let mk_ds = |data: RasterData, nodata: Option<f64>| {
            let mut ds =
                super::super::build_raster_data(Grid { width: w, height: h, geo_transform: src_gt }, data, 1, nodata, &srs).unwrap();
            ds.set_geo_transform(src_gt);
            ds
        };

        // 1. Identity grid: float64, float32, uint8, uint16, int16 copy bit-for-bit in both modes.
        let f64_vals: Vec<f64> = (0..w * h).map(|i| ((i * 73 + 19) % 1000) as f64 + 0.125 * (i % 7) as f64 - 200.0).collect();
        let f32_vals: Vec<f32> = f64_vals.iter().map(|&v| v as f32).collect();
        let u8_vals: Vec<u8> = (0..w * h).map(|i| ((i * 37 + 11) % 256) as u8).collect();
        let u16_vals: Vec<u16> = (0..w * h).map(|i| ((i * 251 + 7) % 4000) as u16).collect();
        let i16_vals: Vec<i16> = (0..w * h).map(|i| ((i * 193) % 4000) as i16 - 2000).collect();

        for grid_invariant in [true, false] {
            for (dtype, data) in [
                (DataType::F64, RasterData::F64(f64_vals.clone())),
                (DataType::F32, RasterData::F32(f32_vals.clone())),
                (DataType::U8, RasterData::U8(u8_vals.clone())),
                (DataType::U16, RasterData::U16(u16_vals.clone())),
                (DataType::I16, RasterData::I16(i16_vals.clone())),
            ] {
                let ds = mk_ds(data.clone(), None);
                for resampling in [Resampling::CubicSpline, Resampling::Lanczos, Resampling::Rms] {
                    let opts = WarpOptions {
                        dst_srs: Some(srs.clone()),
                        dst_transform: Some(src_gt),
                        size: Some((w, h)),
                        resampling,
                        output_type: Some(dtype),
                        error_threshold: 0.0,
                        grid_invariant,
                        ..Default::default()
                    };
                    let out = warp(&[&ds], &opts).unwrap();
                    match (&data, &out.raster.data) {
                        (RasterData::F64(a), RasterData::F64(b)) => {
                            let ab: Vec<u64> = a.iter().map(|v| v.to_bits()).collect();
                            let bb: Vec<u64> = b.iter().map(|v| v.to_bits()).collect();
                            assert_eq!(bb, ab, "{resampling:?} F64 gi={grid_invariant}");
                        }
                        (RasterData::F32(a), RasterData::F32(b)) => {
                            let ab: Vec<u32> = a.iter().map(|v| v.to_bits()).collect();
                            let bb: Vec<u32> = b.iter().map(|v| v.to_bits()).collect();
                            assert_eq!(bb, ab, "{resampling:?} F32 gi={grid_invariant}");
                        }
                        (RasterData::U8(a), RasterData::U8(b)) => assert_eq!(b, a, "{resampling:?} U8 gi={grid_invariant}"),
                        (RasterData::U16(a), RasterData::U16(b)) => assert_eq!(b, a, "{resampling:?} U16 gi={grid_invariant}"),
                        (RasterData::I16(a), RasterData::I16(b)) => assert_eq!(b, a, "{resampling:?} I16 gi={grid_invariant}"),
                        _ => panic!("unexpected output type"),
                    }
                }
            }
        }

        // 2. Single bright impulse pixel (600 at centre of 5x5) stays 600 with 0 neighbours.
        let mut impulse = vec![0.0f64; 25];
        impulse[12] = 600.0;
        let mut imp_ds = super::super::build_raster_data(
            Grid { width: 5, height: 5, geo_transform: src_gt },
            RasterData::F64(impulse.clone()),
            1,
            None,
            &srs,
        )
        .unwrap();
        imp_ds.set_geo_transform(src_gt);
        for grid_invariant in [true, false] {
            let out = warp(
                &[&imp_ds],
                &WarpOptions {
                    dst_srs: Some(srs.clone()),
                    dst_transform: Some(src_gt),
                    size: Some((5, 5)),
                    resampling: Resampling::CubicSpline,
                    error_threshold: 0.0,
                    grid_invariant,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(out.raster.data.to_f64_vec(), impulse, "impulse gi={grid_invariant}");
        }

        // 3. Whole-pixel shift (+3, -2) running past the source edge: inside copies, outside stays nodata.
        let shifted_gt = [500_030.0, 10.0, 0.0, 4_000_020.0, 0.0, -10.0];
        let ds = mk_ds(RasterData::F64(f64_vals.clone()), None);
        for grid_invariant in [true, false] {
            let out = warp(
                &[&ds],
                &WarpOptions {
                    dst_srs: Some(srs.clone()),
                    dst_transform: Some(shifted_gt),
                    size: Some((w, h)),
                    resampling: Resampling::CubicSpline,
                    dst_nodata: Nodata::Values(vec![-9999.0]),
                    error_threshold: 0.0,
                    grid_invariant,
                    ..Default::default()
                },
            )
            .unwrap();
            let got = out.raster.data.to_f64_vec();
            for r in 0..h {
                for c in 0..w {
                    let sr = r as isize - 2;
                    let sc = c as isize + 3;
                    let expected = if (0..h as isize).contains(&sr) && (0..w as isize).contains(&sc) {
                        f64_vals[sr as usize * w + sc as usize]
                    } else {
                        -9999.0
                    };
                    assert_eq!(got[r * w + c].to_bits(), expected.to_bits(), "shift (+3,-2) ({r},{c}) gi={grid_invariant}");
                }
            }
            // RegionWarp / WarpedVRT path matches as well.
            let rw = RegionWarp::new(
                (w, h),
                src_gt,
                &srs,
                &srs,
                shifted_gt,
                Resampling::CubicSpline,
                0.0,
                DataType::F64,
                vec![None],
                Some(-9999.0),
            )
            .unwrap()
            .with_grid_invariance(grid_invariant);
            let win = rw.source_window((0, 0, w, h)).unwrap();
            assert_eq!(win, (3, 0, w - 3, h - 2), "minimal unpadded source window gi={grid_invariant}");
            let mut win_vals = Vec::with_capacity(win.2 * win.3);
            for r in win.1..win.1 + win.3 {
                win_vals.extend_from_slice(&f64_vals[r * w + win.0..r * w + win.0 + win.2]);
            }
            let (rw_out, _) = rw.warp((0, 0, w, h), win, &RasterData::F64(win_vals), None, -9999.0, false).unwrap();
            assert_eq!(rw_out.to_f64_vec(), got, "RegionWarp shift (+3,-2) gi={grid_invariant}");
        }

        // 4. Source nodata hole stays nodata and its neighbours keep their exact source values.
        let mut with_hole = f64_vals.clone();
        with_hole[8 * w + 8] = -9999.0;
        let hole_ds = mk_ds(RasterData::F64(with_hole.clone()), Some(-9999.0));
        for grid_invariant in [true, false] {
            let out = warp(
                &[&hole_ds],
                &WarpOptions {
                    dst_srs: Some(srs.clone()),
                    dst_transform: Some(src_gt),
                    size: Some((w, h)),
                    resampling: Resampling::CubicSpline,
                    src_nodata: Nodata::Values(vec![-9999.0]),
                    dst_nodata: Nodata::Values(vec![-9999.0]),
                    error_threshold: 0.0,
                    grid_invariant,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(out.raster.data.to_f64_vec(), with_hole, "nodata hole gi={grid_invariant}");
        }

        // 5. Identically rotated grid shifted by whole source pixels copies bit-for-bit.
        let rot_src = [500_000.0, 10.0, 2.0, 4_000_000.0, 2.0, -10.0];
        let (rx0, ry0) = apply_gt(&rot_src, 1.0, 2.0);
        let rot_dst = [rx0, 10.0, 2.0, ry0, 2.0, -10.0];
        let mut rot_ds =
            super::super::build_raster_data(Grid { width: 5, height: 5, geo_transform: src_gt }, RasterData::F64(impulse), 1, None, &srs)
                .unwrap();
        rot_ds.set_geo_transform(rot_src);
        let rot_out = warp(
            &[&rot_ds],
            &WarpOptions {
                dst_srs: Some(srs),
                dst_transform: Some(rot_dst),
                size: Some((5, 5)),
                resampling: Resampling::CubicSpline,
                error_threshold: 0.0,
                ..Default::default()
            },
        )
        .unwrap();
        let rot_vals = rot_out.raster.data.to_f64_vec();
        assert_eq!(rot_vals[1], 600.0);
        assert_eq!(rot_vals.iter().filter(|&&v| v != 0.0).count(), 1);
    }

    /// `is_pixel_translation` and `cubic_spline` follow GDAL 3.12's thresholds: identical pixel
    /// sizes (a 1 ULP change resamples), origin within `1e-6` source pixels of a whole pixel
    /// (`9.54e-7` px copies on both sides for 8 m, 10 m and 16 m pixels; `1.1e-6` px resamples),
    /// and matching rotation/shear terms.
    #[test]
    fn pixel_translation_thresholds_match_gdal() {
        let srs = SpatialRef::from_epsg(32630).unwrap();
        let mut impulse = vec![0.0f64; 25];
        impulse[12] = 600.0;
        let run = |src_gt: [f64; 6], dst_gt: [f64; 6]| -> Vec<f64> {
            let mut ds = super::super::build_raster_data(
                Grid { width: 5, height: 5, geo_transform: src_gt },
                RasterData::F64(impulse.clone()),
                1,
                None,
                &srs,
            )
            .unwrap();
            ds.set_geo_transform(src_gt);
            warp(
                &[&ds],
                &WarpOptions {
                    dst_srs: Some(srs.clone()),
                    dst_transform: Some(dst_gt),
                    size: Some((5, 5)),
                    resampling: Resampling::CubicSpline,
                    error_threshold: 0.0,
                    ..Default::default()
                },
            )
            .unwrap()
            .raster
            .data
            .to_f64_vec()
        };

        for pix in [8.0, 10.0, 16.0] {
            let src_gt = [500_000.0, pix, 0.0, 4_000_000.0, 0.0, -pix];
            for sign in [-1.0, 1.0] {
                let inside = [500_000.0 + sign * 9.54e-7 * pix, pix, 0.0, 4_000_000.0, 0.0, -pix];
                assert!(is_pixel_translation(&src_gt, &inside), "pix={pix} sign={sign} 9.54e-7");
                let out_in = run(src_gt, inside);
                assert_eq!(out_in[12], 600.0, "pix={pix} sign={sign} 9.54e-7 should copy");

                let outside = [500_000.0 + sign * 1.1e-6 * pix, pix, 0.0, 4_000_000.0, 0.0, -pix];
                assert!(!is_pixel_translation(&src_gt, &outside), "pix={pix} sign={sign} 1.1e-6");
                let out_out = run(src_gt, outside);
                // GDAL 3.12.1 reference at +1.1e-6 px on 10 m pixels: 266.6666666661828.
                assert!((out_out[12] - 266.6666666661828).abs() < 1e-6, "pix={pix} sign={sign} 1.1e-6 got {}", out_out[12]);
            }
        }

        // Pixel size one ULP larger or smaller resamples.
        let src_gt = [500_000.0, 10.0, 0.0, 4_000_000.0, 0.0, -10.0];
        let one_ulp_up = f64::from_bits(10.0_f64.to_bits() + 1);
        let one_ulp_down = f64::from_bits(10.0_f64.to_bits() - 1);
        for px in [one_ulp_up, one_ulp_down] {
            let dst_gt = [500_000.0, px, 0.0, 4_000_000.0, 0.0, -10.0];
            assert!(!is_pixel_translation(&src_gt, &dst_gt));
            let out = run(src_gt, dst_gt);
            assert!((out[12] - 600.0 * 4.0 / 9.0).abs() < 1e-6, "1 ulp pixel size should resample, got {}", out[12]);
        }
    }

    /// Controls: a half-pixel shift and a 2x upsample are not pixel translations and keep matching
    /// GDAL 3.12.1's `cubic_spline` kernel in both `grid_invariant` modes.
    #[test]
    fn cubic_spline_subpixel_shift_and_upsample_match_gdal() {
        let srs = SpatialRef::from_epsg(32630).unwrap();
        let src_gt = [500_000.0, 10.0, 0.0, 4_000_000.0, 0.0, -10.0];
        let mut impulse = vec![0.0f64; 25];
        impulse[12] = 600.0;
        let mut ds =
            super::super::build_raster_data(Grid { width: 5, height: 5, geo_transform: src_gt }, RasterData::F64(impulse), 1, None, &srs)
                .unwrap();
        ds.set_geo_transform(src_gt);

        // GDAL 3.12.1 reference for 0.5 px shift onto (500005, 10, 0, 3999995, 0, -10), 4x4.
        let expected_half = [
            0.27161611589,
            6.117021276596,
            6.117021276596,
            0.27161611589,
            6.117021276596,
            137.760416666667,
            137.760416666667,
            6.117021276596,
            6.117021276596,
            137.760416666667,
            137.760416666667,
            6.117021276596,
            0.27161611589,
            6.117021276596,
            6.117021276596,
            0.27161611589,
        ];
        // GDAL 3.12.1 reference for 2x upsample centre 4x4 (rows 3..7, cols 3..7 of 10x10).
        let expected_2x_centre = [
            59.574381510417,
            115.702311197917,
            115.702311197917,
            59.574381510417,
            115.702311197917,
            224.711100260417,
            224.711100260417,
            115.702311197917,
            115.702311197917,
            224.711100260417,
            224.711100260417,
            115.702311197917,
            59.574381510417,
            115.702311197917,
            115.702311197917,
            59.574381510417,
        ];

        for grid_invariant in [true, false] {
            let half = warp(
                &[&ds],
                &WarpOptions {
                    dst_srs: Some(srs.clone()),
                    dst_transform: Some([500_005.0, 10.0, 0.0, 3_999_995.0, 0.0, -10.0]),
                    size: Some((4, 4)),
                    resampling: Resampling::CubicSpline,
                    error_threshold: 0.0,
                    grid_invariant,
                    ..Default::default()
                },
            )
            .unwrap()
            .raster
            .data
            .to_f64_vec();
            for (i, (&got, &exp)) in half.iter().zip(&expected_half).enumerate() {
                assert!((got - exp).abs() < 1e-11, "half-px[{i}] gi={grid_invariant}: got {got}, exp {exp}");
            }

            let up = warp(
                &[&ds],
                &WarpOptions {
                    dst_srs: Some(srs.clone()),
                    dst_transform: Some([500_000.0, 5.0, 0.0, 4_000_000.0, 0.0, -5.0]),
                    size: Some((10, 10)),
                    resampling: Resampling::CubicSpline,
                    error_threshold: 0.0,
                    grid_invariant,
                    ..Default::default()
                },
            )
            .unwrap()
            .raster
            .data
            .to_f64_vec();
            for r in 0..4 {
                for c in 0..4 {
                    let got = up[(r + 3) * 10 + (c + 3)];
                    let exp = expected_2x_centre[r * 4 + c];
                    assert!((got - exp).abs() < 1e-11, "2x({r},{c}) gi={grid_invariant}: got {got}, exp {exp}");
                }
            }
        }
    }

    #[test]
    fn sum_near_integer_translation_respects_copy_eligibility() {
        let srs = SpatialRef::from_epsg(32632).unwrap();

        // 1. Sum with sum_scale=1.0 and 5e-7 px shift copies exact source pixels under both
        //    default memory and memory_limit=1.0 (not taking polygon sum_in_strips).
        let src2 = [10.0_f64, 20.0, 30.0, 40.0];
        let gt2 = [0.0, 1.0, 0.0, 2.0, 0.0, -1.0];
        let dst_gt2 = [5e-7, 1.0, 0.0, 2.0, 0.0, -1.0];
        let mut ds2 = super::super::build_raster_data(
            Grid { width: 2, height: 2, geo_transform: gt2 },
            RasterData::F64(src2.to_vec()),
            1,
            None,
            &srs,
        )
        .unwrap();
        ds2.set_geo_transform(gt2);
        for mem in [64.0 * 1024.0 * 1024.0, 1.0] {
            let out = warp(
                &[&ds2],
                &WarpOptions {
                    dst_srs: Some(srs.clone()),
                    dst_transform: Some(dst_gt2),
                    size: Some((2, 2)),
                    resampling: Resampling::Sum,
                    error_threshold: 0.0,
                    memory_limit: mem,
                    ..Default::default()
                },
            )
            .unwrap()
            .raster
            .data
            .to_f64_vec();
            assert_eq!(out, src2, "sum_scale=1.0 copy drifted under memory_limit={mem}");
        }

        // 2. Sum with sum_scale=4.0 and 5e-7 px shift is NOT eligible for direct copy, so
        //    RegionWarp planning must retain polygon padding and match full-grid warp.
        let mut src16 = vec![0.0_f64; 16 * 16];
        for r in 0..16 {
            src16[r * 16 + 6] = 1e6;
        }
        let gt16 = [0.0, 1.0, 0.0, 16.0, 0.0, -1.0];
        let dst_gt16 = [5e-7, 1.0, 0.0, 16.0, 0.0, -1.0];
        let mut ds16 = super::super::build_raster_data(
            Grid { width: 16, height: 16, geo_transform: gt16 },
            RasterData::F64(src16.clone()),
            1,
            None,
            &srs,
        )
        .unwrap();
        ds16.set_geo_transform(gt16);
        let full = warp(
            &[&ds16],
            &WarpOptions {
                dst_srs: Some(srs.clone()),
                dst_transform: Some(dst_gt16),
                size: Some((16, 16)),
                resampling: Resampling::Sum,
                sum_scale: 4.0,
                error_threshold: 0.0,
                ..Default::default()
            },
        )
        .unwrap()
        .raster
        .data
        .to_f64_vec();

        let rw = RegionWarp::new((16, 16), gt16, &srs, &srs, dst_gt16, Resampling::Sum, 0.0, DataType::F64, vec![None], None)
            .unwrap()
            .with_sum_scale(4.0);
        let (sx, sy, sw, sh) = rw.source_window((4, 4, 2, 2)).unwrap();
        assert!(sx + sw > 6, "scaled sum region window ({sx},{sy},{sw},{sh}) must retain column 6 padding");
        let mut win_data = Vec::with_capacity(sw * sh);
        for r in sy..sy + sh {
            win_data.extend_from_slice(&src16[r * 16 + sx..r * 16 + sx + sw]);
        }
        let (reg_data, _) = rw.warp((4, 4, 2, 2), (sx, sy, sw, sh), &RasterData::F64(win_data), None, 0.0, false).unwrap();
        let reg = reg_data.to_f64_vec();
        for r in 0..2 {
            for c in 0..2 {
                let got = reg[r * 2 + c];
                let exp = full[(4 + r) * 16 + (4 + c)];
                assert!((got - exp).abs() <= 1e-9, "scaled sum region({r},{c}): got {got}, exp {exp}");
            }
        }
    }
}
