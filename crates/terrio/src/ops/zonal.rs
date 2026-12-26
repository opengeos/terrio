//! Per-polygon statistics across raster bands. Zones are evaluated independently, so overlapping
//! zones can include the same pixel. Binary membership uses the GDAL-compatible rasterizer;
//! fractional membership uses polygon/cell areas, agreeing with GDAL 3.13.3 within documented
//! tolerances except for median and empty-zone sums. Zones are computed once per distinct raster
//! grid; rasters are read lazily, strip by strip, and only where zones lie.

#[cfg(feature = "vector-ops")]
#[path = "zonal_fractional.rs"]
mod fractional;
#[path = "zonal_index.rs"]
mod index;
#[path = "zonal_weighted_median.rs"]
mod quantiles;
#[path = "zonal_reduce.rs"]
mod reduce;

use super::rasterize::Grid;
use crate::crs::SpatialRef;
use crate::raster::RasterData;
use crate::{Error, FieldDef, FieldType, FieldValue, Geometry, Layer, LazyRaster, Result, Window};
use std::sync::{Arc, Mutex};

/// A statistic for [`zonal_stats`]. Standard deviation is the population standard deviation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Statistic {
    /// Number of finite, non-nodata pixels; fractional mode sums their coverage fractions as a Real.
    /// Zero when no valid pixels contribute.
    Count,
    /// Minimum pixel value.
    Min,
    /// Maximum pixel value.
    Max,
    /// Arithmetic mean: the sum over the count (coverage-weighted in fractional mode), as
    /// exactextract computes it; infinite, like the sum, when the sum overflows.
    Mean,
    /// Sum of pixel values.
    Sum,
    /// Population standard deviation.
    StdDev,
    /// Median; the mean of the two middle values for an even binary count.
    /// Fractional mode uses exactextract's interpolated coverage-weighted median.
    Median,
    /// Mean weighted by coverage and a second raster.
    WeightedMean,
    /// Sum weighted by coverage and a second raster.
    WeightedSum,
    /// Population standard deviation weighted by coverage and a second raster.
    WeightedStdDev,
    /// Population variance (coverage-weighted in fractional mode).
    Variance,
    /// Coefficient of variation: standard deviation divided by the mean; null when the mean is 0.
    Cv,
    /// Quantile at this percentage (0 to 100). Centre/all-touched pixels interpolate linearly
    /// (numpy's default); fractional mode uses exactextract 0.3.0's weighted quantile. The 50th
    /// percentile equals [`Statistic::Median`].
    Quantile(f64),
    /// Value with the largest total coverage (pixel count in binary modes); ties take the larger value.
    Mode,
    /// Value with the smallest total coverage; ties take the smaller value.
    Minority,
    /// Number of distinct values, an Integer; 0 when no valid pixels contribute.
    Variety,
    /// Share of the zone's valid pixels (their coverage in fractional mode) equal to this value,
    /// from 0 to 1: exactextract 0.3.0's `frac` for that value. 0 when the value is absent. Values are
    /// compared exactly: a Float32 raster's non-integer value matches only as its Float32 value.
    Frac(f64),
    /// Share of the zone that its valid pixels cover, from 0 to 1: the share of its pixels on the
    /// raster (of their coverage in fractional mode) that are valid, times the share of its area
    /// that is on the raster. 0 when no valid pixels contribute.
    ValidFraction,
}

impl Statistic {
    /// Parses count/min/max/mean/sum/stddev/median/variance/cv/mode/minority/variety/valid_fraction,
    /// `quantile_P` (P a percentage from 0 to 100, such as `quantile_25` or `quantile_2.5`) or
    /// weighted_mean/weighted_sum/weighted_stddev, or `frac_V` (V a finite pixel value, such as
    /// `frac_41`). Aliases: `majority` (mode), `var`, `coefficient_of_variation`.
    pub fn parse(name: &str) -> Result<Self> {
        let lower = name.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("frac_") {
            return match v.parse::<f64>() {
                Ok(v) if v.is_finite() => Ok(Self::Frac(v)),
                _ => Err(Error::InvalidArgument(format!("'{name}' must be frac_V with V a finite pixel value"))),
            };
        }
        if let Some(p) = lower.strip_prefix("quantile_") {
            return match p.parse::<f64>() {
                Ok(p) if (0.0..=100.0).contains(&p) => Ok(Self::Quantile(p)),
                _ => Err(Error::InvalidArgument(format!("quantile '{name}' must be quantile_P with P from 0 to 100"))),
            };
        }
        Ok(match lower.as_str() {
            "count" => Self::Count,
            "min" => Self::Min,
            "max" => Self::Max,
            "mean" => Self::Mean,
            "sum" => Self::Sum,
            "stddev" | "std" | "stdev" => Self::StdDev,
            "median" => Self::Median,
            "weighted_mean" => Self::WeightedMean,
            "weighted_sum" => Self::WeightedSum,
            "weighted_stddev" | "weighted_stdev" => Self::WeightedStdDev,
            "variance" | "var" => Self::Variance,
            "cv" | "coefficient_of_variation" => Self::Cv,
            "mode" | "majority" => Self::Mode,
            "minority" => Self::Minority,
            "variety" => Self::Variety,
            "valid_fraction" => Self::ValidFraction,
            "frac" => return Err(Error::InvalidArgument("frac needs the value: frac_V, such as frac_41".into())),
            _ => return Err(Error::InvalidArgument(format!("unknown zonal statistic '{name}'"))),
        })
    }

    /// Whether this statistic uses the optional weighting raster.
    pub fn uses_weights(self) -> bool {
        matches!(self, Self::WeightedMean | Self::WeightedSum | Self::WeightedStdDev)
    }

    /// The suffix used in output field names.
    pub fn name(self) -> String {
        if let Self::Quantile(p) = self {
            return format!("quantile_{p}");
        }
        if let Self::Frac(v) = self {
            return format!("frac_{v}");
        }
        match self {
            Self::Count => "count",
            Self::Min => "min",
            Self::Max => "max",
            Self::Mean => "mean",
            Self::Sum => "sum",
            Self::StdDev => "stddev",
            Self::Median => "median",
            Self::WeightedMean => "weighted_mean",
            Self::WeightedSum => "weighted_sum",
            Self::WeightedStdDev => "weighted_stddev",
            Self::Variance => "variance",
            Self::Cv => "cv",
            Self::Mode => "mode",
            Self::Minority => "minority",
            Self::Variety => "variety",
            Self::ValidFraction => "valid_fraction",
            Self::Quantile(_) | Self::Frac(_) => unreachable!(),
        }
        .into()
    }

    /// Whether this statistic needs the zone's values sorted (median, quantiles, mode, ...).
    fn needs_values(self) -> bool {
        matches!(self, Self::Median | Self::Quantile(_) | Self::Mode | Self::Minority | Self::Variety | Self::Frac(_))
    }
}

/// A raster read lazily, and the bands to summarize from it.
#[derive(Debug)]
pub struct ZonalSource {
    /// The raster: open, or a path opened while it is read.
    pub raster: ZonalRaster,
    /// Bands, in output order.
    pub bands: Vec<ZonalBand>,
}

/// The raster of a [`ZonalSource`].
#[derive(Debug)]
pub enum ZonalRaster {
    /// Any raster terrio opens: a local or remote COG, a STAC asset, Zarr, or one in memory
    /// (`LazyRaster::from(dataset)`).
    Open(LazyRaster),
    /// A path or URL, opened for its header and again while the source is reduced: a list of
    /// thousands of files keeps open only those being read, within the open-file limit.
    Path(String),
    /// A path whose header is read already ([`ZonalRaster::with_headers`]), opened again only while
    /// the source is reduced.
    Described(DescribedRaster),
}

/// A path and the header its raster had when [`ZonalRaster::with_headers`] opened it.
#[derive(Debug)]
pub struct DescribedRaster {
    path: String,
    /// Boxed: far larger than the other rasters of a [`ZonalRaster`].
    header: Box<(crate::RasterDataset, index::GridKey)>,
}

impl ZonalRaster {
    /// The same rasters, with the header of each path read, a few at a time: their
    /// [`band_count`](Self::band_count) is then known, and [`zonal_stats`] does not open them for
    /// their headers again. Files are closed again, as for a [`ZonalRaster::Path`].
    ///
    /// ```no_run
    /// use terrio::ops::zonal::{ZonalBand, ZonalRaster, ZonalSource, zonal_stats};
    /// let zones = terrio::open_vector("counties.gpkg", &Default::default())?;
    /// let rasters = ZonalRaster::with_headers(vec![ZonalRaster::Path("image.tif".into())])?;
    /// // Every band of each raster.
    /// let mut sources: Vec<_> = rasters
    ///     .into_iter()
    ///     .map(|raster| {
    ///         let bands = 1..=raster.band_count().unwrap_or(1);
    ///         ZonalSource { bands: bands.map(|b| ZonalBand::new(b, format!("image_b{b}"))).collect(), raster }
    ///     })
    ///     .collect();
    /// let stats = zonal_stats(&zones.layers[0], &mut sources, &Default::default())?;
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn with_headers(rasters: Vec<Self>) -> Result<Vec<Self>> {
        let headers = {
            let paths: Vec<Option<&str>> =
                rasters.iter().map(|r| if let Self::Path(path) = r { Some(path.as_str()) } else { None }).collect();
            open_headers(&paths)?
        };
        rasters
            .into_iter()
            .zip(headers)
            .map(|(raster, header)| match (raster, header) {
                (Self::Path(path), Some((header, warnings))) => {
                    warnings.into_iter().for_each(crate::warnings::warn);
                    Ok(Self::Described(DescribedRaster { path, header: Box::new(header?) }))
                }
                (raster, _) => Ok(raster),
            })
            .collect()
    }

    /// The number of bands, complex ones counted once: `None` for a [`ZonalRaster::Path`], whose header is not read yet.
    pub fn band_count(&self) -> Option<usize> {
        match self {
            Self::Open(raster) => Some(raster.header().band_count()),
            Self::Described(raster) => Some(raster.header.0.band_count()),
            Self::Path(_) => None,
        }
    }

    /// The path of a raster opened only while it is read.
    pub(crate) fn path(&self) -> Option<&str> {
        match self {
            Self::Open(_) => None,
            Self::Path(path) | Self::Described(DescribedRaster { path, .. }) => Some(path),
        }
    }
}

/// The header and grid of a raster, or why it did not open, and the warnings of its opening.
type OpenedHeader = (Result<(crate::RasterDataset, index::GridKey)>, Vec<String>);

/// Opens each path for its header, a few at a time, and closes it again. The warnings of their
/// opening are returned, to be recorded on the calling thread. The threads of `map_waiting` see
/// the calling thread's options (an `Env`'s driver allow-list among them), which pool threads
/// would not.
fn open_headers(paths: &[Option<&str>]) -> Result<Vec<Option<OpenedHeader>>> {
    // Keep small header batches on the caller, as before context propagation was added.
    let threads = if paths.len() >= 4 { crate::par::threads() } else { 1 };
    crate::par::map_waiting(paths.len(), threads, |i| {
        Ok(paths[i].map(|path| {
            let header = crate::open_raster_lazy(path).map(|r| (r.header(), index::GridKey::of(&r)));
            (header, crate::warnings::take())
        }))
    })
}

impl From<LazyRaster> for ZonalRaster {
    fn from(raster: LazyRaster) -> Self {
        Self::Open(raster)
    }
}

/// A band to summarize and its output names.
#[derive(Debug, Clone)]
pub struct ZonalBand {
    /// Band, numbered from 1.
    pub band: usize,
    /// Output fields are `prefix_STATISTIC`. Name collisions get `_2`, `_3`, etc.
    pub prefix: String,
    /// Optional time label (an ISO 8601 date or free text), kept by outputs with a time dimension.
    pub time: Option<String>,
    /// Optional band label (such as `B04`), kept by outputs with a band dimension.
    pub label: Option<String>,
}

impl ZonalBand {
    /// A band without labels.
    pub fn new(band: usize, prefix: impl Into<String>) -> Self {
        Self { band, prefix: prefix.into(), time: None, label: None }
    }
}

/// The field prefix of a labelled band: `time_label`, or `label` alone, with every character
/// outside `[A-Za-z0-9_]` replaced by `_` (`("2024-07-01", "B04")` gives `2024_07_01_B04`).
pub fn label_prefix(time: Option<&str>, label: &str) -> String {
    let joined = match time {
        Some(time) => format!("{time}_{label}"),
        None => label.to_string(),
    };
    joined.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect()
}

/// The time label of an ISO 8601 date-time from Python or JavaScript, named alike on every
/// surface: a UTC offset `+00:00` is `Z`, a zero fraction of a second is dropped
/// (`06:30:00.000Z` is `06:30:00Z`), and midnight, naive or UTC, is the date alone.
pub fn time_text(iso: &str) -> String {
    let mut t = iso.trim().to_string();
    if let Some(utc) = t.strip_suffix("+00:00") {
        t = format!("{utc}Z");
    }
    if let Some(dot) = t.rfind('.').filter(|&d| t[..d].contains('T')) {
        let end = t[dot + 1..].find(|c: char| !c.is_ascii_digit()).map_or(t.len(), |e| dot + 1 + e);
        if end > dot + 1 && t[dot + 1..end].bytes().all(|b| b == b'0') {
            t.replace_range(dot..end, "");
        }
    }
    for midnight in ["T00:00:00Z", "T00:00:00"] {
        if let Some(day) = t.strip_suffix(midnight) {
            return day.to_string();
        }
    }
    t
}

/// The bands of one labelled input (a CLI `--inputs` row, a Python dict, a JavaScript object):
/// each of `bands`, its fields named by [`label_prefix`] when the input has a time or a label,
/// else `unlabelled(band)`. A label given to several bands is suffixed with each band's number
/// (`B04_b1`, `B04_b2`), so that their fields say which band they hold. A band's `label` is
/// set only when the input gives one. Blank times and labels are absent, as an empty `--inputs`
/// cell is.
pub fn labelled_bands(bands: &[usize], time: Option<&str>, label: Option<&str>, unlabelled: impl Fn(usize) -> String) -> Vec<ZonalBand> {
    let (time, label) = (time.filter(|t| !t.trim().is_empty()), label.filter(|l| !l.trim().is_empty()));
    bands
        .iter()
        .map(|&band| {
            let name = match label {
                Some(label) if bands.len() > 1 => format!("{label}_b{band}"),
                Some(label) => label.to_string(),
                None => format!("b{band}"),
            };
            let prefix = if time.is_some() || label.is_some() { label_prefix(time, &name) } else { unlabelled(band) };
            ZonalBand { band, prefix, time: time.map(String::from), label: label.map(|_| name) }
        })
        .collect()
}

/// A weighting raster band, shared by every source. Its grid and CRS must match every value raster.
#[derive(Debug, Clone)]
pub struct ZonalWeight {
    /// Nonnegative weights; nodata/nonfinite weights make weighted statistics null. Each reader
    /// takes its own handle (`LazyRaster::shared`).
    pub raster: Arc<Mutex<LazyRaster>>,
    /// Band, numbered from 1.
    pub band: usize,
}

impl ZonalWeight {
    /// A weighting band of `raster`.
    pub fn new(raster: LazyRaster, band: usize) -> Self {
        Self { raster: Arc::new(Mutex::new(raster)), band }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, LazyRaster>> {
        self.raster.lock().map_err(|_| Error::InvalidArgument("the weighting raster lock is poisoned".into()))
    }
}

/// Pixel inclusion and statistics for [`zonal_stats`].
#[derive(Debug, Clone)]
pub struct ZonalOptions {
    /// Use exact polygon/cell intersection areas in pixel coordinates, rather than a binary mask.
    pub fractional: bool,
    /// Optional second raster for weighted_mean, weighted_sum and weighted_stddev.
    pub weights: Option<ZonalWeight>,
    /// Statistics to calculate, in output order. Default: count, min, max, mean, sum, stddev.
    pub stats: Vec<Statistic>,
    /// Include every pixel touched by the polygon, instead of pixels whose centres are inside.
    pub all_touched: bool,
    /// Reproject output geometries after computing statistics on the original zones.
    pub dst_srs: Option<SpatialRef>,
    /// Round only newly computed floating statistics to 0–15 decimal places, ties away from zero.
    /// Integer counts and source attributes are unchanged. Trailing zero display is format-dependent.
    pub decimal_places: Option<u8>,
}

impl Default for ZonalOptions {
    fn default() -> Self {
        Self {
            stats: vec![Statistic::Count, Statistic::Min, Statistic::Max, Statistic::Mean, Statistic::Sum, Statistic::StdDev],
            all_touched: false,
            fractional: false,
            weights: None,
            dst_srs: None,
            decimal_places: None,
        }
    }
}

/// Holds `bytes` of the values budget that the passes of all sources share, waiting while other
/// passes hold it, until dropped. A pass always runs when no other holds any, so the values held
/// together stay within `VALUES_PER_PASS`, or within one pass's when that is larger.
fn hold_values(budget: &(Mutex<usize>, std::sync::Condvar), bytes: usize) -> Result<impl Drop + '_> {
    struct Held<'a>(&'a (Mutex<usize>, std::sync::Condvar), usize);
    impl Drop for Held<'_> {
        fn drop(&mut self) {
            if let Ok(mut used) = self.0.0.lock() {
                *used -= self.1;
            }
            self.0.1.notify_all();
        }
    }
    let lock = || Error::InvalidArgument("zonal values budget lock poisoned".into());
    let (used, released) = budget;
    let mut held = used.lock().map_err(|_| lock())?;
    while bytes > 0 && *held > 0 && *held + bytes > VALUES_PER_PASS {
        held = released.wait(held).map_err(|_| lock())?;
    }
    *held += bytes;
    Ok(Held(budget, bytes))
}

/// The most bytes of zone values that the passes of all sources hold together, for statistics
/// that keep values (median, quantiles, mode, minority, variety, frac); one pass may exceed it when it
/// runs alone. While a zone finishes, binning one band's values by value adds up to 16 bytes per
/// pixel of that zone, and 8 more for the ranks of a median or quantile. Small in unit tests, so that they reduce bands in several passes.
const VALUES_PER_PASS: usize = if cfg!(test) { 64 } else { 1 << 30 };

/// Errors on a repeated statistic, a quantile outside 0 to 100, a non-finite frac value, or a
/// zone that is not a polygon or has non-finite coordinates.
fn check_stats_and_zones(stats: &[Statistic], zones: &Layer) -> Result<()> {
    for (i, stat) in stats.iter().enumerate() {
        // Checked first: NaN is never equal to itself, so two would pass the duplicate check.
        if let Statistic::Frac(v) = stat
            && !v.is_finite()
        {
            return Err(Error::InvalidArgument(format!("frac value {v} is not a finite pixel value")));
        }
        if stats[..i].contains(stat) {
            return Err(Error::InvalidArgument(format!("duplicate statistic '{}'", stat.name())));
        }
        if let Statistic::Quantile(p) = stat
            && !(0.0..=100.0).contains(p)
        {
            return Err(Error::InvalidArgument(format!("quantile percentage {p} is not between 0 and 100")));
        }
    }
    for f in &zones.features {
        if let Some(g) = &f.geometry {
            if !matches!(g, Geometry::Polygon { .. } | Geometry::MultiPolygon(_)) {
                return Err(Error::InvalidArgument(format!("zone {} is not a polygon or multipolygon", f.fid)));
            }
            if g.all_coords().iter().any(|c| !c.x.is_finite() || !c.y.is_finite()) {
                return Err(Error::InvalidArgument(format!("zone {} has non-finite XY coordinates", f.fid)));
            }
        }
    }
    Ok(())
}

/// Rows read at a time: terrio's strip size for `bands` of this raster (about 8 MB of values, or
/// a row of blocks when larger), as other operations that read by strips use.
fn strip_rows(raster: &LazyRaster, bands: usize) -> usize {
    super::strips::small_strip_rows(raster.width(), bands, raster.data_type().size_bytes(), raster.block_size().map(|(_, h)| h))
}

/// Adds statistics for each zone and raster band, preserving source geometry by default, Z/M, attributes,
/// feature IDs and CRS. Zones must be polygons or multipolygons; null/empty geometries and zones
/// with no valid contributing pixels have count 0 and null values for the other statistics
/// (`variety` is 0). Nodata and non-finite pixels are excluded. Holes are excluded; overlapping
/// zones are evaluated independently. Statistics use f64 values; integers above 2^53 can lose precision.
///
/// Zones are computed once per distinct grid (dimensions, geotransform and CRS) and shared by
/// every source on it. Sources are read lazily in strips of whole block rows, skipping strips
/// without zones, so rasters are never loaded whole. Median, quantiles, mode, minority, variety and frac
/// keep the values of each zone being reduced, for every band of every source read at once (as
/// many as the pool has threads): memory grows with zone size, not with the raster. Of 8- and
/// 16-bit integer bands, a zone of at least as many pixels as the type has values (256 or 65,536)
/// counts them in a histogram (2 or 512 KiB) instead. Results are the same, but with fractional
/// coverage: a counted zone sums its coverages in another order, so their rounding can change its
/// quantiles in the last digits, or which of two values whose coverage sums tie within rounding is
/// its mode or minority.
///
/// `dst_srs` reprojects output geometries after analysis; `decimal_places` rounds only newly
/// computed floating statistics. Both are optional and leave integer counts and source attributes intact.
/// Raster grids may be rotated or south-up and use different CRSs. Each boundary is reprojected
/// into each raster's CRS before rasterization; a boundary transformation failure is an error.
/// Missing CRSs are accepted only when both zone and raster CRS are missing. Curved edges are
/// not densified during reprojection. Complex rasters and geolocation arrays are unsupported.
///
/// ```no_run
/// use terrio::ops::zonal::{zonal_stats, ZonalBand, ZonalSource};
/// let zones = terrio::open_vector("counties.gpkg", &Default::default())?;
/// let dem = terrio::open_raster_lazy("dem.tif")?;
/// let mut sources = [ZonalSource { raster: dem.into(), bands: vec![ZonalBand::new(1, "elevation")] }];
/// let stats = zonal_stats(&zones.layers[0], &mut sources, &Default::default())?;
/// terrio::write_vector(&[stats], "statistics.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn zonal_stats(zones: &Layer, sources: &mut [ZonalSource], options: &ZonalOptions) -> Result<Layer> {
    super::sample::validate_decimal_places(options.decimal_places)?;
    let mut out = zones.clone();
    let mut columns = Vec::new();
    for source in sources.iter() {
        let mut source_columns = Vec::new();
        for band in &source.bands {
            if band.prefix.trim().is_empty() {
                return Err(Error::InvalidArgument("zonal field prefixes cannot be empty".into()));
            }
            let mut indices = Vec::new();
            for &stat in &options.stats {
                let name = super::geometry::unique_field(&out, &format!("{}_{}", band.prefix, stat.name()));
                indices.push(out.schema.len());
                out.schema.add_field(FieldDef::new(
                    name,
                    if (stat == Statistic::Count && !options.fractional) || stat == Statistic::Variety {
                        FieldType::Integer
                    } else {
                        FieldType::Float
                    },
                ));
            }
            source_columns.push(indices);
        }
        columns.push(source_columns);
    }
    for f in &mut out.features {
        f.attributes.resize(out.schema.len(), FieldValue::Null);
    }
    let out = Mutex::new(out);
    zonal_stats_with(zones, sources, options, &|stats| {
        let mut out = out.lock().map_err(|_| Error::InvalidArgument("zonal output lock poisoned".into()))?;
        for (stat_values, &column) in stats.values.into_iter().zip(&columns[stats.source][stats.band]) {
            for (feature, value) in out.features.iter_mut().zip(stat_values) {
                feature.attributes[column] = value;
            }
        }
        Ok(())
    })?;
    let out = out.into_inner().map_err(|_| Error::InvalidArgument("zonal output lock poisoned".into()))?;
    super::sample::finish_output(out, zones.schema.len(), options.dst_srs.as_ref(), options.decimal_places)
}

/// Computes [`zonal_stats`] while restoring logical band order after a caller groups sources.
///
/// `positions[k]` is the destination band slot of flattened source-band `k`. It must be a
/// permutation of `0..total_bands`; validation precedes raster I/O. Zone fields, feature IDs,
/// geometries and statistic order are preserved. Collision suffixes are assigned in source
/// order before the appended statistic blocks are reordered.
pub fn zonal_stats_with_band_order(
    zones: &Layer,
    sources: &mut [ZonalSource],
    options: &ZonalOptions,
    positions: &[usize],
) -> Result<Layer> {
    let bands: usize = sources.iter().map(|source| source.bands.len()).sum();
    let invalid = || Error::InvalidArgument(format!("zonal band order must be a permutation of 0..{bands}"));
    if positions.len() != bands {
        return Err(invalid());
    }
    let mut seen = crate::dataset::fallible::filled(bands, false, "zonal band order")?;
    for &position in positions {
        if position >= bands || std::mem::replace(&mut seen[position], true) {
            return Err(invalid());
        }
    }
    if positions.iter().copied().eq(0..bands) {
        return zonal_stats(zones, sources, options);
    }
    let stats = options.stats.len();
    let columns = bands.checked_mul(stats).ok_or_else(|| Error::ResourceLimit("zonal band order overflows".into()))?;
    let mut destination = crate::dataset::fallible::filled(columns, 0usize, "zonal column order")?;
    let mut original = destination.clone();
    for (band, &position) in positions.iter().enumerate() {
        for stat in 0..stats {
            destination[band * stats + stat] = position * stats + stat;
            original[position * stats + stat] = band * stats + stat;
        }
    }
    let mut out = zonal_stats(zones, sources, options)?;
    let base = zones.schema.len();
    let old_fields = out.schema.fields().to_vec();
    out.schema = zones.schema.clone();
    for &source in &original {
        out.schema.add_field(old_fields[base + source].clone());
    }
    let mut working = destination.clone();
    for feature in &mut out.features {
        working.copy_from_slice(&destination);
        for i in 0..columns {
            while working[i] != i {
                let j = working[i];
                feature.attributes.swap(base + i, base + j);
                working.swap(i, j);
            }
        }
    }
    Ok(out)
}

/// Statistics of one band of one source for every zone feature: `values[s][f]` is statistic `s`
/// (in [`ZonalOptions::stats`] order) of feature `f` (in layer order).
#[derive(Debug, Clone, PartialEq)]
pub struct BandStats {
    /// Index of the source in the slice given to [`zonal_stats_with`].
    pub source: usize,
    /// Index of the band in that source's [`ZonalSource::bands`].
    pub band: usize,
    /// One column of values per statistic.
    pub values: Vec<Vec<FieldValue>>,
}

/// Computes zonal statistics as [`zonal_stats`] does, without building a layer: each finished
/// band goes to `sink`, from any thread and in any order, as soon as its source is done. Sources
/// are read in parallel, as many at once as terrio's pool has threads, and the zones of each
/// strip are reduced in parallel on the pool. Sources without bands are not read. Output naming
/// options ([`ZonalBand::prefix`], `dst_srs`, `decimal_places`) are not used.
///
/// On errors, the one of the first failing source (in slice order) is returned; other sources may
/// already have reached `sink`.
pub fn zonal_stats_with(
    zones: &Layer,
    sources: &mut [ZonalSource],
    options: &ZonalOptions,
    sink: &(dyn Fn(BandStats) -> Result<()> + Sync),
) -> Result<()> {
    if options.fractional && options.all_touched {
        return Err(Error::InvalidArgument("fractional coverage and all_touched are mutually exclusive".into()));
    }
    #[cfg(not(feature = "vector-ops"))]
    if options.fractional {
        return Err(Error::disabled("vector-ops"));
    }
    if options.stats.iter().any(|s| s.uses_weights()) && options.weights.is_none() {
        return Err(Error::InvalidArgument("weighted statistics require a weighting raster".into()));
    }
    if sources.iter().all(|s| s.bands.is_empty()) || options.stats.is_empty() {
        return Err(Error::InvalidArgument("zonal statistics needs at least one raster band and one statistic".into()));
    }
    check_stats_and_zones(&options.stats, zones)?;
    let weights = options.weights.as_ref().filter(|_| options.stats.iter().any(|s| s.uses_weights()));
    let weight_header = match weights {
        Some(w) => {
            let header = w.lock()?.header();
            super::sample::check_raster(&header)?;
            super::sample::check_band(&header, w.band)?;
            Some(header)
        }
        None => None,
    };
    let mut grids: Vec<(index::GridKey, Option<index::ZoneIndex>)> = Vec::new();
    // The grid of each source; none for a source without bands, which is not read.
    let mut source_grid: Vec<Option<usize>> = Vec::new();
    let mut nodata = Vec::new();
    // Paths are opened for their headers a few at a time, and closed again (see `ZonalRaster::Path`).
    let paths: Vec<Option<&str>> = sources
        .iter()
        .map(|s| match &s.raster {
            ZonalRaster::Path(path) if !s.bands.is_empty() => Some(path.as_str()),
            _ => None,
        })
        .collect();
    let mut path_headers = open_headers(&paths)?.into_iter();
    for source in sources.iter() {
        let path_header = path_headers.next().flatten();
        if source.bands.is_empty() {
            nodata.push(Vec::new());
            source_grid.push(None);
            continue;
        }
        let (header, grid) = match (&source.raster, path_header) {
            (ZonalRaster::Open(raster), _) => (raster.header(), index::GridKey::of(raster)),
            (ZonalRaster::Described(raster), _) => (*raster.header).clone(),
            (ZonalRaster::Path(_), Some((header, warnings))) => {
                warnings.into_iter().for_each(crate::warnings::warn);
                header?
            }
            (ZonalRaster::Path(_), None) => unreachable!("paths with bands are opened above"),
        };
        super::sample::check_raster(&header)?;
        if let Some(w) = &weight_header {
            let weight_grid = index::GridKey { cols: w.raster.cols, rows: w.raster.rows, geo_transform: w.geo_transform(), crs: w.crs() };
            if !grid.same(&weight_grid) {
                return Err(Error::InvalidArgument(
                    "weighting and value rasters must have identical grids and CRS; align them before analysis".into(),
                ));
            }
        }
        for band in &source.bands {
            super::sample::check_band(&header, band.band)?;
        }
        nodata.push(source.bands.iter().map(|b| header.band_nodata(b.band)).collect::<Vec<_>>());
        source_grid.push(Some(match grids.iter().position(|(g, _)| g.same(&grid)) {
            Some(i) => i,
            None => {
                grids.push((grid, None));
                grids.len() - 1
            }
        }));
    }
    for (grid, zone_index) in &mut grids {
        *zone_index = Some(index::build(zones, grid, options.all_touched, options.fractional)?);
    }
    let fids: Vec<u64> = zones.features.iter().map(|f| f.fid).collect();
    let plan = reduce::Plan::new(&options.stats, options.fractional, &fids);
    // Strips read ahead of each source: with sources reduced on several threads, they read in
    // parallel already, and every strip held ahead is memory. Two still overlap a source's reads
    // with its reduction (one was 11% slower on 8 threads): 100 Sentinel-2 bands on 32 threads
    // peak at 3.9 GB instead of 4.7, as fast.
    #[cfg(not(target_family = "wasm"))]
    let ahead = match crate::par::threads().min(sources.len()) {
        0 | 1 => super::strips::READ_AHEAD,
        drivers => (crate::par::threads() / drivers).clamp(2, super::strips::READ_AHEAD),
    };
    #[cfg(target_family = "wasm")]
    let ahead = 1;
    // Warnings of the rasters opened on other threads, recorded again on the calling thread.
    let warnings = Mutex::new(Vec::new());
    // Bytes of zone values held by the passes running now, and their release.
    let values_held = (Mutex::new(0usize), std::sync::Condvar::new());
    // The error of the first failing source, by index. Sources after it are skipped: those before
    // it were taken first and still run, so the error reported is the same.
    let failure: Mutex<Option<(usize, Error)>> = Mutex::new(None);
    let reduce_one = |s: usize, source: &mut ZonalSource| -> Result<()> {
        #[cfg(test)]
        crate::par::note_helper("TERRIO_TEST_HELPER");
        let Some(grid) = source_grid[s] else { return Ok(()) };
        if failure.lock().is_ok_and(|f| f.as_ref().is_some_and(|(first, _)| *first < s)) {
            return Ok(());
        }
        let mut opened;
        let raster = match &mut source.raster {
            ZonalRaster::Open(raster) => raster,
            ZonalRaster::Path(path) | ZonalRaster::Described(DescribedRaster { path, .. }) => {
                opened = crate::open_raster_lazy(path)?;
                if let Ok(mut w) = warnings.lock() {
                    w.extend(crate::warnings::take());
                }
                // The zones were built for the grid its header had: a file replaced since is refused.
                if !index::GridKey::of(&opened).same(&grids[grid].0) {
                    return Err(Error::InvalidArgument(format!("{path} changed grid while zonal statistics were computed")));
                }
                // So is one whose nodata differs from its header's: its missing pixels would count.
                let header = opened.header();
                let same = |b: &ZonalBand, planned: &Option<f64>| header.band_nodata(b.band).map(f64::to_bits) == planned.map(f64::to_bits);
                if !source.bands.iter().zip(&nodata[s]).all(|(b, planned)| same(b, planned)) {
                    return Err(Error::InvalidArgument(format!("{path} changed nodata since its header was read for zonal statistics")));
                }
                &mut opened
            }
        };
        let bands: Vec<_> = source.bands.iter().zip(&nodata[s]).map(|(b, &nodata)| reduce::BandSpec { band: b.band, nodata }).collect();
        // Each source reads the weight band again (all share one grid); reduce the
        // sources of a grid together, reading each weight strip once, if weighted runs over many
        // sources are slow. That holds every source's open zones at once, so bound the group.
        let mut weight_raster = weights.map(|w| w.lock().map(|mut r| r.shared())).transpose()?;
        let zone_index = grids[grid].1.as_ref().expect("built above");
        // Statistics that keep values hold every open zone's values for each band reduced at once:
        // of an 8- or 16-bit band, at most `values_per_zone`: a zone of at least as many pixels
        // counts them in a histogram of as many bins instead. Bands are reduced in groups whose
        // values take at most `VALUES_PER_PASS` (one band at a time when one band's take more), so
        // that a zone covering a whole multi-band float raster holds one band's values, as 0.7.0
        // did. Each further pass reads the raster again. Passes of all sources share the budget
        // (`hold_values`).
        // Values per band at the strip height of a pass of `n` bands (strips of fewer bands are
        // taller), with zones counting at most `per_zone` values; the largest group that fits, or
        // one band.
        let per_band = |n: usize, per_zone: usize| match plan.value_bytes_per_pixel() {
            0 => 0,
            bytes => reduce::open_pixels_peak(zone_index, strip_rows(raster, n), per_zone) * bytes,
        };
        let counted = reduce::values_per_zone(raster.data_type());
        let group = (1..=bands.len()).rev().find(|&n| n * per_band(n, counted) <= VALUES_PER_PASS).unwrap_or(1);
        // A strip read in another type than the raster declares can hold values its histograms do
        // not count, listed beyond the charge for them: `reduce_source` then gives `None`, and the
        // raster's bands are reduced without histograms, one at a time at the charge per pixel.
        let (per_band, listed) = (per_band(group, counted), per_band(1, usize::MAX));
        let mut reduce = |raster: &mut LazyRaster, group: &[reduce::BandSpec], histograms: bool| {
            let weight = match (&mut weight_raster, weights, &weight_header) {
                (Some(raster), Some(w), Some(h)) => Some(reduce::WeightSpec { raster, band: w.band, nodata: h.band_nodata(w.band) }),
                _ => None,
            };
            let strip = strip_rows(raster, group.len());
            reduce::reduce_source(zone_index, raster, group, weight, &plan, strip, ahead, histograms)
        };
        let mut histograms = true;
        let mut band = 0;
        for group in bands.chunks(group.max(1)) {
            let mut values = None;
            if histograms {
                let _held = hold_values(&values_held, per_band * group.len())?;
                values = reduce(raster, group, true)?;
                histograms = values.is_some();
            }
            let values = match values {
                Some(values) => values,
                None => {
                    let mut values = Vec::with_capacity(group.len());
                    for one in group.chunks(1) {
                        let _held = hold_values(&values_held, listed)?;
                        values.extend(reduce(raster, one, false)?.into_iter().flatten());
                    }
                    values
                }
            };
            for values in values {
                sink(BandStats { source: s, band, values })?;
                band += 1;
            }
        }
        Ok(())
    };
    let record = |s: usize, result: Result<()>| {
        if let Err(e) = result
            && let Ok(mut failure) = failure.lock()
            && failure.as_ref().is_none_or(|(first, _)| s < *first)
        {
            *failure = Some((s, e));
        }
    };
    // Natively, sources are reduced on threads of their own, never on the pool: a source waits
    // for the strips its readers read (`strips::read_ahead`), and decoders of those strips may
    // need the pool (JPEG XL, progressive JPEG), which waiting pool threads could leave without a
    // thread to run on. One source runs on the calling thread. In WebAssembly, strips are read on
    // the thread that reduces them, so sources share the pool.
    #[cfg(not(target_family = "wasm"))]
    {
        let drivers = crate::par::threads().min(sources.len());
        if drivers <= 1 {
            for (s, source) in sources.iter_mut().enumerate() {
                record(s, reduce_one(s, source));
                release_freed_memory();
            }
        } else {
            let queue = Mutex::new(sources.iter_mut().enumerate());
            // These threads do not inherit the calling thread's thread limit, options (an `Env`'s
            // driver allow-list among them) or STAC asset read policy: each enters them. One that
            // cannot fails the next source it takes.
            let settings = crate::par::CallerSettings::capture();
            std::thread::scope(|scope| {
                for _ in 0..drivers {
                    scope.spawn(|| {
                        let entered = settings.run(|| {
                            while let Some((s, source)) = queue.lock().ok().and_then(|mut q| q.next()) {
                                record(s, reduce_one(s, source));
                                release_freed_memory();
                            }
                            Ok(())
                        });
                        if let Err(e) = entered
                            && let Some((s, _)) = queue.lock().ok().and_then(|mut q| q.next())
                        {
                            record(s, Err(e));
                        }
                    });
                }
            });
        }
    }
    #[cfg(target_family = "wasm")]
    crate::par::chunks_mut_coarse(sources, 1, |s, chunk| record(s, reduce_one(s, &mut chunk[0])));
    for w in warnings.into_inner().unwrap_or_default() {
        crate::warnings::warn(w);
    }
    match failure.into_inner() {
        Ok(Some((_, e))) => Err(e),
        Ok(None) => Ok(()),
        Err(_) => Err(Error::InvalidArgument("zonal error lock poisoned".into())),
    }
}

/// Hands the memory freed by a reduced source back to the system. glibc keeps freed strips in the
/// arena of the thread that freed them, for that thread to reuse: with sources on many threads,
/// every arena holds its own (100 Sentinel-2 bands on 32 threads peak at 2.7 GB instead of 3.9,
/// as fast). A remote GeoParquet read calls it after each window of row groups it decodes.
pub(crate) fn release_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `malloc_trim` only returns free pages of glibc's heaps to the system.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Zonal statistics of arrays the caller supplies strip by strip (after its own per-pixel
/// transforms, say), equal to those [`zonal_stats`] gives for a raster holding the same values:
/// zones are computed once for the grid, then each [`ZonalReducer::stream`] reduces one band.
/// Cloning shares the zones. Statistics that keep values (median, quantiles, mode, minority,
/// variety) hold each open zone's values in each stream, 8 bytes per pixel (16 with fractional
/// coverage), outside `zonal_stats`' shared budget: feed streams one at a time to bound them. In a
/// stream fed arrays of one 8- or 16-bit integer type, a zone of at least 256 or 65,536 pixels
/// counts them in a histogram of 2 or 512 KiB instead.
///
/// ```no_run
/// use terrio::ops::rasterize::Grid;
/// use terrio::ops::zonal::{Statistic, ZonalOptions, ZonalReducer};
/// use terrio::{crs::SpatialRef, raster::RasterData};
///
/// let zones = terrio::open_vector("zones.gpkg", &Default::default())?;
/// let grid = Grid {
///     cols: 10980,
///     rows: 10980,
///     geo_transform: [600000.0, 10.0, 0.0, 5000040.0, 0.0, -10.0],
///     crs: SpatialRef::parse("EPSG:32631")?,
/// };
/// let options = ZonalOptions { stats: vec![Statistic::Mean, Statistic::Median], ..Default::default() };
/// let reducer = ZonalReducer::new(&zones.layers[0], grid, &options, None)?;
/// let mut stream = reducer.stream(None);
/// for (i, w) in reducer.windows().iter().enumerate() {
///     let ndvi = vec![0.5f64; w.width * w.height]; // your values for window `w`
///     stream.add(i, &RasterData::F64(ndvi))?;
/// }
/// let columns = stream.finish()?; // [statistic][feature]
/// # Ok::<(), terrio::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct ZonalReducer {
    inner: Arc<Reducer>,
}

#[derive(Debug)]
struct Reducer {
    index: index::ZoneIndex,
    stats: Vec<Statistic>,
    fractional: bool,
    fids: Vec<u64>,
    windows: Vec<Window>,
    strip_rows: usize,
    /// Whether a statistic is weighted: windows then come with their weights.
    weighted: bool,
}

impl Reducer {
    fn plan(&self) -> reduce::Plan<'_> {
        reduce::Plan::new(&self.stats, self.fractional, &self.fids)
    }
}

impl ZonalReducer {
    /// The zones of `zones` on `grid`, with `options`' statistics and pixel inclusion, and the
    /// [`windows`](Self::windows) to supply: strips of `strip_rows` rows from row 0 (by default
    /// terrio's strip size for one f64 band of this width; give a tiled source's block height to
    /// read each block once) that hold zone pixels, each over the rows and columns of those
    /// pixels. Zones in another CRS than the grid's are reprojected, as `zonal_stats` does.
    /// Weighted statistics take their weights from [`ZonalStream::add_weighted`]; `weights`,
    /// `dst_srs` and `decimal_places` are not used.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] for no statistics, a duplicate statistic, a
    ///   quantile outside 0-100, a non-finite frac value, `fractional` with `all_touched`,
    ///   `strip_rows` of 0, a grid without pixels, over `u32::MAX` rows or columns, or with a non-finite or non-invertible
    ///   geotransform, or a zone that is not a polygon, has non-finite coordinates, or cannot be
    ///   reprojected or rasterized (such as an invalid geometry with `fractional`), naming it.
    /// - [`Error::Crs`] when only one of the zones and the grid has a CRS, or the zones' CRS
    ///   cannot be transformed into the grid's.
    pub fn new(zones: &Layer, grid: Grid, options: &ZonalOptions, strip_rows: Option<usize>) -> Result<Self> {
        if options.fractional && options.all_touched {
            return Err(Error::InvalidArgument("fractional coverage and all_touched are mutually exclusive".into()));
        }
        if options.stats.is_empty() {
            return Err(Error::InvalidArgument("zonal statistics needs at least one statistic".into()));
        }
        if strip_rows == Some(0) {
            return Err(Error::InvalidArgument("strip_rows must be at least 1".into()));
        }
        check_stats_and_zones(&options.stats, zones)?;
        let Grid { cols, rows, geo_transform, crs } = grid;
        super::sample::check_grid(&geo_transform, cols, rows)?;
        let index = index::build(zones, &index::GridKey { cols, rows, geo_transform, crs }, options.all_touched, options.fractional)?;
        let fids = zones.features.iter().map(|f| f.fid).collect();
        let strip_rows = strip_rows.unwrap_or_else(|| super::strips::small_strip_rows(cols, 1, std::mem::size_of::<f64>(), None));
        let windows = reduce::strip_windows(&index, strip_rows);
        let weighted = options.stats.iter().any(|s| s.uses_weights());
        Ok(Self {
            inner: Arc::new(Reducer {
                index,
                stats: options.stats.clone(),
                fractional: options.fractional,
                fids,
                windows,
                strip_rows,
                weighted,
            }),
        })
    }

    /// The windows to supply, in order.
    pub fn windows(&self) -> &[Window] {
        &self.inner.windows
    }

    /// Estimated peak bytes of retained zone values per stream, including overlapping zones.
    ///
    /// Zero for statistics that do not retain values. Uses f64 lists as a conservative bound
    /// for integer histograms, and includes temporary bins, ranks and fractional sorting pairs.
    /// Excludes input pixels, result columns, zone indexes and allocator overhead.
    pub fn retained_bytes(&self) -> usize {
        if !self.inner.stats.iter().any(|s| s.needs_values()) {
            return 0;
        }
        let pixels = reduce::open_pixels_peak(&self.inner.index, self.inner.strip_rows, usize::MAX);
        // Binary: value (1 f64), bins (2), ranks (1). Fractional: value and coverage
        // (2 f64s), plus sorting pairs (2). This conservatively includes temporary buffers.
        const BYTES_PER_OPEN_PIXEL: usize = 4 * std::mem::size_of::<f64>();
        pixels.saturating_mul(BYTES_PER_OPEN_PIXEL)
    }

    /// The number of features of the zone layer.
    pub fn feature_count(&self) -> usize {
        self.inner.fids.len()
    }

    /// The statistics computed, in output order.
    pub fn stats(&self) -> &[Statistic] {
        &self.inner.stats
    }

    /// A reduction of one band over [`ZonalReducer::windows`]; pixels equal to `nodata`, or not
    /// finite, are left out.
    pub fn stream(&self, nodata: Option<f64>) -> ZonalStream {
        ZonalStream {
            next: 0,
            failed: false,
            state: reduce::StreamState::new(vec![nodata], &self.inner.plan(), None),
            reducer: self.inner.clone(),
        }
    }
}

/// One band reduced by a [`ZonalReducer`], fed its windows in order.
pub struct ZonalStream {
    reducer: Arc<Reducer>,
    next: usize,
    /// A window failed part way (a negative weight): what was added is not all of it.
    failed: bool,
    state: reduce::StreamState,
}

/// Prints the stream's progress, not the values it holds.
impl std::fmt::Debug for ZonalStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZonalStream").field("next_window", &self.next).field("windows", &self.reducer.windows.len()).finish_non_exhaustive()
    }
}

impl ZonalStream {
    /// The window [`add`](Self::add) takes next: the number of windows added.
    pub fn next_window(&self) -> usize {
        self.next
    }

    /// Adds the pixels of window `window` (row-major, `width * height` of them, of any sample
    /// type). Windows must come in order: 0, 1, 2, ...
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a window out of order or past the last, data of the
    /// wrong length, or weighted statistics (which need [`add_weighted`](Self::add_weighted)).
    /// These are checked before any pixel is added, so the stream is unchanged and can take the
    /// right window. An error of the reduction itself (a weight) ends the stream. After a panic
    /// caught by the caller, drop the stream.
    pub fn add(&mut self, window: usize, data: &RasterData) -> Result<()> {
        if self.reducer.weighted {
            return Err(Error::InvalidArgument("zonal stream: weighted statistics need the window's weights".into()));
        }
        self.add_with(window, data, None)
    }

    /// [`add`](Self::add) with the weights of the same pixels, as a weighting raster gives them
    /// to `zonal_stats`: pixels whose weight equals `weight_nodata`, or is not finite, make the
    /// zone's weighted statistics null, and a negative weight is an error. The weights are
    /// unused without a weighted statistic.
    ///
    /// # Errors
    ///
    /// Those of [`add`](Self::add), also for weights of the wrong length (checked first), and
    /// [`Error::InvalidArgument`] for a negative weight in a zone or weighted statistics that
    /// overflow, which ends the stream: every later call fails.
    pub fn add_weighted(&mut self, window: usize, data: &RasterData, weights: &RasterData, weight_nodata: Option<f64>) -> Result<()> {
        if weights.len() != data.len() {
            return Err(Error::InvalidArgument(format!(
                "zonal stream: window {window} has {} weights for {} pixels",
                weights.len(),
                data.len()
            )));
        }
        // Unread without a weighted statistic, as `zonal_stats` reads no weighting raster then.
        self.add_with(window, data, self.reducer.weighted.then_some((weights, weight_nodata)))
    }

    fn add_with(&mut self, window: usize, data: &RasterData, weights: Option<(&RasterData, Option<f64>)>) -> Result<()> {
        self.check_not_failed()?;
        if window != self.next {
            return Err(Error::InvalidArgument(format!("zonal stream: got window {window}, expected window {}", self.next)));
        }
        let Some(&w) = self.reducer.windows.get(window) else {
            return Err(Error::InvalidArgument(format!(
                "zonal stream: window {window} is past the last of {}",
                self.reducer.windows.len()
            )));
        };
        // Checked: on a 32-bit target, a window of 65,536 x 65,536 pixels wraps to 0.
        if w.width.checked_mul(w.height) != Some(data.len()) {
            return Err(Error::InvalidArgument(format!(
                "zonal stream: window {window} has {} pixels, expected {} x {}",
                data.len(),
                w.width,
                w.height
            )));
        }
        let r = &self.reducer;
        let weights = weights.map(|(values, nodata)| (reduce::Strip::of(std::borrow::Cow::Borrowed(values), w), nodata));
        let weights = weights.as_ref().map(|(strip, nodata)| (strip, *nodata));
        let added = self.state.add_strip(&r.index, &r.plan(), w, &reduce::Strip::of(std::borrow::Cow::Borrowed(data), w), weights);
        self.failed = added.is_err();
        added?;
        self.next += 1;
        Ok(())
    }

    fn check_not_failed(&self) -> Result<()> {
        if self.failed {
            return Err(Error::InvalidArgument("zonal stream: a window failed part way, so the stream is ended".into()));
        }
        Ok(())
    }

    /// Whether every window was added: [`finish`](Self::finish) checks this first, so a caller
    /// can check it without giving up the stream.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if windows are missing.
    pub fn check_complete(&self) -> Result<()> {
        self.check_not_failed()?;
        let windows = self.reducer.windows.len();
        if self.next < windows {
            return Err(Error::InvalidArgument(format!("zonal stream: missing windows, {} of {windows} added", self.next)));
        }
        Ok(())
    }

    /// `[statistic][feature]`, features in layer order.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if windows are missing ([`check_complete`](Self::check_complete)).
    pub fn finish(self) -> Result<Vec<Vec<FieldValue>>> {
        self.check_complete()?;
        Ok(self.state.finish(&self.reducer.index)?.swap_remove(0))
    }
}

#[cfg(test)]
mod tests {
    use super::{Statistic, ZonalBand, ZonalOptions, ZonalSource, hold_values, labelled_bands, zonal_stats};
    use crate::vector::Coord;
    use crate::{DataType, Feature, Geometry, Layer, LazyRaster, Raster, RasterConfig, RasterDataset};

    #[test]
    fn passes_wait_while_others_hold_the_values_budget() {
        // 64 bytes in tests: a pass of 40 waits for another of 40, one of 0 never does.
        let budget = (std::sync::Mutex::new(0usize), std::sync::Condvar::new());
        let first = hold_values(&budget, 40).unwrap();
        drop(hold_values(&budget, 0).unwrap());
        std::thread::scope(|scope| {
            let second = scope.spawn(|| {
                let _held = hold_values(&budget, 40).unwrap();
                *budget.0.lock().unwrap()
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(*budget.0.lock().unwrap(), 40);
            drop(first);
            assert_eq!(second.join().unwrap(), 40);
        });
        assert_eq!(*budget.0.lock().unwrap(), 0);
    }

    /// The threads that reduce sources take the caller's thread limit and options; with a limit of 1
    /// the calling thread reduces them all.
    #[test]
    fn source_threads_take_the_callers_thread_limit() {
        let source = || {
            let cfg = RasterConfig { cols: 8, rows: 8, bands: 1, data_type: DataType::U8, ..Default::default() };
            let mut ds = RasterDataset::new(Raster::from_data(cfg, vec![1.0; 64]).unwrap(), false);
            ds.set_geo_transform([0.0, 1.0, 0.0, 8.0, 0.0, -1.0]);
            ZonalSource { raster: LazyRaster::from(ds).into(), bands: vec![ZonalBand::new(1, "v")] }
        };
        let ring = vec![Coord::xy(0., 0.), Coord::xy(4., 0.), Coord::xy(4., 4.), Coord::xy(0., 4.), Coord::xy(0., 0.)];
        let mut zones = Layer::new("zones");
        zones.features.push(Feature { fid: 0, geometry: Some(Geometry::polygon(ring, vec![])), attributes: vec![] });
        let options = ZonalOptions { stats: vec![Statistic::Count], ..Default::default() };
        for limit in [1, 2] {
            let marker = format!("zonal-{limit}");
            let out = crate::config::with_options(&[("TERRIO_TEST_HELPER", marker.as_str())], || {
                crate::par::with_thread_limit(limit, || zonal_stats(&zones, &mut [source(), source(), source(), source()], &options))
            });
            assert_eq!(out.unwrap().features[0].attributes.len(), 4);
            let helpers = crate::par::HELPERS.lock().unwrap();
            let seen: Vec<_> = helpers.iter().filter(|(o, _)| o.as_deref() == Some(marker.as_str())).map(|(_, l)| *l).collect();
            assert_eq!(seen, vec![Some(limit); 4], "limit {limit}");
        }
    }

    #[test]
    fn frac_parses_any_finite_value_and_names_it_back() {
        for (name, value, back) in [("frac_41", 41.0, "frac_41"), ("FRAC_2.5", 2.5, "frac_2.5"), ("frac_-1", -1.0, "frac_-1")] {
            let stat = Statistic::parse(name).unwrap();
            assert_eq!(stat, Statistic::Frac(value));
            assert_eq!(stat.name(), back);
        }
        for bad in ["frac", "frac_", "frac_nan", "frac_inf", "frac_x"] {
            assert!(Statistic::parse(bad).is_err(), "{bad}");
        }
        let mut zones = Layer::new("zones");
        zones.features.push(Feature {
            fid: 0,
            geometry: Some(Geometry::polygon(vec![Coord::xy(0., 0.), Coord::xy(1., 0.), Coord::xy(1., 1.), Coord::xy(0., 0.)], vec![])),
            attributes: vec![],
        });
        let stats = vec![Statistic::parse("frac_10").unwrap(), Statistic::parse("frac_10.0").unwrap()];
        let err = super::check_stats_and_zones(&stats, &zones).unwrap_err().to_string();
        assert!(err.contains("duplicate statistic 'frac_10'"), "{err}");
        // Built directly, not parsed: refused too, even twice.
        for v in [f64::NAN, f64::INFINITY] {
            let err = super::check_stats_and_zones(&[Statistic::Frac(v), Statistic::Frac(v)], &zones).unwrap_err().to_string();
            assert!(err.contains("not a finite pixel value"), "{err}");
        }
    }

    /// `frac_V` equals the mean of a 0/1 band of the pixels equal to V (nodata kept), for 8-bit
    /// (histogram, a zone of over 256 pixels) and float (listed) values, centre, all-touched and
    /// fractional pixels, beside a median; an absent value, nodata and a value out of the type's
    /// range give 0; a zone without valid pixels gives null.
    #[test]
    fn frac_is_the_share_of_the_zone_holding_the_value() {
        use crate::FieldValue;
        use crate::raster::RasterData;
        const NODATA: f64 = 9.0;
        let (cols, rows) = (30, 30);
        let values: Vec<f64> =
            (0..rows * cols).map(|i| if i == 0 || (i / cols >= 20 && i % cols >= 20) { NODATA } else { (i * 7 % 3 + 1) as f64 }).collect();
        let raster = |data_type, values: Vec<f64>| {
            let cfg = RasterConfig { cols, rows, bands: 1, data_type, nodata: NODATA, ..Default::default() };
            let mut ds = RasterDataset::new(Raster::from_data_native(cfg, RasterData::from_f64_vec(data_type, values)).unwrap(), true);
            ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);
            LazyRaster::from(ds)
        };
        let mut zones = Layer::new("zones");
        for (fid, ring) in [
            (1, [(0.3, 0.4), (4.2, 0.4), (3.7, 5.6), (0.3, 5.2), (0.3, 0.4)]),
            // Only nodata pixels, whichever pixels count.
            (2, [(4.2, 0.2), (5.8, 0.2), (5.8, 1.8), (4.2, 1.8), (4.2, 0.2)]),
        ] {
            let ring = ring.iter().map(|&(x, y)| Coord::xy(5.0 * x, 5.0 * y)).collect();
            zones.features.push(Feature { fid, geometry: Some(Geometry::polygon(ring, vec![])), attributes: vec![] });
        }
        // An 8-bit zone of at least 256 pixels counts its values in a histogram, so UInt8 takes
        // that path and the float types the listed values.
        let mut source = [ZonalSource { raster: raster(DataType::U8, values.clone()).into(), bands: vec![ZonalBand::new(1, "v")] }];
        let counts = zonal_stats(&zones, &mut source, &ZonalOptions { stats: vec![Statistic::Count], ..Default::default() }).unwrap();
        assert!(matches!(counts.features[0].attributes[0], FieldValue::Integer(n) if n >= 256), "{:?}", counts.features[0].attributes);
        let classes = [1.0, 2.0, 3.0, 5.0, NODATA, 300.0];
        let mut stats = vec![Statistic::Median];
        stats.extend(classes.map(Statistic::Frac));
        let float = |v: &FieldValue| match v {
            FieldValue::Float(x) => Some(*x),
            FieldValue::Null => None,
            other => panic!("{other:?}"),
        };
        for (all_touched, fractional) in [(false, false), (true, false), (false, true)] {
            let options = ZonalOptions { stats: stats.clone(), all_touched, fractional, ..Default::default() };
            let mut results = Vec::new();
            for data_type in [DataType::U8, DataType::F32, DataType::F64] {
                let mut source = [ZonalSource { raster: raster(data_type, values.clone()).into(), bands: vec![ZonalBand::new(1, "v")] }];
                let out = zonal_stats(&zones, &mut source, &options).unwrap();
                results.push(out.features.iter().map(|f| f.attributes.clone()).collect::<Vec<_>>());
            }
            assert!(results.windows(2).all(|r| r[0] == r[1]), "histogram and listed values differ: {results:?}");
            let fracs: Vec<Vec<Option<f64>>> = results[0].iter().map(|row| row[1..].iter().map(float).collect()).collect();
            let label = format!("all_touched {all_touched} fractional {fractional}");
            assert_eq!(fracs[1], vec![None; classes.len()], "{label}: the nodata zone");
            for (i, &class) in classes.iter().enumerate().take(3) {
                let indicator = values.iter().map(|&v| if v == NODATA { NODATA } else { f64::from(u8::from(v == class)) }).collect();
                let options = ZonalOptions { stats: vec![Statistic::Mean], all_touched, fractional, ..Default::default() };
                let mut source = [ZonalSource { raster: raster(DataType::F64, indicator).into(), bands: vec![ZonalBand::new(1, "v")] }];
                let mean = float(&zonal_stats(&zones, &mut source, &options).unwrap().features[0].attributes[0]).unwrap();
                let frac = fracs[0][i].unwrap();
                assert!((frac - mean).abs() < 1e-12 && frac > 0.0, "{label}: frac_{class} {frac} != {mean}");
            }
            assert!((fracs[0][..3].iter().map(|f| f.unwrap()).sum::<f64>() - 1.0).abs() < 1e-12, "{label}");
            assert_eq!(fracs[0][3..], [Some(0.0); 3], "{label}: absent, nodata and out of range");
            assert!(fracs[0][3..].iter().all(|f| f.unwrap().is_sign_positive()), "{label}: 0, not -0");
        }
    }

    #[test]
    fn bands_reduced_in_several_passes_match_bands_reduced_alone() {
        // 3 bands of 6 x 6; a zone of 30 pixels holds 240 bytes of values per band, over the
        // 64 bytes a pass may hold in tests, so each band takes a pass of its own.
        let values: Vec<f64> = (0..3 * 36).map(|i| ((i * 37) % 11) as f64).collect();
        let cfg = RasterConfig { cols: 6, rows: 6, bands: 3, data_type: DataType::F64, ..Default::default() };
        let mut r = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), false);
        r.set_geo_transform([0.0, 1.0, 0.0, 6.0, 0.0, -1.0]);
        let ring = vec![Coord::xy(0., 0.), Coord::xy(6., 0.), Coord::xy(6., 5.), Coord::xy(0., 5.), Coord::xy(0., 0.)];
        let mut zones = Layer::new("zones");
        zones.features.push(Feature { fid: 1, geometry: Some(Geometry::polygon(ring, vec![])), attributes: Vec::new() });
        let options = ZonalOptions { stats: vec![Statistic::Median, Statistic::Mode, Statistic::Mean], ..Default::default() };
        let source = |bands: &[usize]| ZonalSource {
            raster: LazyRaster::from(r.clone()).into(),
            bands: bands.iter().map(|&b| ZonalBand::new(b, format!("b{b}"))).collect(),
        };
        let together = zonal_stats(&zones, &mut [source(&[1, 2, 3])], &options).unwrap();
        let alone = zonal_stats(&zones, &mut [source(&[1]), source(&[2]), source(&[3])], &options).unwrap();
        assert_eq!(together.features[0].attributes, alone.features[0].attributes);
        assert_eq!(together.features[0].attributes.len(), 9);
    }

    #[test]
    fn grouped_bands_keep_requested_column_and_value_order() {
        use crate::{FieldDef, FieldType, FieldValue};
        let raster = |value| {
            let cfg = RasterConfig { cols: 1, rows: 1, bands: 1, data_type: DataType::F64, ..Default::default() };
            let mut ds = RasterDataset::new(Raster::from_data(cfg, vec![value]).unwrap(), false);
            ds.set_geo_transform([0., 1., 0., 1., 0., -1.]);
            LazyRaster::from(ds)
        };
        let mut zones = Layer::new("zones");
        zones.add_field(FieldDef::new("zone", FieldType::Text));
        zones.features.push(Feature {
            fid: 77,
            geometry: Some(Geometry::polygon(
                vec![Coord::xy(0., 0.), Coord::xy(1., 0.), Coord::xy(1., 1.), Coord::xy(0., 1.), Coord::xy(0., 0.)],
                vec![],
            )),
            attributes: vec![FieldValue::Text("named".into())],
        });
        let mut sources = [
            ZonalSource { raster: raster(2.).into(), bands: vec![ZonalBand::new(1, "a"), ZonalBand::new(1, "c")] },
            ZonalSource { raster: raster(200.).into(), bands: vec![ZonalBand::new(1, "b")] },
        ];
        let options = ZonalOptions { stats: vec![Statistic::Mean, Statistic::Count], ..Default::default() };
        let out = super::zonal_stats_with_band_order(&zones, &mut sources, &options, &[0, 2, 1]).unwrap();
        assert_eq!(
            out.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["zone", "a_mean", "a_count", "b_mean", "b_count", "c_mean", "c_count"]
        );
        assert_eq!(
            out.features[0].attributes,
            [
                FieldValue::Text("named".into()),
                FieldValue::Float(2.),
                FieldValue::Integer(1),
                FieldValue::Float(200.),
                FieldValue::Integer(1),
                FieldValue::Float(2.),
                FieldValue::Integer(1)
            ]
        );
        assert_eq!(out.features[0].fid, 77);
        assert_eq!(out.features[0].geometry, zones.features[0].geometry);
        let cycled = super::zonal_stats_with_band_order(&zones, &mut sources, &options, &[2, 0, 1]).unwrap();
        assert_eq!(
            cycled.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["zone", "c_mean", "c_count", "b_mean", "b_count", "a_mean", "a_count"]
        );
        assert_eq!(cycled.features[0].attributes, out.features[0].attributes);
        let mut unread = [ZonalSource {
            raster: super::ZonalRaster::Path("missing.tif".into()),
            bands: vec![ZonalBand::new(1, "a"), ZonalBand::new(1, "b"), ZonalBand::new(1, "c")],
        }];
        for order in [vec![0], vec![0, 0, 1], vec![0, 1, 3]] {
            let error = super::zonal_stats_with_band_order(&zones, &mut unread, &options, &order).unwrap_err();
            assert!(error.to_string().contains("zonal band order"), "{error}");
        }
    }

    #[test]
    fn time_text_names_python_and_javascript_times_alike() {
        for (iso, text) in [
            ("2024-07-01T00:00:00", "2024-07-01"),
            ("2024-07-01T00:00:00+00:00", "2024-07-01"),
            ("2024-07-01T00:00:00.000Z", "2024-07-01"),
            ("2024-07-11T06:30:00.000Z", "2024-07-11T06:30:00Z"),
            ("2024-07-11T06:30:00+00:00", "2024-07-11T06:30:00Z"),
            ("2024-07-11T06:30:00.250Z", "2024-07-11T06:30:00.250Z"),
            ("2024-07-11T06:30:00+02:00", "2024-07-11T06:30:00+02:00"),
            ("2024-07-11", "2024-07-11"),
        ] {
            assert_eq!(super::time_text(iso), text, "{iso}");
        }
        assert_eq!(labelled_bands(&[1], Some(" "), Some(""), |b| format!("s_b{b}"))[0].prefix, "s_b1");
    }

    #[test]
    fn labelled_bands_name_each_band_of_a_label_and_keep_unlabelled_names() {
        let names = |bands: &[usize], time, label| -> Vec<String> {
            labelled_bands(bands, time, label, |b| format!("s_b{b}")).into_iter().map(|b| b.prefix).collect()
        };
        assert_eq!(names(&[4], Some("2024-07-01"), Some("B04")), ["2024_07_01_B04"]);
        assert_eq!(names(&[1, 2], Some("2024-07-01"), Some("B04")), ["2024_07_01_B04_b1", "2024_07_01_B04_b2"]);
        assert_eq!(names(&[1, 2], Some("2024-07-01"), None), ["2024_07_01_b1", "2024_07_01_b2"]);
        assert_eq!(names(&[1, 2], None, None), ["s_b1", "s_b2"]);
        let bands = labelled_bands(&[1, 2], None, Some("B04"), |_| unreachable!());
        assert_eq!(bands.iter().map(|b| b.label.as_deref().unwrap()).collect::<Vec<_>>(), ["B04_b1", "B04_b2"]);
    }

    /// `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO`, set for the calling thread, reaches the threads that
    /// open raster URLs: four URLs redirected to another origin are refused, and that origin is
    /// not asked. Without the option, the redirects are followed and the rasters read.
    #[cfg(remote)]
    #[test]
    fn raster_urls_are_kept_on_their_origin_by_the_threads_opening_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.tif");
        let cfg = RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::F64, ..Default::default() };
        let mut ds = RasterDataset::new(Raster::from_data(cfg, vec![1.0, 2.0, 3.0, 4.0]).unwrap(), false);
        ds.set_geo_transform([0.0, 1.0, 0.0, 2.0, 0.0, -1.0]);
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        let (other, other_seen) = crate::http::test_server(std::fs::read(&path).unwrap());
        let moved = |i: usize| (format!("/g{i}.tif"), 302, vec![("Location".to_string(), format!("{other}/g.tif"))], Vec::new());
        let (asked, _) = crate::http::test_routes((0..4).map(moved).collect());
        let mut zones = Layer::new("zones");
        let square = vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(2.0, 2.0), Coord::xy(0.0, 2.0), Coord::xy(0.0, 0.0)];
        zones.features.push(Feature { fid: 0, geometry: Some(Geometry::polygon(square, vec![])), attributes: vec![] });
        let sums = |query: &str| {
            let mut sources: Vec<ZonalSource> = (0..4)
                .map(|i| ZonalSource {
                    raster: super::ZonalRaster::Path(format!("{asked}/g{i}.tif?{query}")),
                    bands: vec![ZonalBand::new(1, format!("r{i}"))],
                })
                .collect();
            let options = ZonalOptions { stats: vec![Statistic::Sum], ..Default::default() };
            zonal_stats(&zones, &mut sources, &options).map(|layer| layer.features[0].attributes.clone())
        };
        let refused = crate::config::with_options(&[(crate::http::FOLLOW_CROSS_ORIGIN, "NO")], || sums("kept"));
        let message = refused.as_ref().map_or_else(ToString::to_string, |sums| format!("read: {sums:?}"));
        assert!(message.contains("was not followed: reads stay on the origin they were given"), "{message}");
        assert_eq!(other_seen.lock().unwrap().len(), 0, "the other origin was asked");
        assert_eq!(sums("followed").unwrap(), vec![crate::FieldValue::Float(10.0); 4]);
    }
}
