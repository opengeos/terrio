//! Opt-in bounds on what a raster may declare, checked when it is opened, before its pixels are
//! read where its reader reads a header first.
//!
//! A file of a few hundred kilobytes can declare gigabytes of pixels (every strip or tile of a
//! GeoTIFF pointing to one small compressed block, a Zarr array of missing chunks, a VRT): reading
//! it whole takes the memory, the time and the temporary disk of what it declares. A service that
//! opens files it does not trust sets these options to what it is prepared to decode:
//!
//! | Option | Refuses a raster that declares |
//! |---|---|
//! | `TERRIO_MAX_DECLARED_BYTES` | more than this many bytes of pixels: width x height x bands x bytes per sample, the sample type being the one terrio reads (8 bytes for GRIB's `Float64` bands, 4 for half floats, read as `Float32`) |
//! | `TERRIO_MAX_BANDS` | more than this many bands (a complex band counts once) |
//!
//! Both are unset by default, and read as the other options are ([`crate::config::get`]): from
//! the calling thread's scope (Python's `terrio.rio.Env`, [`crate::config::push_scope`]), else
//! the process environment. Each must be a positive integer. A raster they refuse is an
//! [`Error::ResourceLimit`] (Python's `ResourceLimitError`) naming the option, which the optional
//! GDAL backend does not retry.

use crate::raster::DataType;
use crate::{Error, LazyRaster, RasterDataset, Result};

/// The option bounding the bytes of pixels a raster may declare.
pub(crate) const MAX_DECLARED_BYTES_OPTION: &str = "TERRIO_MAX_DECLARED_BYTES";

/// The option bounding the bands a raster may declare.
pub(crate) const MAX_BANDS_OPTION: &str = "TERRIO_MAX_BANDS";

/// The value of the option `name`, a positive integer of `unit`, or `None` when it is unset.
fn bound(name: &str, unit: &str) -> Result<Option<u64>> {
    match crate::config::get(name) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| Error::InvalidArgument(format!("{name} must be a positive integer number of {unit}, not '{v}'"))),
    }
}

/// GDAL 3.13.3 complex bands use paired real/imaginary component bands. Refuse an
/// unrepresentable component count before an unchecked product can wrap or panic.
pub(crate) fn component_band_count(bands: usize, complex: bool) -> Result<usize> {
    bands
        .checked_mul(if complex { 2 } else { 1 })
        .ok_or_else(|| Error::ResourceLimit(format!("the raster's {bands} complex bands exceed the component address space")))
}

/// Refuses a raster of `cols` x `rows` pixels in `bands` bands of `data_type` samples (each part
/// of a complex sample a band of its own, as [`RasterDataset::complex`] holds them) that declares
/// more than [`MAX_BANDS_OPTION`] or [`MAX_DECLARED_BYTES_OPTION`] allow on the calling thread.
pub(crate) fn check(cols: usize, rows: usize, bands: usize, data_type: DataType, complex: bool) -> Result<()> {
    check_bytes(cols, rows, bands, data_type.size_bytes(), complex)
}

/// [`check`] for samples of `sample_bytes` bytes each.
pub(crate) fn check_bytes(cols: usize, rows: usize, bands: usize, sample_bytes: usize, complex: bool) -> Result<()> {
    let shown = if complex { bands / 2 } else { bands };
    if let Some(most) = bound(MAX_BANDS_OPTION, "bands")?
        && shown as u64 > most
    {
        return Err(Error::ResourceLimit(format!("the raster declares {shown} bands, more than {MAX_BANDS_OPTION}={most}")));
    }
    let bytes = [rows, bands, sample_bytes].iter().fold(cols as u128, |n, &d| n.saturating_mul(d as u128));
    if let Some(most) = bound(MAX_DECLARED_BYTES_OPTION, "bytes")?
        && bytes > u128::from(most)
    {
        return Err(Error::ResourceLimit(format!(
            "the raster declares {cols} x {rows} pixels in {shown} band(s), {bytes} bytes, more than {MAX_DECLARED_BYTES_OPTION}={most}"
        )));
    }
    if let Some(budget) = EAGER_SCOPE.with(|scope| scope.borrow().clone())
        && bytes > u128::from(budget.available())
    {
        return Err(budget.refusal(Some(&format!("{cols} x {rows} pixels in {shown} band(s), {bytes} bytes"))));
    }
    Ok(())
}

/// A memory budget for rasters decoded whole into memory (rather than read by window), such as
/// the eager-only sources of an external overview build ([`crate::ops::overview`]).
///
/// Clones share what is held: every eager raster a [`EagerBudget::hold`] accounts for, by any
/// clone, counts against the one `max`. A VRT carries its budget into its sources and nested
/// VRTs, so the eager sources a VRT keeps open together stay within `max` in total.
#[derive(Clone, Debug)]
pub(crate) struct EagerBudget {
    max: u64,
    option: &'static str,
    held: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The most `held` has been ([`EagerBudget::peak`]).
    peak: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl EagerBudget {
    /// A budget of `max` bytes, set by the option `option`, with nothing held.
    pub(crate) fn new(max: u64, option: &'static str) -> Self {
        Self { max, option, held: Default::default(), peak: Default::default() }
    }

    /// The bytes left for another eager raster: `max` less what the holds account for.
    pub(crate) fn available(&self) -> u64 {
        self.max.saturating_sub(self.held.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Whether eager rasters hold part of this budget, through any clone.
    pub(crate) fn is_held(&self) -> bool {
        self.held.load(std::sync::atomic::Ordering::Acquire) > 0
    }

    /// Runs `open` on this thread, returning its result and whether an eager budget refused a
    /// raster during it ([`EagerBudget::refusal`]), rather than another bound such as
    /// [`MAX_DECLARED_BYTES_OPTION`]. Refusals on other threads, or outside `open`, do not count.
    pub(crate) fn watch_refusals<T>(open: impl FnOnce() -> Result<T>) -> (Result<T>, bool) {
        let before = REFUSALS.with(std::cell::Cell::get);
        let result = open();
        (result, REFUSALS.with(std::cell::Cell::get) != before)
    }

    /// Accounts for `bytes` of an eager raster held open until the returned hold is dropped.
    pub(crate) fn hold(&self, bytes: u64) -> EagerHold {
        let now = self.held.fetch_add(bytes, std::sync::atomic::Ordering::AcqRel).saturating_add(bytes);
        self.peak.fetch_max(now, std::sync::atomic::Ordering::AcqRel);
        EagerHold { held: self.held.clone(), bytes }
    }

    /// The hold of `source`'s declared bytes when it is eager (read whole), `None` when it is
    /// read by window.
    pub(crate) fn hold_for(&self, source: &LazyRaster) -> Option<EagerHold> {
        (!source.is_lazy()).then(|| self.hold(u64::try_from(lazy_declared_bytes(source)).unwrap_or(u64::MAX)))
    }

    /// The most the holds have accounted for at once, through any clone.
    #[cfg(test)]
    pub(crate) fn peak(&self) -> u64 {
        self.peak.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The [`Error::ResourceLimit`] refusing an eager raster that declares `declared` (for
    /// example `10 x 10 pixels in 1 band(s), 100 bytes`), or any eager raster when `None`, naming
    /// this budget's option.
    pub(crate) fn refusal(&self, declared: Option<&str>) -> Error {
        REFUSALS.with(|n| n.set(n.get().wrapping_add(1)));
        let available = self.available();
        let limit = if available == self.max {
            format!("{}={}", self.option, self.max)
        } else {
            format!("the {available} bytes left of {}={} by eager rasters held open", self.option, self.max)
        };
        Error::ResourceLimit(match declared {
            Some(declared) => format!("the raster is read eagerly and declares {declared}, more than {limit}"),
            None => format!("the raster is read eagerly, which {limit} leaves no memory for"),
        })
    }

    /// Runs `f` with this budget bounding what rasters opened on the calling thread may declare
    /// ([`check`]), as [`MAX_DECLARED_BYTES_OPTION`] does, so a reader that checks its header
    /// refuses an oversized raster before decoding its pixels.
    pub(crate) fn scope<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<EagerBudget>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let previous = self.0.take();
                EAGER_SCOPE.with(|scope| *scope.borrow_mut() = previous);
            }
        }
        let _restore = Restore(EAGER_SCOPE.with(|scope| scope.borrow_mut().replace(self.clone())));
        f()
    }
}

/// Opens `path` for a reader that keeps the sources it opens (a VRT's): by window when its format
/// allows, else under `budget` when one is given. A source the budget refuses (not another bound)
/// while part of it is held calls `close_cached`, when `has_cached`, to close the reader's
/// sources (nested VRTs among them hold their own eager sources), and is opened again. An eager
/// source comes with its hold of `budget`, to keep while the source is kept.
pub(crate) fn open_source_to_keep(
    path: &str,
    budget: Option<&EagerBudget>,
    has_cached: bool,
    close_cached: impl FnOnce(),
) -> Result<(LazyRaster, Option<EagerHold>)> {
    let Some(budget) = budget else {
        return Ok((crate::open_raster_lazy(path)?, None));
    };
    open_to_keep(budget, has_cached, close_cached, |budget| LazyRaster::open_with_eager_budget(path, budget))
}

/// [`open_source_to_keep`] of a raster `open` opens under `budget`, for a reader that opens its
/// sources its own way (a STAC mosaic's items, each checked and signed before it is opened).
pub(crate) fn open_to_keep(
    budget: &EagerBudget,
    has_cached: bool,
    close_cached: impl FnOnce(),
    open: impl Fn(&EagerBudget) -> Result<LazyRaster>,
) -> Result<(LazyRaster, Option<EagerHold>)> {
    let (opened, refused) = EagerBudget::watch_refusals(|| open(budget));
    let source = match opened {
        Err(Error::ResourceLimit(_)) if refused && budget.is_held() && has_cached => {
            close_cached();
            open(budget)?
        }
        opened => opened?,
    };
    let hold = budget.hold_for(&source);
    Ok((source, hold))
}

/// The bytes of an eager raster accounted for by an [`EagerBudget`], released when dropped.
#[derive(Debug)]
pub(crate) struct EagerHold {
    held: std::sync::Arc<std::sync::atomic::AtomicU64>,
    bytes: u64,
}

impl Drop for EagerHold {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes, std::sync::atomic::Ordering::AcqRel);
    }
}

thread_local! {
    /// How many rasters an eager budget refused on this thread ([`EagerBudget::watch_refusals`]).
    static REFUSALS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The [`EagerBudget`] [`check`] applies on this thread, set by [`EagerBudget::scope`].
    static EAGER_SCOPE: std::cell::RefCell<Option<EagerBudget>> = const { std::cell::RefCell::new(None) };
}

/// [`check`] for a raster read whole, or a header (a dataset without its pixels).
pub(crate) fn check_dataset(ds: &RasterDataset) -> Result<()> {
    let r = &ds.raster;
    check(r.cols, r.rows, r.bands, r.data_type, ds.complex)
}

/// The decoded pixel bytes declared by `r` (`width x height x bands x sample_bytes`, saturating).
pub(crate) fn lazy_declared_bytes(r: &LazyRaster) -> u128 {
    [r.height(), r.band_count(), r.data_type().size_bytes()].iter().fold(r.width() as u128, |n, &d| n.saturating_mul(d as u128))
}

/// [`check`] for a raster opened to be read by window.
pub(crate) fn check_lazy(r: &LazyRaster) -> Result<()> {
    check(r.width(), r.height(), r.band_count(), r.data_type(), r.is_complex())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::with_options;

    #[test]
    fn kept_sources_close_for_budget_refusals_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eager.asc");
        let cfg = crate::raster::RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::F32, ..Default::default() };
        let raster = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::F32(vec![1.0; 16])).unwrap();
        crate::write_raster_dataset(&RasterDataset::new(raster, false), path.to_str().unwrap(), &Default::default()).unwrap();
        let path = path.to_str().unwrap();
        let budget = EagerBudget::new(64, "TEST_BUDGET");
        let mut held = Some(budget.hold(32));
        // Another bound refuses it: the kept sources stay open.
        let mut closed = false;
        let refused =
            with_options(&[(MAX_DECLARED_BYTES_OPTION, "8")], || open_source_to_keep(path, Some(&budget), true, || closed = true));
        assert!(matches!(refused, Err(Error::ResourceLimit(m)) if m.contains(MAX_DECLARED_BYTES_OPTION)));
        assert!(!closed);
        // The budget refuses it while held: the kept sources close, and it opens.
        let opened = open_source_to_keep(path, Some(&budget), true, || {
            closed = true;
            held = None;
        });
        assert!(closed && held.is_none());
        let (source, hold) = opened.unwrap();
        assert!(!source.is_lazy() && hold.is_some());
    }

    #[test]
    fn complex_component_counts_refuse_address_space_overflow() {
        assert_eq!(component_band_count(usize::MAX, false).unwrap(), usize::MAX);
        assert_eq!(component_band_count(usize::MAX / 2, true).unwrap(), usize::MAX - 1);
        assert!(matches!(component_band_count(usize::MAX / 2 + 1, true), Err(Error::ResourceLimit(_))));
    }

    /// Unset, nothing is refused; each option refuses what exceeds it and allows what equals it.
    #[test]
    fn each_bound_refuses_more_than_it_allows() {
        assert!(check(usize::MAX, usize::MAX, usize::MAX, DataType::F64, false).is_ok());
        // 10 x 20 pixels of 3 bands of 4 bytes: 2,400 bytes.
        let declared = || check(10, 20, 3, DataType::F32, false);
        with_options(&[(MAX_DECLARED_BYTES_OPTION, "2400")], || assert!(declared().is_ok()));
        with_options(&[(MAX_DECLARED_BYTES_OPTION, "2399")], || {
            let e = declared().unwrap_err();
            assert!(matches!(e, Error::ResourceLimit(_)), "{e:?}");
            assert_eq!(
                e.to_string(),
                "the raster declares 10 x 20 pixels in 3 band(s), 2400 bytes, more than TERRIO_MAX_DECLARED_BYTES=2399"
            );
        });
        with_options(&[(MAX_BANDS_OPTION, "3")], || assert!(declared().is_ok()));
        with_options(&[(MAX_BANDS_OPTION, "2")], || {
            let e = declared().unwrap_err();
            assert!(matches!(e, Error::ResourceLimit(_)), "{e:?}");
            assert_eq!(e.to_string(), "the raster declares 3 bands, more than TERRIO_MAX_BANDS=2");
        });
    }

    /// A complex band counts once, its parts both counted in its bytes; sizes that overflow are
    /// refused, not wrapped.
    #[test]
    fn complex_bands_and_huge_sizes_are_counted_whole() {
        // Two CFloat32 bands, held as four Float32 parts: 2 x 2 x 4 x 4 = 64 bytes.
        let complex = || check(2, 2, 4, DataType::F32, true);
        with_options(&[(MAX_BANDS_OPTION, "2")], || assert!(complex().is_ok()));
        with_options(&[(MAX_BANDS_OPTION, "1")], || assert!(complex().is_err()));
        with_options(&[(MAX_DECLARED_BYTES_OPTION, "64")], || assert!(complex().is_ok()));
        with_options(&[(MAX_DECLARED_BYTES_OPTION, "63")], || assert!(complex().is_err()));
        with_options(&[(MAX_DECLARED_BYTES_OPTION, &u64::MAX.to_string())], || {
            assert!(check(usize::MAX, usize::MAX, 2, DataType::U8, false).is_err());
        });
    }

    /// Anything but a positive integer is an invalid argument naming the option: zero, a negative
    /// number, a number with a unit, a fraction, or one more than the largest `u64`. The largest is
    /// taken, and an empty or blank value is unset, as for the other options.
    #[test]
    fn invalid_values_name_the_option() {
        for (option, unit) in [(MAX_DECLARED_BYTES_OPTION, "bytes"), (MAX_BANDS_OPTION, "bands")] {
            for value in ["0", "-1", "4 GiB", "1.5", "18446744073709551616"] {
                with_options(&[(option, value)], || {
                    let e = check(1, 1, 1, DataType::U8, false).unwrap_err();
                    assert!(matches!(e, Error::InvalidArgument(_)), "{option}={value}: {e:?}");
                    assert_eq!(e.to_string(), format!("{option} must be a positive integer number of {unit}, not '{value}'"));
                });
            }
            for value in ["18446744073709551615", "", " "] {
                with_options(&[(option, value)], || assert!(check(1, 1, 1, DataType::U8, false).is_ok(), "{option}={value:?}"));
            }
        }
    }
}
