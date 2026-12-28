// SPDX-FileCopyrightText: Copyright (c) 1998, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2014, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 1998, 2003, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2008-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 1998, 2002, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2015, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2015, Faza Mahamood
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     gcore/rasterio.cpp
//     gcore/gdaldataset.cpp
//     apps/gdal_translate_lib.cpp
//     frmts/vrt/vrtsources.cpp
// Written to match the behavior of (no code is translated from these sources):
//   GDAL v3.13.3:
//     gcore/gdalrasterband.cpp (GDALRasterBand::GetMaskBand)
//     frmts/gtiff/gtiffrasterband.cpp (GTiffRasterBand::GetMaskBand, GetMaskFlags)
//     gcore/gdalnodatamaskband.cpp
//     gcore/gdalrescaledalphaband.cpp

//! Windows read into an output of another size, as GDAL's `RasterIO` reads them
//! ([`LazyRaster::read_resampled`]): from the stored resolution it chooses, by nearest neighbour
//! or with the kernels of `RasterIOResampled` ([`ResampledRead`]), invalid pixels weighted as
//! GDAL's mask bands weight them.

use crate::cancel::Cancellation;
use crate::cog::{MAX_PREFETCH_CHUNKS, read_bands};
use crate::dataset::{exact_nodata, fallible};
use crate::drivers::gdal_overview::{BandResampling, Mask, Method, ResampledRead, Sample, converted, nbits_max};
use crate::ops::Resampling;
use crate::ops::overview::OverviewSelection;
use crate::ops::translate::round_if_close;
use crate::ops::warp::KernelVersion;
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Error, LazyRaster, RasterDataset, Result, Window, WindowOptions};
use std::ops::Range;
use std::sync::Arc;

/// The type GDAL's kernels write their results in for a read of samples of type `source` into a
/// buffer of type `buffer`, when it is not the source's: from GDAL 3.13 the buffer's
/// (`bOperateInBufType` of `GDALRasterIOExtraArg`). GDAL 3.12 rounds the results to the source's
/// type and converts them after, so its profile (`TERRIO_GDAL_COMPAT=3.12`) gives `None`.
pub(crate) fn kernel_buffer_type(source: DataType, buffer: DataType) -> Option<DataType> {
    (source != buffer && KernelVersion::configured() == KernelVersion::Gdal313).then_some(buffer)
}

/// What [`LazyRaster::read_resampled`] reads: bands of a source window, into an output of a given
/// size, as GDAL's `RasterIO` reads them, which `gdal_translate -outsize` and rasterio's
/// `read(window=..., out_shape=..., resampling=...)` do. Use
/// [`LazyRaster::read_resampled_with_sampling`] to select integer-window nearest-neighbour sampling.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResampledReadOptions {
    /// The bands, numbered from 1 as in GDAL. Empty means all bands.
    pub bands: Vec<usize>,
    /// The source window in full-resolution pixels, `(x_off, y_off, x_size, y_size)`, possibly
    /// fractional, within the raster; `None` for the whole raster. GDAL is given it with the
    /// integer window rasterio gives: its offsets and sizes truncated, sizes at least 1. It may
    /// start before or end past the raster's edges by less than an output pixel, as GDAL's
    /// virtual datasets request a window of which the source covers the first or last output
    /// pixels in part: its integer window is then clamped to the raster.
    pub window: Option<(f64, f64, f64, f64)>,
    /// The output `(width, height)`.
    pub size: (usize, usize),
    /// Nearest neighbour (the default), bilinear, cubic, cubic spline, Lanczos, average, RMS or
    /// mode. As in GDAL, a paletted band is read by nearest neighbour rather than with the
    /// bilinear, cubic, cubic spline or Lanczos kernels. Average and RMS use the chosen level's
    /// palette colors and return indices into that palette, as GDAL 3.13.3 does.
    pub resampling: Resampling,
    /// The stored resolution read, as `gdal_translate -ovr` takes it. `Auto`, the default, is
    /// `RasterIO`'s choice when the output is smaller than the window: the overview whose
    /// reduction is the largest below the least reduced axis' times a threshold, 1.2 for nearest
    /// neighbour and 1.0 otherwise (or `GDAL_OVERVIEW_OVERSAMPLING_THRESHOLD`), plus 0.1. When it
    /// chooses the first overview of an external `.ovr`, it chooses again, as for that level,
    /// among the `.ovr`'s other images, as GDAL's band of that level has them as overviews.
    /// `AutoOffset(n)` reads, alone, the level `n` finer than the first overview no wider than
    /// the output (`Auto` past full resolution; `AutoOffset(0)` is `Auto`), `None` full
    /// resolution and `Level(i)` overview `i` (the last one when there are fewer). With
    /// [`WindowSampling::Fractional`], a level read alone uses the window as `gdal_translate`'s
    /// source requests it: values within 0.001 of a whole pixel are rounded to it, and sizes
    /// are rounded rather than truncated.
    pub overview: OverviewSelection,
}

/// How a resampled read samples its source window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum WindowSampling {
    /// Scale the fractional window to the chosen resolution, even for whole-pixel coordinates.
    #[default]
    Fractional,
    /// Match GDAL 3.13 nearest-neighbour `RasterIO` with an integer window. The offset and size
    /// must be whole pixels within the raster. At each overview, round and clamp them before
    /// sampling or choosing another overview. An explicitly selected level is rounded the same
    /// way and read alone. The output is georeferenced to the requested full-resolution window.
    Integer,
}

/// Where a band's validity comes from: GDAL's mask band of the band (`GetMaskFlags`), in the
/// order the GeoTIFF driver looks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaskKind {
    /// The dataset's mask, internal or a `.msk` sidecar (`GMF_PER_DATASET`).
    PerDataset,
    /// The band's nodata value (`GMF_NODATA`), which masks nothing outside the band's type.
    Nodata,
    /// The alpha band (numbered from 1) of a two- or four-band raster (`GMF_ALPHA`).
    Alpha(usize),
    /// All valid (`GMF_ALL_VALID`).
    AllValid,
}

/// The mask band of a band at the level read, as `GDALDataset::IRasterIO` compares them to
/// resample bands together: they share the dataset's mask or an alpha band, or are all valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LevelMask {
    AllValid,
    Nodata,
    Dataset,
    Alpha(usize),
    /// A mask band of the band's own: the all-valid one of an internal overview without a mask,
    /// which keeps the per-dataset flags of full resolution.
    Own(usize),
}

/// A level a read resamples from, and the windows GDAL reads it with.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Request {
    /// `None` for full resolution, else the overview.
    level: Option<usize>,
    /// The level's size.
    size: (usize, usize),
    /// The integer window GDAL is given, in the level's pixels.
    window: (usize, usize, usize, usize),
    /// The floating-point window, in the level's pixels.
    fwindow: (f64, f64, f64, f64),
}

impl Request {
    /// A plain copy: the buffer of the window's size, at whole pixels (`bUseIntegerRequestCoords`).
    fn is_copy(&self, buf: (usize, usize)) -> bool {
        let (x, y, w, h) = self.window;
        buf == (w, h) && self.fwindow == (x as f64, y as f64, w as f64, h as f64)
    }

    /// Whether the buffer is smaller than the window on either axis.
    fn reduces(&self, buf: (usize, usize)) -> bool {
        buf.0 < self.window.2 || buf.1 < self.window.3
    }

    /// Whether the buffer is smaller than the window on both axes.
    fn reduces_both(&self, buf: (usize, usize)) -> bool {
        buf.0 < self.window.2 && buf.1 < self.window.3
    }
}

/// How some bands are read from a level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    /// The window copied (`RasterIO` into a buffer of its size).
    Copy,
    /// Nearest-neighbour sampling.
    Nearest,
    /// `RasterIOResampled`'s kernels, band by band or, `dataset`, together
    /// (`GDALDataset::RasterIOResampled`).
    Kernel { dataset: bool },
    /// Nothing read: a level read alone whose window starts at its last column or row once
    /// rounded, of which `VRTSimpleSource::GetSrcDstWindow` reads nothing. The output keeps the
    /// value it starts with, each band's nodata value or 0.
    Fill,
}

/// Some of the bands of a read (their positions among those asked for), read from a level one
/// way.
#[derive(Debug, Clone, PartialEq)]
struct Part {
    bands: Range<usize>,
    request: Request,
    how: How,
}

/// A read checked: the bands, the request of full resolution, the buffer, and the level read
/// alone (`gdal_translate -ovr`), `None` when `RasterIO` chooses.
#[derive(Debug, Clone)]
struct Read {
    bands: Vec<usize>,
    full: Request,
    buf: (usize, usize),
    resampling: Resampling,
    fixed: Option<Option<usize>>,
    window_sampling: WindowSampling,
    /// The type the values are read in (GDAL's `eBufType`), when not each band's own.
    buffer_type: Option<DataType>,
    cancel: Option<Cancellation>,
}

impl Read {
    fn fixed_request(&self, level: Option<usize>, size: (usize, usize)) -> Request {
        match self.window_sampling {
            WindowSampling::Fractional => fixed_request(self.full, level, size),
            WindowSampling::Integer => level.map_or(self.full, |i| overview_request(self.full, i, size, self.window_sampling)),
        }
    }

    fn fixed_is_empty(&self, size: (usize, usize)) -> bool {
        self.window_sampling == WindowSampling::Fractional && fixed_is_empty(self.full, size)
    }
}

/// The source read into memory at once, at most: kernels resample rows of blocks of the buffer
/// from strips of the source of about this size.
pub(crate) const STRIP_BYTES: usize = 64 << 20;

/// The rows a source without blocks (a raster in memory) is sampled by nearest neighbour in.
const SAMPLE_ROWS: usize = 256;

impl LazyRaster {
    /// Reads a window of some bands into an output of another size, as GDAL's `RasterIO` reads
    /// it ([`ResampledReadOptions`]): `(bands, rows, cols)` band-major in the raster's type, as a
    /// dataset georeferenced to the output (the window's extent at the output's size, GCPs
    /// scaled with it).
    ///
    /// A window of the output's size at whole pixels is read as [`LazyRaster::read_window`]
    /// reads it. Otherwise the stored resolution is chosen, the window rounded to it as GDAL
    /// rounds it, and the level resampled:
    /// - by nearest neighbour, from the pixel centers GDAL samples, reading only the blocks
    ///   holding them, a row of blocks at a time (or the chunks, through
    ///   [`LazyRaster::read_sampled`]);
    /// - with `RasterIOResampled`'s kernels otherwise, band by band or, for bands sharing a mask
    ///   with bilinear, cubic, cubic spline or Lanczos kernels, together as
    ///   `GDALDataset::RasterIOResampled` does, a strip of the source at a time. Invalid pixels
    ///   (masked out by the level's mask, their band's nodata value or an alpha band) carry no
    ///   weight. As in GDAL, an overview without a mask of its own is all valid. For palette
    ///   Average and RMS, transparent palette entries and the declared nodata index are
    ///   excluded. As in GDAL 3.13.3, mixed level-mask values do not change their color
    ///   weights; a wholly invalid RasterIO block still uses its invalid-fill shortcut.
    ///
    /// # Errors
    ///
    /// When a band does not exist, the output is empty, the window is empty or not within the
    /// raster (reads past its edges are not supported, but for less than an output pixel past its
    /// right or bottom edge), the method is one only warps use (min, max, median, quartiles, sum),
    /// the bands are complex and the method is not nearest neighbour, or the read fails.
    ///
    /// ```no_run
    /// use terrio::ResampledReadOptions;
    /// use terrio::ops::Resampling;
    ///
    /// // As gdal_translate -outsize 512 512 -r average: from the overview RasterIO chooses.
    /// let mut cog = terrio::open_raster_lazy("https://example.com/cog.tif")?;
    /// let options = ResampledReadOptions { size: (512, 512), resampling: Resampling::Average, ..Default::default() };
    /// let small = cog.read_resampled(&options)?;
    /// assert_eq!((small.raster.cols, small.raster.rows), (512, 512));
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn read_resampled(&mut self, options: &ResampledReadOptions) -> Result<RasterDataset> {
        self.read_resampled_with_sampling(options, WindowSampling::Fractional)
    }

    /// Reads as [`LazyRaster::read_resampled`], stopping when `cancel` fires.
    ///
    /// # Errors
    ///
    /// As [`LazyRaster::read_resampled`], or [`Error::Cancelled`] when cancelled.
    pub fn read_resampled_with_cancel(&mut self, options: &ResampledReadOptions, cancel: Option<&Cancellation>) -> Result<RasterDataset> {
        self.read_resampled_with_sampling_and_cancel(options, WindowSampling::Fractional, cancel)
    }

    /// Reads as [`LazyRaster::read_resampled`] with the given [`WindowSampling`].
    ///
    /// # Errors
    ///
    /// As [`LazyRaster::read_resampled`]. Integer sampling also rejects fractional or
    /// out-of-bounds windows and resampling other than nearest neighbour.
    pub fn read_resampled_with_sampling(
        &mut self,
        options: &ResampledReadOptions,
        window_sampling: WindowSampling,
    ) -> Result<RasterDataset> {
        self.read_resampled_with_sampling_and_cancel(options, window_sampling, None)
    }

    fn read_resampled_with_sampling_and_cancel(
        &mut self,
        options: &ResampledReadOptions,
        window_sampling: WindowSampling,
        cancel: Option<&Cancellation>,
    ) -> Result<RasterDataset> {
        let cancel = cancel.filter(|c| !c.is_empty());
        if let Some(c) = cancel {
            c.check()?;
        }
        let _scope = self.enter_asset_read()?;
        let mut read = self.check_resampled(options, window_sampling, true)?;
        read.cancel = cancel.cloned();
        let kinds = self.mask_kinds(&read.bands);
        let data = self.resample_bands(&read, &kinds)?;
        self.resampled_dataset(&read, data)
    }

    /// Reads the mask bands of the bands of [`LazyRaster::read_resampled`] the same way, as
    /// GDAL's `GetMaskBand()->RasterIO()` reads them: `(bands, rows, cols)`, 0 for invalid pixels
    /// and 255 for valid ones, or values between where a kernel resampled them.
    ///
    /// - The dataset's mask (internal or a `.msk` sidecar) is resampled as a band of its own,
    ///   all valid, from its own overviews (the levels with a mask of their own, the sidecar's)
    ///   chosen as for pixels, else from full resolution.
    /// - A nodata value masks the pixels [`LazyRaster::read_resampled`] reads that are that value
    ///   (NaN for NaN), none when it is not one of the band's type's values. The Int64 and
    ///   UInt64 nodata tag of a GeoTIFF (or of a `.ovr` level, when that level's nodata is its
    ///   own) is compared at its original precision; other nodata values, including PAM
    ///   overrides, are compared as Float64.
    /// - The alpha band of a two- or four-band raster is the other bands' mask: a Byte one read as
    ///   a band, a UInt16 one rescaled to 0–255 as GDAL's `GDALRescaledAlphaBand` does, from full
    ///   resolution.
    /// - Bands without one are all valid.
    ///
    /// # Errors
    ///
    /// As [`LazyRaster::read_resampled`].
    pub fn read_resampled_masks(&mut self, options: &ResampledReadOptions) -> Result<Vec<u8>> {
        self.read_resampled_masks_with_sampling(options, WindowSampling::Fractional)
    }

    /// Reads as [`LazyRaster::read_resampled_masks`], stopping when `cancel` fires.
    ///
    /// # Errors
    ///
    /// As [`LazyRaster::read_resampled_masks`], or [`Error::Cancelled`] when cancelled.
    pub fn read_resampled_masks_with_cancel(&mut self, options: &ResampledReadOptions, cancel: Option<&Cancellation>) -> Result<Vec<u8>> {
        self.read_resampled_masks_in_with_cancel(options, WindowSampling::Fractional, None, cancel)
    }

    /// Reads as [`LazyRaster::read_resampled_masks`] with the given [`WindowSampling`].
    ///
    /// # Errors
    ///
    /// As [`LazyRaster::read_resampled_with_sampling`].
    pub fn read_resampled_masks_with_sampling(
        &mut self,
        options: &ResampledReadOptions,
        window_sampling: WindowSampling,
    ) -> Result<Vec<u8>> {
        self.read_resampled_masks_in(options, window_sampling, None)
    }

    pub(crate) fn read_resampled_masks_in(
        &mut self,
        options: &ResampledReadOptions,
        window_sampling: WindowSampling,
        window: Option<(usize, usize, usize, usize)>,
    ) -> Result<Vec<u8>> {
        self.read_resampled_masks_in_with_cancel(options, window_sampling, window, None)
    }

    /// Reads the per-dataset mask (internal or `.msk` sidecar) resampled to `options.size` from
    /// `options.window` and `options.overview`, without reading pixel data.
    pub(crate) fn read_resampled_dataset_mask(&mut self, options: &ResampledReadOptions) -> Result<Vec<u8>> {
        let _scope = self.enter_asset_read()?;
        let read = self.check_resampled(options, WindowSampling::Fractional, false)?;
        self.resampled_mask_band(&read)
    }

    fn read_resampled_masks_in_with_cancel(
        &mut self,
        options: &ResampledReadOptions,
        window_sampling: WindowSampling,
        window: Option<(usize, usize, usize, usize)>,
        cancel: Option<&Cancellation>,
    ) -> Result<Vec<u8>> {
        let cancel = cancel.filter(|c| !c.is_empty());
        if let Some(c) = cancel {
            c.check()?;
        }
        let _scope = self.enter_asset_read()?;
        let mut read = self.check_resampled(options, window_sampling, false)?;
        read.cancel = cancel.cloned();
        if let Some(window) = window {
            read.full.window = window;
        }
        let kinds = self.read_mask_kinds(&read);
        self.check_resampled_mask_buffers(&read, &kinds, false)?;
        // A nodata mask band reads its band band by band, as a read of that band alone does.
        let mut nodata = Vec::with_capacity(read.bands.len());
        for (k, &b) in read.bands.iter().enumerate() {
            if let Some(c) = &read.cancel {
                c.check()?;
            }
            nodata.push(match kinds[k] {
                MaskKind::Nodata => Some(self.resample_bands(&Read { bands: vec![b], ..read.clone() }, &kinds[k..k + 1])?),
                _ => None,
            });
        }
        let n = read.buf.0 * read.buf.1;
        let retained = nodata
            .iter()
            .flatten()
            .map(raster_capacity_bytes)
            .try_fold(0usize, usize::checked_add)
            .ok_or_else(|| fallible::out_of_memory(None, "resampled nodata pixels"))?;
        self.resampled_masks(&read, &kinds, |k| nodata[k].as_ref().map(|d| (d, 0)), n, retained)
    }

    /// Reads [`LazyRaster::read_resampled`] and [`LazyRaster::read_resampled_masks`] at once:
    /// nodata masks are computed from the pixels read rather than from a second read.
    ///
    /// # Errors
    ///
    /// As [`LazyRaster::read_resampled`].
    pub fn read_resampled_with_masks(&mut self, options: &ResampledReadOptions) -> Result<(RasterDataset, Vec<u8>)> {
        self.read_resampled_with_masks_and_sampling(options, WindowSampling::Fractional)
    }

    /// Reads as [`LazyRaster::read_resampled_with_masks`], stopping when `cancel` fires.
    ///
    /// # Errors
    ///
    /// As [`LazyRaster::read_resampled_with_masks`], or [`Error::Cancelled`] when cancelled.
    pub fn read_resampled_with_masks_and_cancel(
        &mut self,
        options: &ResampledReadOptions,
        cancel: Option<&Cancellation>,
    ) -> Result<(RasterDataset, Vec<u8>)> {
        self.read_resampled_with_masks_and_sampling_and_cancel(options, WindowSampling::Fractional, cancel)
    }

    /// Reads as [`LazyRaster::read_resampled_with_masks`] with the given [`WindowSampling`].
    ///
    /// # Errors
    ///
    /// As [`LazyRaster::read_resampled_with_sampling`].
    pub fn read_resampled_with_masks_and_sampling(
        &mut self,
        options: &ResampledReadOptions,
        window_sampling: WindowSampling,
    ) -> Result<(RasterDataset, Vec<u8>)> {
        self.read_resampled_with_masks_and_sampling_and_cancel(options, window_sampling, None)
    }

    fn read_resampled_with_masks_and_sampling_and_cancel(
        &mut self,
        options: &ResampledReadOptions,
        window_sampling: WindowSampling,
        cancel: Option<&Cancellation>,
    ) -> Result<(RasterDataset, Vec<u8>)> {
        let cancel = cancel.filter(|c| !c.is_empty());
        if let Some(c) = cancel {
            c.check()?;
        }
        let _scope = self.enter_asset_read()?;
        let mut read = self.check_resampled(options, window_sampling, false)?;
        read.cancel = cancel.cloned();
        let kinds = self.read_mask_kinds(&read);
        self.check_resampled_mask_buffers(&read, &kinds, true)?;
        let data = self.resample_bands(&read, &kinds)?;
        let n = read.buf.0 * read.buf.1;
        // GDAL reads bands with a nodata mask band by band, as the read did.
        let masks = self.resampled_masks(&read, &kinds, |k| Some((&data, k)), n, raster_capacity_bytes(&data))?;
        Ok((self.resampled_dataset(&read, data)?, masks))
    }

    /// Reads as [`LazyRaster::read_resampled`] does, each band through its own `RasterIO`, as
    /// [`LazyRaster::read_resampled`] (`together`) or [`LazyRaster::read_resampled_by_band`] into a
    /// buffer of type `buffer`, as GDAL 3.13 resamples into a type other than the source's
    /// ([`kernel_buffer_type`]): the pixels, and the dataset of the read without them, whose data
    /// type is the source's.
    pub(crate) fn read_resampled_into(
        &mut self,
        options: &ResampledReadOptions,
        together: bool,
        buffer: DataType,
    ) -> Result<(RasterDataset, RasterData)> {
        let _scope = self.enter_asset_read()?;
        let mut read = self.check_resampled(options, WindowSampling::Fractional, true)?;
        // The output; `resample` checks what the kernels hold beside it, a strip at a time.
        Self::check_resampled_buffer(read.buf, read.bands.len(), read.bands.len() * buffer.size_bytes(), "a resampled read")?;
        read.buffer_type = Some(buffer);
        let kinds = self.mask_kinds(&read.bands);
        let data = if together { self.resample_bands(&read, &kinds)? } else { self.resample_each_band(&read, &kinds)? };
        let mut dataset = self.resampled_dataset(&read, data)?;
        let source_type = self.data_type();
        let data = std::mem::replace(&mut dataset.raster.data, RasterData::new_filled(source_type, 0, 0.0));
        dataset.raster.data_type = source_type;
        Ok((dataset, data))
    }

    /// GDAL's virtual datasets read bands that are not the dataset's first ones in order: never
    /// resampled together.
    pub(crate) fn read_resampled_by_band(&mut self, options: &ResampledReadOptions) -> Result<RasterDataset> {
        self.read_resampled_by_band_in(options, None)
    }

    /// [`LazyRaster::read_resampled_by_band`] given also the integer window, which chooses the
    /// overview, as a virtual dataset's source is given both (`VRTSimpleSource::RasterIO()`).
    pub(crate) fn read_resampled_by_band_in(
        &mut self,
        options: &ResampledReadOptions,
        window: Option<(usize, usize, usize, usize)>,
    ) -> Result<RasterDataset> {
        let _scope = self.enter_asset_read()?;
        let mut read = self.check_resampled(options, WindowSampling::Fractional, true)?;
        if let Some(window) = window {
            read.full.window = window;
        }
        let kinds = self.mask_kinds(&read.bands);
        let data = self.resample_each_band(&read, &kinds)?;
        self.resampled_dataset(&read, data)
    }

    /// The bands of a read, each resampled alone.
    fn resample_each_band(&mut self, read: &Read, kinds: &[MaskKind]) -> Result<RasterData> {
        let n = read.buf.0 * read.buf.1;
        let mut data: Option<RasterData> = None;
        for (k, &b) in read.bands.iter().enumerate() {
            let band = self.resample_bands(&Read { bands: vec![b], ..read.clone() }, &kinds[k..k + 1])?;
            // The band of a read of one band is the read: kept rather than copied.
            if data.is_none() && band.len() == read.bands.len() * n {
                data = Some(band);
                continue;
            }
            let data = data.get_or_insert_with(|| RasterData::new_filled(band.data_type(), read.bands.len() * n, 0.0));
            place(data, &band, k * n);
        }
        data.ok_or_else(|| Error::InvalidArgument("no band to read".into()))
    }

    /// Resamples a VRT source into a buffer of type `buffer_type` (the source's own when `None`).
    pub(crate) fn read_vrt_source(
        &mut self,
        options: &ResampledReadOptions,
        window: (usize, usize, usize, usize),
        buffer_type: Option<DataType>,
    ) -> Result<RasterData> {
        let _scope = self.enter_asset_read()?;
        let mut read = self.check_resampled(options, WindowSampling::Fractional, true)?;
        if let Some(dtype) = buffer_type {
            Self::check_resampled_buffer(read.buf, 1, dtype.size_bytes(), "a VRT source read")?;
        }
        read.full.window = window;
        read.buffer_type = buffer_type;
        let kinds = self.mask_kinds(&read.bands);
        self.resample_bands(&read, &kinds)
    }

    /// Checks a read and resolves its bands and windows.
    fn check_resampled(&self, o: &ResampledReadOptions, window_sampling: WindowSampling, pixels: bool) -> Result<Read> {
        let bands = read_bands(&o.bands, self.band_count())?;
        let (bw, bh) = o.size;
        if bw == 0 || bh == 0 {
            return Err(Error::InvalidArgument(format!("the output size {bw}x{bh} is empty")));
        }
        // An output no allocator can hold is refused before any buffer is sized from it, and so is
        // one the process cannot hold: allocated beyond the usable memory, it would kill the
        // process as its pages are written (a translation that does not stream reads its whole
        // output so).
        if pixels {
            let what = "a resampled read";
            let output_type = crate::ops::common_type(bands.iter().map(|&b| self.band_data_type(b)));
            let sample_bytes = fallible::len(&[output_type.size_bytes(), bands.len()], what)?;
            Self::check_resampled_buffer(o.size, bands.len(), sample_bytes, what)?;
        }
        match o.resampling {
            Resampling::Nearest
            | Resampling::Bilinear
            | Resampling::Cubic
            | Resampling::CubicSpline
            | Resampling::Lanczos
            | Resampling::Average
            | Resampling::Rms
            | Resampling::Mode => {}
            m => return Err(Error::Unsupported(format!("'{}' resampling applies to warps, not to reads", m.name()))),
        }
        if self.is_complex() && o.resampling != Resampling::Nearest {
            return Err(Error::Unsupported("complex bands are read into another size by nearest neighbour only".into()));
        }
        let (w, h) = (self.width(), self.height());
        let fwindow = o.window.unwrap_or((0.0, 0.0, w as f64, h as f64));
        let (x, y, xs, ys) = fwindow;
        if window_sampling == WindowSampling::Integer {
            if o.resampling != Resampling::Nearest {
                return Err(Error::InvalidArgument("integer window sampling requires nearest-neighbour resampling".into()));
            }
            if [x, y, xs, ys].iter().any(|v| v.fract() != 0.0) {
                return Err(Error::InvalidArgument(format!("integer window sampling requires whole-pixel offsets and sizes: {fwindow:?}")));
            }
        }
        // Past an edge by less than an output pixel at most, as the window GDAL's virtual datasets
        // give a source whose edge falls within an output pixel (`VRTSimpleSource`).
        let ends = |off: f64, len: f64, n: usize, buf: usize| off + len <= n as f64 || off + len - (n as f64) < len / buf as f64;
        let starts = |off: f64, len: f64, buf: usize| off >= 0.0 || -off < len / buf as f64;
        let inside = [x, y, xs, ys].iter().all(|v| v.is_finite())
            && xs > 0.0
            && ys > 0.0
            && x < w as f64
            && y < h as f64
            && match window_sampling {
                WindowSampling::Fractional => starts(x, xs, bw) && starts(y, ys, bh) && ends(x, xs, w, bw) && ends(y, ys, h, bh),
                WindowSampling::Integer => x >= 0.0 && y >= 0.0 && xs as usize <= w - x as usize && ys as usize <= h - y as usize,
            };
        if !inside {
            return Err(Error::InvalidArgument(format!("the window {fwindow:?} is empty or not within the {w}x{h} raster")));
        }
        // The integer window rasterio gives GDAL with the floating-point one, within the raster
        // (a negative offset as 0).
        let (xi, yi) = (x.max(0.0) as usize, y.max(0.0) as usize);
        let window = (xi, yi, (xs.max(1.0) as usize).min(w - xi), (ys.max(1.0) as usize).min(h - yi));
        let full = Request { level: None, size: (w, h), window, fwindow };
        let fixed = match o.overview {
            OverviewSelection::Auto | OverviewSelection::AutoOffset(0) => None,
            OverviewSelection::None => Some(None),
            selection => fixed_level(selection, &self.overviews(), bw),
        };
        Ok(Read { bands, full, buf: o.size, resampling: o.resampling, fixed, window_sampling, buffer_type: None, cancel: None })
    }

    /// The output masks and the buffers retained while producing them. All-valid masks
    /// need no pixels. Nodata-only reads keep each requested nodata band's pixel buffer;
    /// combined reads reuse their pixel output. Dataset and alpha masks are cached once.
    fn check_resampled_mask_buffers(&self, read: &Read, kinds: &[MaskKind], pixels: bool) -> Result<()> {
        let what = "a resampled mask read";
        let mut sample_bytes = read.bands.len();
        if pixels {
            let dtype = crate::ops::common_type(read.bands.iter().map(|&b| self.band_data_type(b)));
            sample_bytes = sample_bytes
                .checked_add(fallible::len(&[dtype.size_bytes(), read.bands.len()], what)?)
                .ok_or_else(|| fallible::out_of_memory(None, what))?;
        }
        let (mut nodata, mut dataset, mut alpha, mut alpha_working) = (false, 0usize, 0usize, 0usize);
        for (&kind, &band) in kinds.iter().zip(&read.bands) {
            match kind {
                MaskKind::AllValid => {}
                MaskKind::Nodata => {
                    nodata = true;
                    if !pixels {
                        sample_bytes = sample_bytes
                            .checked_add(self.band_data_type(band).size_bytes())
                            .ok_or_else(|| fallible::out_of_memory(None, what))?;
                    }
                }
                MaskKind::PerDataset => dataset = 1,
                MaskKind::Alpha(band) => {
                    alpha = 1;
                    // Byte alpha returns its resampled buffer directly. A copied UInt16
                    // alpha holds the source and its byte conversion together; a resized
                    // UInt16 alpha is rescaled to bytes before resampling, then copied.
                    alpha_working = if self.band_data_type(band) == DataType::U8 {
                        1
                    } else if self.rescaled_alpha_request(read).is_copy(read.buf) {
                        3
                    } else {
                        2
                    };
                }
            }
        }
        // The per-band nodata mask is temporary; previously produced alpha/dataset masks
        // stay cached while it is appended. Alpha conversion and nodata conversion do not
        // run simultaneously, so use their peak rather than summing those temporaries.
        let working = dataset + alpha_working.max(alpha + usize::from(nodata));
        sample_bytes = sample_bytes.checked_add(working).ok_or_else(|| fallible::out_of_memory(None, what))?;
        Self::check_resampled_buffer(read.buf, read.bands.len(), sample_bytes, what)
    }

    /// GDAL's mask band of each band (see [`MaskKind`]).
    fn mask_kinds(&mut self, bands: &[usize]) -> Vec<MaskKind> {
        if self.has_mask() {
            return vec![MaskKind::PerDataset; bands.len()];
        }
        let alpha = self.mask_alpha();
        bands
            .iter()
            .map(|&b| match (self.band_nodata(b), alpha) {
                (Some(_), _) => MaskKind::Nodata,
                (None, Some(a)) if a != b => MaskKind::Alpha(a),
                _ => MaskKind::AllValid,
            })
            .collect()
    }

    /// The mask kinds of a read's bands (see [`MaskKind`]): those of the level read alone, a
    /// dataset of its own (`gdal_translate -ovr`), else of full resolution.
    fn read_mask_kinds(&mut self, read: &Read) -> Vec<MaskKind> {
        let kinds = self.mask_kinds(&read.bands);
        let level = read.fixed.flatten();
        // GDAL can attach the base dataset's sidecar mask overview to the corresponding
        // external raster overview. A band read at that scale can use the attached mask.
        let attached_mask = read.window_sampling == WindowSampling::Integer
            && kinds.contains(&MaskKind::PerDataset)
            && level.is_some_and(|i| self.mask_band_overviews().contains(&self.overviews()[i]));
        kinds
            .iter()
            .zip(&read.bands)
            .map(|(&k, &b)| if attached_mask && k == MaskKind::PerDataset { k } else { self.kind_at(k, b, level) })
            .collect()
    }

    /// The alpha band GDAL takes as the other bands' mask band: band 2 of two or band 4 of four,
    /// when its color interpretation is alpha and its type Byte or UInt16.
    fn mask_alpha(&mut self) -> Option<usize> {
        let count = self.band_count();
        if !matches!(count, 2 | 4) {
            return None;
        }
        let alpha = crate::ops::overview::alpha_band(self)? + 1;
        (alpha == count && matches!(self.band_data_type(alpha), DataType::U8 | DataType::U16)).then_some(alpha)
    }

    /// The pixels of a read, `(bands, rows, cols)`.
    fn resample_bands(&mut self, read: &Read, kinds: &[MaskKind]) -> Result<RasterData> {
        let vrt = self.driver() == crate::formats::RasterDriver::VRT;
        // When a non-TIFF source (such as a VRT) has an external `.ovr` sidecar and Auto overview
        // selection chooses one of those `.ovr` levels, GDAL 3.13.3 reads from the `.ovr` rather
        // than forwarding the read to the VRT's underlying sources.
        let uses_sidecar_ovr =
            self.has_sidecar_ovr() && read.fixed.is_none() && self.overview_of(read, read.full, &self.level_overviews(None)).is_some();
        if !read.full.is_copy(read.buf) && !uses_sidecar_ovr && (read.fixed.is_none() || (vrt && read.fixed == Some(None))) {
            let mut options = ResampledReadOptions {
                bands: read.bands.clone(),
                window: Some(read.full.fwindow),
                size: read.buf,
                resampling: read.resampling,
                overview: if read.fixed.is_none() { OverviewSelection::Auto } else { OverviewSelection::None },
            };
            if vrt && read.resampling != Resampling::Nearest {
                // A VRT decides whether to forward the read to its sources for each band.
                if read.bands.len() == 1 {
                    if let Some(data) = self.source_read_resampled_as(&options, read.buffer_type)? {
                        return Ok(data);
                    }
                } else {
                    let mut forwarded = Vec::with_capacity(read.bands.len());
                    for &band in &read.bands {
                        options.bands.clear();
                        options.bands.push(band);
                        forwarded.push(self.source_read_resampled_as(&options, read.buffer_type)?);
                    }
                    if forwarded.iter().any(Option::is_some) {
                        let mut parts = Vec::with_capacity(read.bands.len());
                        for (i, data) in forwarded.into_iter().enumerate() {
                            parts.push(match data {
                                Some(data) => data,
                                None => {
                                    self.read_resampled_parts(&Read { bands: vec![read.bands[i]], ..read.clone() }, &kinds[i..i + 1])?
                                }
                            });
                        }
                        let data_type = crate::ops::common_type(parts.iter().map(RasterData::data_type));
                        for data in &mut parts {
                            if data.data_type() != data_type {
                                *data = RasterData::from_f64_vec(data_type, data.to_f64_vec());
                            }
                        }
                        return Ok(concat(parts));
                    }
                }
            } else if !vrt && let Some(data) = self.source_read_resampled_as(&options, read.buffer_type)? {
                return Ok(data);
            }
        }
        self.read_resampled_parts(read, kinds)
    }

    fn read_resampled_parts(&mut self, read: &Read, kinds: &[MaskKind]) -> Result<RasterData> {
        let parts = self.plan(read, kinds);
        let n = read.buf.0 * read.buf.1;
        let mut out: Option<RasterData> = None;
        for part in &parts {
            if let Some(c) = &read.cancel {
                c.check()?;
            }
            let mut data = self.read_part(read, kinds, part)?;
            // A part of every band is the read: kept rather than copied.
            if out.is_none() && data.len() == read.bands.len() * n {
                out = Some(data);
                continue;
            }
            let out = out.get_or_insert_with(|| RasterData::new_filled(data.data_type(), read.bands.len() * n, 0.0));
            if data.data_type() != out.data_type() {
                // Bands of several types: in the type of the first read.
                data = RasterData::from_f64_vec(out.data_type(), data.to_f64_vec());
            }
            place(out, &data, part.bands.start * n);
        }
        out.ok_or_else(|| Error::InvalidArgument("no band to read".into()))
    }

    /// The dataset of a read's pixels, georeferenced to the output.
    fn resampled_dataset(&mut self, read: &Read, data: RasterData) -> Result<RasterDataset> {
        let gt = self.geo_transform();
        let (x, y, xs, ys) = read.full.fwindow;
        let (bw, bh) = (read.buf.0 as f64, read.buf.1 as f64);
        let (rx, ry) = (xs / bw, ys / bh);
        let geo_transform = [gt[0] + x * gt[1] + y * gt[2], gt[1] * rx, gt[2] * ry, gt[3] + x * gt[4] + y * gt[5], gt[4] * rx, gt[5] * ry];
        let gcp = |pixel: f64, line: f64| ((pixel - x) * bw / xs, (line - y) * bh / ys);
        // The whole image at full resolution: not an overview read alone at the raster's size.
        let whole = read.full.is_copy(read.buf) && read.buf == read.full.size && read.fixed.is_none_or(|level| level.is_none());
        // The nodata values of the dataset read: a level read alone is one of its own
        // (`gdal_translate -ovr`), whose bands an external overview's tags describe.
        let nodata = self.level_band_nodata(&read.bands, read.fixed.flatten());
        // RasterDataset carries one table for a single-band palette result. Multi-band
        // outputs, including duplicate band requests, follow window_dataset's no-table policy.
        let colors = if read.bands == [1] && self.has_color_table_metadata() {
            let kinds = self.read_mask_kinds(read);
            let plan = self.plan(read, &kinds);
            let level = plan.first().map_or(read.fixed.flatten(), |part| part.request.level);
            Some(self.level_color_table(level)?.to_vec())
        } else {
            None
        };
        let mut dataset = self.window_dataset(&read.bands, nodata, data, read.buf, geo_transform, gcp, whole)?;
        self.apply_integer_nodata(&mut dataset, &read.bands, read.fixed.flatten());
        if let Some(colors) = colors {
            dataset.color_table = colors;
        }
        if let Some(level) = read.fixed {
            if let Some(bits) = self.level_sample_bits(level) {
                dataset.set_sample_bits(bits);
            } else if level.is_some() {
                dataset.set_sample_bits(0);
            }
        } else if self.dataset().is_none() || self.has_sidecar_ovr() {
            // Include the base even without overviews. Every candidate width must be known.
            dataset.set_sample_bits(self.widest_sample_bits().unwrap_or(0));
        }
        Ok(dataset)
    }

    /// How the bands of a read are read, as GDAL's `RasterIO` reads them: from which level, and
    /// band by band or together.
    fn plan(&mut self, read: &Read, kinds: &[MaskKind]) -> Vec<Part> {
        let all = 0..read.bands.len();
        // `GDALDataset::IRasterIO` resamples bands together with these kernels only.
        let together = read.bands.len() > 1 && interpolates(read.resampling);
        if let Some(level) = read.fixed {
            let size = level.map_or(read.full.size, |i| self.overviews()[i]);
            let request = read.fixed_request(level, size);
            if read.fixed_is_empty(size) {
                return vec![Part { bands: all, request, how: How::Fill }];
            }
            return self.at_level(read, kinds, all, request, together);
        }
        if read.full.is_copy(read.buf) {
            return vec![Part { bands: all, request: read.full, how: How::Copy }];
        }
        let levels = self.level_overviews(None);
        self.plan_from(read, kinds, read.full, &levels)
    }

    /// How GDAL 3.13.3's `GDALDataset::IRasterIO` reads the bands of a read from the dataset of a level, of
    /// request `base`, whose band has overviews `levels` (see [`LazyRaster::level_overviews`]).
    fn plan_from(&mut self, read: &Read, kinds: &[MaskKind], base: Request, levels: &[usize]) -> Vec<Part> {
        let all = 0..read.bands.len();
        // `GDALDataset::IRasterIO` resamples bands together with these kernels only.
        let together = read.bands.len() > 1 && interpolates(read.resampling);
        if together && !levels.is_empty() && base.reduces(read.buf) {
            // The dataset reads an overview's dataset when the buffer is smaller on both axes,
            // which reads its own overviews in turn; otherwise, or when it keeps its level, its
            // bands (which have overviews) are read band by band, each choosing its level as
            // `GDALRasterBand::IRasterIO` does.
            let chosen = self.overview_of(read, base, levels);
            if base.reduces_both(read.buf)
                && let Some(request) = chosen
            {
                let levels = self.level_overviews(request.level);
                return self.plan_from(read, kinds, request, &levels);
            }
            let request = self.auto_request(read, base, chosen);
            return self.band_parts(read, all, request);
        }
        if together {
            return self.at_level(read, kinds, all, base, true);
        }
        let chosen = self.overview_of(read, base, levels);
        let request = self.auto_request(read, base, chosen);
        vec![Part { bands: all, request, how: self.band_how(read, request, &read.bands) }]
    }

    /// The parts of a read of some bands from a level, through `GDALDataset::IRasterIO` there
    /// when bands may be resampled `together`: the first bands sharing a mask together, the
    /// others band by band.
    fn at_level(&mut self, read: &Read, kinds: &[MaskKind], bands: Range<usize>, request: Request, together: bool) -> Vec<Part> {
        if request.is_copy(read.buf) {
            return vec![Part { bands, request, how: How::Copy }];
        }
        if !together || read.buf == (request.window.2, request.window.3) {
            return self.band_parts(read, bands, request);
        }
        let shared = self.shared_bands(read, kinds, request.level);
        let mut parts = Vec::new();
        if shared > 0 {
            parts.push(Part { bands: bands.start..bands.start + shared, request, how: How::Kernel { dataset: true } });
        }
        if bands.start + shared < bands.end {
            parts.extend(self.band_parts(read, bands.start + shared..bands.end, request));
        }
        parts
    }

    /// The parts of a read of `bands` from a level read band by band, as
    /// `GDALRasterBand::IRasterIO` reads each: consecutive bands read the same way (by nearest
    /// neighbour for a paletted band with an interpolating kernel, else resampled) share a part.
    fn band_parts(&self, read: &Read, bands: Range<usize>, request: Request) -> Vec<Part> {
        let mut parts: Vec<Part> = Vec::new();
        for i in bands {
            let how = self.band_how(read, request, &read.bands[i..=i]);
            match parts.last_mut() {
                Some(part) if part.how == how => part.bands.end = i + 1,
                _ => parts.push(Part { bands: i..i + 1, request, how }),
            }
        }
        parts
    }

    /// How `GDALRasterBand::IRasterIO` reads `bands` from a level: a copy, by nearest neighbour
    /// (for nearest neighbour, and a paletted band with an interpolating kernel), or resampled.
    fn band_how(&self, read: &Read, request: Request, bands: &[usize]) -> How {
        if request.is_copy(read.buf) {
            How::Copy
        } else if read.resampling == Resampling::Nearest
            || (interpolates(read.resampling) && bands.iter().any(|&b| self.level_band_has_color_table(b, request.level)))
        {
            How::Nearest
        } else {
            How::Kernel { dataset: false }
        }
    }

    /// The number of leading bands `GDALDataset::IRasterIO` resamples together at a level: of
    /// one type, without a color table, sharing a mask band (the dataset's mask, an alpha band)
    /// or all valid, a nodata mask ending them.
    fn shared_bands(&mut self, read: &Read, kinds: &[MaskKind], level: Option<usize>) -> usize {
        let mut first: Option<(LevelMask, DataType)> = None;
        let mut count = 0;
        for (k, &b) in read.bands.iter().enumerate() {
            let mask = self.level_mask(self.kind_at(kinds[k], b, level), b, level);
            let data_type = self.band_data_type(b);
            if self.level_band_has_color_table(b, level) || mask == LevelMask::Nodata {
                break;
            }
            match first {
                None => first = Some((mask, data_type)),
                Some((m, t)) => {
                    let shared = (m == LevelMask::AllValid && mask == LevelMask::AllValid)
                        || (m == mask && matches!(mask, LevelMask::Dataset | LevelMask::Alpha(_)));
                    if t != data_type || !shared {
                        break;
                    }
                }
            }
            count += 1;
        }
        count
    }

    /// Where a band's validity comes from at a level whose band has mask band `kind` at full
    /// resolution. An external overview is a dataset of its own (`GetMaskFlags` of its band): its
    /// own mask, else its own nodata value, else the alpha band; an internal one shares full
    /// resolution's.
    fn kind_at(&self, kind: MaskKind, band: usize, level: Option<usize>) -> MaskKind {
        let Some(i) = level.filter(|&i| !self.level_keeps_mask_flags(i)) else { return kind };
        if self.level_has_own_mask(i) {
            MaskKind::PerDataset
        } else if self.level_band_nodata(&[band], level)[0].is_some() {
            MaskKind::Nodata
        } else if let MaskKind::Alpha(a) = kind {
            MaskKind::Alpha(a)
        } else {
            MaskKind::AllValid
        }
    }

    /// A band's mask band at a level. An internal overview without a mask of its own has an
    /// all-valid mask band of its own band's while reporting the per-dataset flags of full
    /// resolution; an external one, a dataset of its own, reports none.
    fn level_mask(&self, kind: MaskKind, band: usize, level: Option<usize>) -> LevelMask {
        match (kind, level) {
            (MaskKind::AllValid, _) => LevelMask::AllValid,
            (MaskKind::Nodata, _) => LevelMask::Nodata,
            (MaskKind::Alpha(a), _) => LevelMask::Alpha(a),
            (MaskKind::PerDataset, None) => LevelMask::Dataset,
            (MaskKind::PerDataset, Some(i)) if self.level_has_own_mask(i) => LevelMask::Dataset,
            (MaskKind::PerDataset, Some(i)) if self.level_keeps_mask_flags(i) => LevelMask::Own(band),
            (MaskKind::PerDataset, Some(_)) => LevelMask::AllValid,
        }
    }

    /// The request `GDALRasterBand::IRasterIO` makes of a read from the band of a level, of
    /// request `base` in GDAL 3.13.3: of the overview it chooses, `chosen` (the
    /// result of [`LazyRaster::overview_of`] for `base`), whose band chooses among its own
    /// overviews in turn (an external `.ovr`'s first level), else of `base`.
    fn auto_request(&mut self, read: &Read, base: Request, chosen: Option<Request>) -> Request {
        let mut request = base;
        let mut next = chosen;
        while let Some(found) = next {
            request = found;
            let levels = self.level_overviews(found.level);
            next = self.overview_of(read, request, &levels);
        }
        request
    }

    /// The request of the overview among `levels` that GDAL 3.13.3's `GDALBandGetBestOverviewLevel2` chooses
    /// for a request `base` of a band when the buffer is smaller than the window on either axis;
    /// `None` when it reads `base`. The level is chosen as GDAL chooses it; a level placed apart from the
    /// scaled full resolution is then read at the ground window mapped through its own transform
    /// ([`placed_overview_request`]), where GDAL 3.13.3's `RasterIO` maps the window by the ratio of sizes.
    fn overview_of(&mut self, read: &Read, base: Request, levels: &[usize]) -> Option<Request> {
        if levels.is_empty() || !base.reduces(read.buf) {
            return None;
        }
        let overviews = self.overviews();
        let threshold = oversampling_threshold(read.resampling);
        // As GDAL 3.13.3 does, inspect metadata only when a candidate could improve the choice.
        let candidates = levels.iter().map(|&i| (i, overviews[i]));
        let level = best_overview_filtered(base.size, candidates, base.window, read.buf, threshold, |i| {
            !self.level_resampling(i).is_some_and(|r| r.to_ascii_uppercase().starts_with("AVERAGE_BIT2"))
        })?;
        let placed = self.placed_level_pixel_map(base.level, level);
        // A placed level the window reaches too far past is declined: `base` is read.
        placed_overview_request(base, level, overviews[level], read.window_sampling, placed)
    }

    /// Reads a part of a read, in the read's buffer type.
    fn read_part(&mut self, read: &Read, kinds: &[MaskKind], part: &Part) -> Result<RasterData> {
        let data = self.read_part_unconverted(read, kinds, part)?;
        Ok(match read.buffer_type {
            Some(buffer) => converted(data, buffer),
            None => data,
        })
    }

    /// Reads a part of a read: kernels write the read's buffer type, copies the source's.
    fn read_part_unconverted(&mut self, read: &Read, kinds: &[MaskKind], part: &Part) -> Result<RasterData> {
        let bands: Vec<usize> = read.bands[part.bands.clone()].to_vec();
        let request = part.request;
        let options = WindowOptions { bands: bands.clone(), overview: request.level };
        match part.how {
            How::Fill => {
                let n = read.buf.0 * read.buf.1;
                let nodata = self.level_band_nodata(&bands, request.level);
                filled_bands_with_native(self.band_data_type(bands[0]), n, &nodata, |k| self.band_integer_nodata(bands[k], request.level))
            }
            How::Copy => {
                let (x, y, w, h) = request.window;
                Ok(self.read_window_with_cancel(Window::new(x, y, w, h), &options, read.cancel.as_ref())?.raster.data)
            }
            How::Nearest => {
                let output_bytes = read
                    .buf
                    .0
                    .checked_mul(read.buf.1)
                    .and_then(|n| n.checked_mul(bands.len()))
                    .and_then(|n| n.checked_mul(self.data_type().size_bytes()));
                let (cols, rows) = nearest_pixels(request.fwindow, read.buf, request.size, output_bytes)?;
                if let Some(data) = self.read_sampled_with_cancel(&cols, &rows, &options, read.cancel.as_ref())? {
                    return Ok(data);
                }
                let block = self.level_block_size(request.level).unwrap_or((request.size.0, SAMPLE_ROWS));
                if let Some(windows) = nearest_prefetch_windows(&cols, &rows, block) {
                    if let Some(c) = read.cancel.as_ref() {
                        c.check()?;
                    }
                    self.prefetch_windows(&windows, &options)?;
                }
                sample_by_blocks(&cols, &rows, block, read.cancel.as_ref(), &mut |w| {
                    Ok(self.read_window_with_cancel(w, &options, read.cancel.as_ref())?.raster.data)
                })
            }
            How::Kernel { dataset } => {
                // Each paletted band averages its colors, as GDAL 3.13.3 does band by band.
                let mut palettes: Vec<Arc<[[u8; 4]]>> = Vec::new();
                if matches!(read.resampling, Resampling::Average | Resampling::Rms) {
                    for &band in &bands {
                        let paletted = self.level_band_has_color_table(band, request.level);
                        palettes.push(if paletted { self.level_band_color_table(band, request.level)? } else { Arc::from([]) });
                    }
                }
                let mut resampled = self.resampled_read(read, request, dataset);
                // Overview levels keep their own sample width (from their `.ovr`), not the base's NBITS.
                let maxima: Option<Vec<Option<f64>>> = if request.level.is_none() {
                    self.dataset().map(|ds| {
                        bands
                            .iter()
                            .map(|&band| {
                                ds.band_sample_bits(band - 1).and_then(|bits| kernel_max(bits, ds.raster.data_type, read.buffer_type))
                            })
                            .collect()
                    })
                } else {
                    None
                };
                if dataset && let Some(maxima) = &maxima {
                    // GDAL 3.13.3's shared dataset kernel uses the final selected band's NBITS.
                    resampled.max = maxima.last().copied().flatten();
                }
                let nodata = self.level_band_nodata(&bands, request.level);
                let integer_nodata: Vec<Option<i128>> =
                    bands.iter().zip(&nodata).map(|(&b, &nd)| exact_nodata(self.band_integer_nodata(b, request.level), nd)).collect();
                if bands.iter().zip(&nodata).zip(&palettes).any(|((&band, &value), palette)| {
                    !palette.is_empty()
                        && value.is_some_and(|value| match self.band_data_type(band) {
                            DataType::U8 => !(0.0..=f64::from(u8::MAX)).contains(&value.trunc()),
                            DataType::U16 => !(0.0..=f64::from(u16::MAX)).contains(&value.trunc()),
                            _ => false,
                        })
                }) {
                    return Err(Error::Unsupported("palette Average/RMS requires nodata representable in the source data type".into()));
                }
                let kinds: Vec<MaskKind> =
                    kinds[part.bands.clone()].iter().zip(&bands).map(|(&k, &b)| self.kind_at(k, b, request.level)).collect();
                let kinds = &kinds;
                let sample_bytes = self.band_data_type(bands[0]).size_bytes();
                let inputs = Inputs { nodata: &nodata, integer_nodata: &integer_nodata, maxima: maxima.as_deref(), palettes: &palettes };
                resample(&resampled, inputs, read.buffer_type, sample_bytes, read.cancel.as_ref(), &mut |w| {
                    let data = self.read_window_for_resampling_with_cancel(w, &options, read.cancel.as_ref())?;
                    let masks = self.weights(w, request.level, &bands, kinds, (&nodata, &integer_nodata), &data)?;
                    Ok((data, masks))
                })
            }
        }
    }

    /// Refuses an output/working set before its first buffer is allocated.
    fn check_resampled_buffer((width, height): (usize, usize), bands: usize, sample_bytes: usize, what: &str) -> Result<()> {
        let bytes = fallible::len(&[sample_bytes.max(1), width, height], what)?;
        fallible::check_usable(Some(bytes), || format!("{what} of {width} x {height} pixels in {bands} band(s) is too large to allocate"))
            .map_err(Error::ResourceLimit)?;
        fallible::reserve(&mut Vec::<u8>::new(), bytes, what)?;
        Ok(())
    }

    /// The geometry of `RasterIOResampled` for a request of pixels.
    fn resampled_read(&self, read: &Read, request: Request, dataset: bool) -> ResampledRead {
        let block_width = self.level_block_size(request.level).map_or(request.size.0, |b| b.0);
        // The clamp of the level read, whose band's `NBITS` GDAL's `RasterIOResampled` takes.
        let max = self.level_sample_bits(request.level).and_then(|bits| kernel_max(bits, self.data_type(), read.buffer_type));
        resampled_read(read, request, dataset, block_width, max)
    }

    /// The weights of some bands' pixels `data` over a window of a level, as their mask bands
    /// there give them: the nodata value (with the exact one of 64-bit integers, looked up once
    /// for the read), 0 for invalid pixels, or alpha values.
    fn weights(
        &mut self,
        window: Window,
        level: Option<usize>,
        bands: &[usize],
        kinds: &[MaskKind],
        (nodata, integer_nodata): (&[Option<f64>], &[Option<i128>]),
        data: &RasterData,
    ) -> Result<Vec<Mask>> {
        let n = window.width * window.height;
        let mut dataset: Option<Option<Vec<u8>>> = None;
        let mut alpha: Option<Vec<u8>> = None;
        let mut out = Vec::with_capacity(bands.len());
        for (k, kind) in kinds.iter().enumerate() {
            out.push(match *kind {
                MaskKind::AllValid => Mask::All,
                MaskKind::Nodata => match nodata[k] {
                    Some(nd) => Mask::Nodata(nd, integer_nodata[k]),
                    None => Mask::All,
                },
                MaskKind::PerDataset => {
                    if dataset.is_none() {
                        dataset = Some(self.read_level_mask(window, level)?);
                    }
                    dataset.clone().flatten().map_or(Mask::All, Mask::Weights)
                }
                MaskKind::Alpha(a) => {
                    if alpha.is_none() {
                        let values = match bands.iter().position(|&b| b == a) {
                            Some(j) => band_of(data, j, n),
                            None => self.read_window(window, &WindowOptions { bands: vec![a], overview: level })?.raster.data,
                        };
                        alpha = Some(alpha_mask(&values));
                    }
                    alpha.clone().map_or(Mask::All, Mask::Weights)
                }
            });
        }
        Ok(out)
    }

    /// The masks of a read's bands (see [`LazyRaster::read_resampled_masks`]); `nodata(k)` gives
    /// the pixels band `k` was read into, as a buffer and the band's position in it.
    fn resampled_masks<'d>(
        &mut self,
        read: &Read,
        kinds: &[MaskKind],
        nodata: impl Fn(usize) -> Option<(&'d RasterData, usize)>,
        n: usize,
        retained: usize,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(kinds.len() * n);
        let mut dataset: Option<Vec<u8>> = None;
        let mut alpha: Option<Vec<u8>> = None;
        for (k, &b) in read.bands.iter().enumerate() {
            match kinds[k] {
                MaskKind::AllValid => out.resize(out.len() + n, 255),
                MaskKind::Nodata => {
                    let level = read.fixed.flatten();
                    let nd = self.level_band_nodata(&[b], level)[0]
                        .ok_or_else(|| Error::InvalidData(format!("band {b} has a nodata mask but no nodata value")))?;
                    let (data, j) = nodata(k).ok_or_else(|| Error::InvalidData("the pixels of a nodata mask were not read".into()))?;
                    out.extend(nodata_mask(data, j, n, nd, || self.band_integer_nodata(b, level)).unwrap_or_else(|| vec![255; n]));
                }
                MaskKind::PerDataset => {
                    if dataset.is_none() {
                        dataset = Some(self.resampled_mask_band(read)?);
                    }
                    out.extend_from_slice(dataset.as_deref().unwrap_or_default());
                }
                MaskKind::Alpha(a) => {
                    if alpha.is_none() {
                        let retained = retained
                            .checked_add(out.capacity())
                            .and_then(|n| n.checked_add(dataset.as_ref().map_or(0, Vec::capacity)))
                            .ok_or_else(|| fallible::out_of_memory(None, "retained resampled mask buffers"))?;
                        alpha = Some(self.resampled_alpha(read, a, retained)?);
                    }
                    out.extend_from_slice(alpha.as_deref().unwrap_or_default());
                }
            }
        }
        Ok(out)
    }

    /// Reads a window of the mask band of band `band` (numbered from 1), at full resolution or of
    /// overview `overview`, as GDAL 3.12's `GetMaskBand()` of the band of that level chooses it
    /// (see [`LazyRaster::read_resampled_masks`]): the dataset's mask, internal or a `.msk`
    /// sidecar, of that level ([`LazyRaster::read_level_mask`]: an overview without a mask of its
    /// own is all valid); else the band's nodata value at that level, 0 where the band holds it
    /// and 255 elsewhere (nothing masked when the band's type cannot hold it); else, for bands 1
    /// to 3 of four or band 1 of two, a Byte or UInt16 last band whose color interpretation is
    /// alpha, as its values (a UInt16 one rescaled to 0-255 as `GDALRescaledAlphaBand` does);
    /// else all valid (255).
    ///
    /// # Errors
    ///
    /// When `band` is not one of the raster's bands, `overview` not one of its overviews or
    /// `window` not within that level, when the mask is too large to allocate, or as
    /// [`LazyRaster::read_window`].
    pub fn read_band_mask(&mut self, band: usize, window: Window, overview: Option<usize>) -> Result<Vec<u8>> {
        let count = self.band_count();
        if band == 0 || band > count {
            return Err(Error::InvalidArgument(format!("no band {band}: the raster has {count} band(s)")));
        }
        let (level_width, level_height) = self.level_size(overview)?;
        window.check(level_width, level_height)?;
        let what = "band mask";
        Self::check_resampled_buffer((window.width, window.height), 1, 1, what)?;
        let n = window.width * window.height;
        let all_valid = || -> Result<Vec<u8>> { Ok(fallible::filled(n, 255u8, what)?) };
        // The dataset's mask is not read below, so a GeoTIFF's samples are read without the dataset
        // read_window builds around them.
        let samples = |source: &mut Self, b: usize| source.read_window_samples(window, &WindowOptions { bands: vec![b], overview });
        if self.has_mask() {
            return match self.read_level_mask(window, overview)? {
                Some(mask) => Ok(mask),
                None => all_valid(),
            };
        }
        // A nodata value the band's type cannot hold is no nodata to GDAL (`IsNoDataInRange`):
        // the alpha band, if any, is then the mask.
        if let Some(nodata) = self.level_band_nodata(&[band], overview)[0]
            && let Some(mask) = nodata_mask(&samples(self, band)?, 0, n, nodata, || self.band_integer_nodata(band, overview))
        {
            return Ok(mask);
        }
        match self.mask_alpha() {
            Some(alpha) if alpha != band => Ok(alpha_mask(&samples(self, alpha)?)),
            _ => all_valid(),
        }
    }

    /// The dataset's mask band read as GDAL reads it into another size: a band of its own, all
    /// valid, from its own overviews chosen as for pixels.
    fn resampled_mask_band(&mut self, read: &Read) -> Result<Vec<u8>> {
        // A forced external level can have its own mask, independent of the base mask band.
        let own_level = read
            .fixed
            .flatten()
            .filter(|&i| read.window_sampling == WindowSampling::Integer && !self.level_keeps_mask_flags(i) && self.level_has_own_mask(i));
        let mask_overviews = self.mask_band_overviews();
        let request = match read.fixed {
            // A level of which nothing is read: no valid pixel.
            Some(level) if read.fixed_is_empty(level.map_or(read.full.size, |i| self.overviews()[i])) => {
                return Ok(vec![0; read.buf.0 * read.buf.1]);
            }
            // A level read alone: its own mask, if any, else (in GDAL, an all-valid mask band)
            // nothing masked.
            Some(Some(i)) if own_level == Some(i) => read.fixed_request(Some(i), self.overviews()[i]),
            Some(Some(i)) => {
                let size = self.overviews()[i];
                match mask_overviews.iter().position(|s| *s == size) {
                    Some(j) => read.fixed_request(Some(j), size),
                    None => return Ok(vec![255; read.buf.0 * read.buf.1]),
                }
            }
            Some(None) => read.fixed_request(None, read.full.size),
            None if mask_overviews.is_empty() || !read.full.reduces(read.buf) => read.full,
            None => {
                let threshold = oversampling_threshold(read.resampling);
                let mut request = read.full;
                let mut next = best_overview(request.size, &mask_overviews, request.window, read.buf, threshold);
                // The data level of a mask level's size, whose placement the mask shares, unless it
                // is a `.msk` sidecar's, a TIFF on a grid of its own, mapped by the ratio of sizes.
                let shares = self.mask_band_shares_placement();
                // `mask` is an index of `mask_overviews`. A mask that shares the data's placement has a
                // level of each data level's size, so it finds one; a `.msk` sidecar's need not, and is
                // mapped by the ratio of sizes, as `shares` says.
                let data_level = |r: &Self, mask: usize| r.overviews().iter().position(|s| *s == mask_overviews[mask]);
                while let Some(j) = next {
                    let level = data_level(self, j).filter(|_| shares);
                    // The level read so far as a data level: its mask index `j` names another list.
                    let from = match request.level {
                        None => Some(None),
                        Some(k) => data_level(self, k).map(Some),
                    };
                    let placed = level.zip(from).and_then(|(i, from)| self.placed_level_pixel_map(from, i));
                    // A placed level the window reaches too far past is declined, as for pixels.
                    let Some(found) = placed_overview_request(request, j, mask_overviews[j], read.window_sampling, placed) else {
                        break;
                    };
                    request = found;
                    if read.window_sampling == WindowSampling::Fractional || !request.reduces(read.buf) {
                        break;
                    }
                    let levels = self.mask_band_nested_overviews(j);
                    next = best_overview_filtered(
                        request.size,
                        levels.into_iter().map(|i| (i, mask_overviews[i])),
                        request.window,
                        read.buf,
                        threshold,
                        |_| true,
                    );
                }
                request
            }
        };
        let (x, y, w, h) = request.window;
        let sampling = read.window_sampling;
        let read_mask = |r: &mut Self, w: Window| match own_level {
            Some(i) => Ok(r.read_level_mask(w, Some(i))?.unwrap_or_else(|| vec![255; w.width * w.height])),
            None => r.read_mask_band(w, request.level, sampling),
        };
        let prefetch = |r: &mut Self, windows: &[Window]| match own_level {
            Some(i) => r.prefetch_own_level_mask_windows(windows, i),
            None => r.prefetch_mask_band_windows(windows, request.level),
        };
        if request.is_copy(read.buf) {
            let window = Window::new(x, y, w, h);
            prefetch(self, &[window])?;
            return read_mask(self, window);
        }
        // The blocks of the level of the mask's size.
        let level = own_level.or_else(|| request.level.and_then(|j| self.overviews().iter().position(|s| *s == mask_overviews[j])));
        let block = self.level_block_size(level).unwrap_or((request.size.0, SAMPLE_ROWS));
        let data = if read.resampling == Resampling::Nearest {
            let (cols, rows) = nearest_pixels(request.fwindow, read.buf, request.size, read.buf.0.checked_mul(read.buf.1))?;
            if let Some(windows) = nearest_prefetch_windows(&cols, &rows, block) {
                prefetch(self, &windows)?;
            }
            sample_by_blocks(&cols, &rows, block, read.cancel.as_ref(), &mut |w| Ok(RasterData::U8(read_mask(self, w)?)))?
        } else {
            // check_resampled restricts Integer sampling to Nearest, the only mode that
            // can select own_level rather than a mask-overview index.
            debug_assert!(own_level.is_none());
            self.prefetch_mask_band_window(Window::new(x, y, w, h), request.level)?;
            let max = self.mask_band_bits().and_then(|bits| nbits_max(u32::from(bits), DataType::U8));
            let resampled = resampled_read(read, request, false, block.0, max);
            resample(&resampled, Inputs::UNMASKED, None, 1, read.cancel.as_ref(), &mut |w| {
                Ok((RasterData::U8(self.read_mask_band(w, request.level, sampling)?), vec![Mask::All]))
            })?
        };
        match data {
            RasterData::U8(v) => Ok(v),
            other => Ok(other.to_f64_vec().into_iter().map(|v| v as u8).collect()),
        }
    }

    /// The alpha band `alpha` read as the mask band GDAL makes of it: a Byte band read as the
    /// other bands are, band by band, all valid; a UInt16 one rescaled to 0–255 as
    /// `GDALRescaledAlphaBand` does. Automatic rescaled-alpha reads use full resolution;
    /// an explicitly selected level uses that level's alpha instead.
    fn resampled_alpha(&mut self, read: &Read, alpha: usize, retained: usize) -> Result<Vec<u8>> {
        let single = Read { bands: vec![alpha], ..read.clone() };
        if self.band_data_type(alpha) == DataType::U8 {
            let kinds = self.mask_kinds(&single.bands);
            return match self.resample_bands(&single, &kinds)? {
                RasterData::U8(v) => Ok(v),
                other => Ok(alpha_mask(&other)),
            };
        }
        let request = self.rescaled_alpha_request(read);
        let options = WindowOptions { bands: vec![alpha], overview: request.level };
        let (x, y, w, h) = request.window;
        let mut output_live = false;
        let mut rescaled = |source: &mut Self, window: Window| -> Result<RasterData> {
            check_alpha_window(window, read.buf, output_live, read.resampling != Resampling::Nearest, retained)?;
            let data = source.read_window(window, &options)?.raster.data;
            let data = RasterData::U8(alpha_mask(&data));
            output_live = true;
            Ok(data)
        };
        let data = if request.is_copy(read.buf) {
            self.prefetch_window(Window::new(x, y, w, h), &options)?;
            rescaled(self, Window::new(x, y, w, h))?
        } else if read.resampling == Resampling::Nearest {
            let output_bytes = read.buf.0.checked_mul(read.buf.1).and_then(|bytes| bytes.checked_add(retained));
            let (cols, rows) = nearest_pixels(request.fwindow, read.buf, request.size, output_bytes)?;
            let block = self.level_block_size(request.level).unwrap_or((request.size.0, SAMPLE_ROWS));
            if let Some(windows) = nearest_prefetch_windows(&cols, &rows, block) {
                self.prefetch_windows(&windows, &options)?;
            }
            sample_by_blocks(&cols, &rows, block, read.cancel.as_ref(), &mut |w| rescaled(self, w))?
        } else {
            self.prefetch_window(Window::new(x, y, w, h), &options)?;
            let block_width = self.level_block_size(request.level).map_or(request.size.0, |b| b.0);
            let resampled = resampled_read(read, request, false, block_width, None);
            resample(&resampled, Inputs::UNMASKED, None, 1, read.cancel.as_ref(), &mut |w| Ok((rescaled(self, w)?, vec![Mask::All])))?
        };
        Ok(alpha_mask(&data))
    }

    /// An integer read of an explicit level uses that level's own rescaled alpha mask.
    fn rescaled_alpha_request(&self, read: &Read) -> Request {
        if read.window_sampling == WindowSampling::Integer
            && let Some(i) = read.fixed.flatten()
        {
            read.fixed_request(Some(i), self.overviews()[i])
        } else {
            read.full
        }
    }
}

/// Known UInt16 alpha conversion phases, using the source window (reference: GDAL 3.13.3).
/// Source samples coexist with their Byte conversion; subsequent windows also retain the
/// resampled Byte output. Once UInt16 samples are dropped, copying/kernel output and the
/// final Byte mask copy have their own peaks. Caller-owned pixels/masks stay live throughout.
fn check_alpha_window(window: Window, output: (usize, usize), output_live: bool, kernel: bool, retained: usize) -> Result<()> {
    let source = window.width.checked_mul(window.height).filter(|&n| n <= isize::MAX as usize / 2);
    let output = output.0.checked_mul(output.1).filter(|&n| n <= isize::MAX as usize);
    let bytes = source.zip(output).and_then(|(source, output)| {
        let conversion = source.checked_mul(3)?.checked_add(if output_live { output } else { 0 })?;
        let scatter = source.checked_add(output.checked_mul(if kernel { 2 } else { 1 })?)?;
        conversion.max(scatter).max(output.checked_mul(2)?).checked_add(retained)
    });
    fallible::check_usable(bytes, || "an alpha mask source/conversion working set is too large to allocate".into())
        .map(|_| ())
        .map_err(Error::ResourceLimit)
}

fn raster_capacity_bytes(data: &RasterData) -> usize {
    let capacity = crate::pixel::with_data!(data, values => values.capacity());
    capacity * data.data_type().size_bytes()
}

/// The geometry of `RasterIOResampled` for a request of a band of blocks `block_width` pixels
/// wide, whose `NBITS`-bit samples are at most `max`.
fn resampled_read(read: &Read, request: Request, dataset: bool, block_width: usize, max: Option<f64>) -> ResampledRead {
    let (x, y, w, h) = request.window;
    ResampledRead {
        method: kernel(read.resampling),
        raster: request.size,
        window: (x as i64, y as i64, w as i64, h as i64),
        fwindow: request.fwindow,
        buf: read.buf,
        block_width,
        dataset,
        max,
        // GDAL 3.13 skips NaN values in masked chunks; GDAL 3.12 sums them as NaN.
        // `TERRIO_GDAL_COMPAT=3.12` selects 3.12, as for the other `RasterIO` kernels.
        nan_aware: crate::ops::warp::KernelVersion::configured() == crate::ops::warp::KernelVersion::Gdal313,
    }
}

/// The most bytes [`ResampledRead::read_rows_into`] holds of each result beside the buffer: an `f64`,
/// and for mode, which picks values of the source, the value picked, of at most 8 bytes.
pub(crate) const KERNEL_RESULT_BYTES: usize = 16;

/// The largest value kernels may write in the type `buffer` (the source's when `None`) from samples
/// of `bits` bits of type `source`: a limit only when the samples are narrower than their type, as
/// GDAL reports `NBITS` only then. Plain Byte samples resampled into UInt16 may pass 255.
fn kernel_max(bits: u16, source: DataType, buffer: Option<DataType>) -> Option<f64> {
    let bits = u32::from(bits);
    nbits_max(bits, source).and_then(|_| nbits_max(bits, buffer.unwrap_or(source)))
}

/// Whether [`resample_held`] has the kernel of a method.
pub(crate) fn has_kernel(m: Resampling) -> bool {
    interpolates(m) || matches!(m, Resampling::Average | Resampling::Rms | Resampling::Mode)
}

/// The read of a window of a raster of `size` pixels held in memory ([`resample_held`]), whose values
/// are at most `max`.
pub(crate) fn held_read(size: (usize, usize), window: &crate::ops::vrt::Window, resampling: Resampling, max: Option<f64>) -> ResampledRead {
    ResampledRead {
        method: kernel(resampling),
        raster: size,
        window: (window.req_off.0 as i64, window.req_off.1 as i64, window.req_size.0 as i64, window.req_size.1 as i64),
        fwindow: (window.dreq_off.0, window.dreq_off.1, window.dreq_size.0, window.dreq_size.1),
        buf: window.out_size,
        block_width: size.0,
        dataset: false,
        max,
        nan_aware: KernelVersion::configured() == KernelVersion::Gdal313,
    }
}

/// Resamples a window of band `band` (from 0) of a raster held in memory, whole or in part, into a
/// buffer of type `buffer`, as `GDALRasterBand::RasterIO` reads a band alone from full resolution.
/// `data` holds the pixels of `region` (`(x, y, width, height)`) of each band of a raster of `size`
/// pixels, enough for the kernel's taps around the window. `retained` is the bytes of the caller's
/// output, held meanwhile.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resample_held(
    data: &RasterData,
    band: usize,
    region: (usize, usize, usize, usize),
    size: (usize, usize),
    window: &crate::ops::vrt::Window,
    resampling: Resampling,
    (nodata, integer_nodata): (Option<f64>, Option<i128>),
    sample_bits: Option<u16>,
    buffer: DataType,
    retained: usize,
) -> Result<RasterData> {
    let read = held_read(size, window, resampling, sample_bits.and_then(|bits| kernel_max(bits, data.data_type(), Some(buffer))));
    let (x, y, w, h) = read.region();
    if x < region.0 || y < region.1 || x + w > region.0 + region.2 || y + h > region.1 + region.3 {
        return Err(Error::InvalidData(format!("a read needs {w} x {h} pixels at {x}, {y}, but holds {region:?}")));
    }
    let n = region.2 * region.3;
    let what = "a resampled read";
    // The kernels' results, and those stored as `buffer`.
    let bytes = fallible::len(&[window.out_size.0, window.out_size.1, KERNEL_RESULT_BYTES + buffer.size_bytes()], what)?;
    // The mask of the pixels held, and what the kernels hold of them.
    let scratch = read
        .scratch_bytes(&(0..window.out_size.1), data.data_type().size_bytes(), 1)
        .saturating_add(if nodata.is_some() { n } else { 0 })
        .saturating_add(retained);
    fallible::check_usable(bytes.checked_add(scratch), || format!("{what} of {:?} pixels is too large to allocate", window.out_size))
        .map_err(Error::ResourceLimit)?;
    let integer_nodata = exact_nodata(integer_nodata, nodata);
    let mask = nodata.map_or(Mask::All, |nd| Mask::Nodata(nd, integer_nodata));
    let inputs = BandResampling { nodata, integer_nodata, palette: &[] };
    let len = window.out_size.0 * window.out_size.1;
    let mut out = RasterData::new_filled(buffer, len, 0.0);
    read.read_rows_into(data, region, band..band + 1, &[mask], inputs, 0..window.out_size.1, &mut out, (0, len), None)?;
    Ok(out)
}

/// Whether a method is one of the interpolating kernels, which `GDALDataset::IRasterIO`
/// resamples bands together with and paletted bands are not resampled with.
fn interpolates(m: Resampling) -> bool {
    matches!(m, Resampling::Bilinear | Resampling::Cubic | Resampling::CubicSpline | Resampling::Lanczos)
}

/// The kernel of `RasterIOResampled` for a method other than nearest neighbour.
fn kernel(m: Resampling) -> Method {
    match m {
        Resampling::Bilinear => Method::Bilinear,
        Resampling::Cubic => Method::Cubic,
        Resampling::CubicSpline => Method::CubicSpline,
        Resampling::Lanczos => Method::Lanczos,
        Resampling::Rms => Method::Rms,
        Resampling::Mode => Method::Mode,
        _ => Method::Average,
    }
}

/// The threshold above which `RasterIO` does not read an overview less reduced than the request:
/// `GDAL_OVERVIEW_OVERSAMPLING_THRESHOLD`, else 1.2 for nearest neighbour and 1.0 otherwise.
fn oversampling_threshold(m: Resampling) -> f64 {
    match crate::config::get("GDAL_OVERVIEW_OVERSAMPLING_THRESHOLD") {
        Some(v) => crate::ops::dem::atof(&v),
        None if m == Resampling::Nearest => 1.2,
        None => 1.0,
    }
}

/// The overview `RasterIO` reads a request of an integer `window` into `buf` from
/// (`GDALBandGetBestOverviewLevel2`, `GDALBandGetBestOverviewLevel`): the desired reduction is
/// that of the least reduced axis (the columns' for a buffer of one row), and full resolution
/// (a reduction of 1) then each overview (by its least reduced axis) is a candidate when below
/// that times `threshold` plus 0.1 and more reduced than the best so far, the search stopping at
/// one within 0.1 of it. `None` for full resolution.
pub(crate) fn best_overview(
    (w, h): (usize, usize),
    overviews: &[(usize, usize)],
    window: (usize, usize, usize, usize),
    (bw, bh): (usize, usize),
    threshold: f64,
) -> Option<usize> {
    best_overview_filtered((w, h), overviews.iter().copied().enumerate(), window, (bw, bh), threshold, |_| true)
}

/// The same size rule as `best_overview`, with eligibility checked only for improving candidates.
/// Each candidate carries its level index.
fn best_overview_filtered(
    (w, h): (usize, usize),
    overviews: impl Iterator<Item = (usize, (usize, usize))>,
    window: (usize, usize, usize, usize),
    (bw, bh): (usize, usize),
    threshold: f64,
    mut eligible: impl FnMut(usize) -> bool,
) -> Option<usize> {
    const EPSILON: f64 = 0.1;
    let (xr, yr) = (window.2 as f64 / bw as f64, window.3 as f64 / bh as f64);
    let desired = if xr < yr || bh == 1 { xr } else { yr };
    let mut best = None;
    let mut best_ratio = 0.0;
    let candidates = std::iter::once((None, 1.0)).chain(
        overviews
            .filter(|(_, (ow, oh))| *ow <= w && *oh <= h)
            .map(|(i, (ow, oh))| (Some(i), (w as f64 / ow as f64).min(h as f64 / oh as f64))),
    );
    for (level, ratio) in candidates {
        if ratio >= desired * threshold + EPSILON || ratio <= best_ratio {
            continue;
        }
        if let Some(index) = level
            && !eligible(index)
        {
            continue;
        }
        best = level;
        best_ratio = ratio;
        if (desired - ratio).abs() < EPSILON {
            break;
        }
    }
    best
}

/// The request `GDALBandGetBestOverviewLevel2` makes of overview `level` of size `(ow, oh)` for a
/// request `base` of another level: the integer window rounded to it and clamped, the
/// floating-point window scaled (GDAL 3.13.3), or with integer sampling, the rounded integer window.
fn overview_request(base: Request, level: usize, (ow, oh): (usize, usize), window_sampling: WindowSampling) -> Request {
    let (w, h) = base.size;
    let (xf, yf) = (w as f64 / ow as f64, h as f64 / oh as f64);
    let (x, y, xs, ys) = base.window;
    let ox = ((x as f64 / xf + 0.5) as usize).min(ow - 1);
    let oy = ((y as f64 / yf + 0.5) as usize).min(oh - 1);
    let oxs = ((xs as f64 / xf + 0.5) as usize).max(1).min(ow - ox);
    let oys = ((ys as f64 / yf + 0.5) as usize).max(1).min(oh - oy);
    let fwindow = match window_sampling {
        WindowSampling::Fractional => {
            let (fx, fy, fxs, fys) = base.fwindow;
            (fx / xf, fy / yf, fxs / xf, fys / yf)
        }
        WindowSampling::Integer => (ox as f64, oy as f64, oxs as f64, oys as f64),
    };
    Request { level: Some(level), size: (ow, oh), window: (ox, oy, oxs, oys), fwindow }
}

/// [`overview_request`], or, of a level placed apart from the scaled full resolution
/// (`placed`, from [`LazyRaster::placed_level_pixel_map`]), the request of the same ground
/// window on the level's own grid (unlike GDAL 3.13.3's `RasterIO`, which maps the window to any
/// level by the ratio of sizes, and so reads a placed level off by its offset): the floating-point window mapped through it (it may start
/// before the level's first pixel or end past its last by up to a level pixel, the level's
/// offset, where the samples are taken from the level's edge pixels), and the integer window
/// rounded from it, as `overview_request` rounds it, clamped to the level. `None`, the level
/// declined, when the window reaches further past the level than a level pixel (the kernels
/// read no farther than that past the window the level is read in), and when the level's pixels
/// run the other way from the level they are mapped from (a scale `ax` or `ay` not positive).
fn placed_overview_request(
    base: Request,
    level: usize,
    (ow, oh): (usize, usize),
    window_sampling: WindowSampling,
    placed: Option<[f64; 4]>,
) -> Option<Request> {
    let Some([ax, bx, ay, by]) = placed else { return Some(overview_request(base, level, (ow, oh), window_sampling)) };
    if ax <= 0.0 || ay <= 0.0 {
        return None;
    }
    let within = |off: f64, len: f64, a: f64, b: f64, n: usize| {
        let (start, end) = (a * off + b, a * (off + len) + b);
        start.min(end) >= -1.0 && start.max(end) <= n as f64 + 1.0
    };
    let (wx, wy, wxs, wys) = match window_sampling {
        WindowSampling::Fractional => base.fwindow,
        WindowSampling::Integer => {
            let (x, y, xs, ys) = base.window;
            (x as f64, y as f64, xs as f64, ys as f64)
        }
    };
    if !within(wx, wxs, ax, bx, ow) || !within(wy, wys, ay, by, oh) {
        return None;
    }
    let axis = |off: f64, len: f64, a: f64, b: f64, n: usize| {
        let (off, len) = (a * off + b, a * len);
        let start = ((off + 0.5).max(0.0) as usize).min(n - 1);
        let size = ((len + 0.5) as usize).max(1).min(n - start);
        (off, len, start, size)
    };
    let (x, y, xs, ys) = base.window;
    let (_, _, ox, oxs) = axis(x as f64, xs as f64, ax, bx, ow);
    let (_, _, oy, oys) = axis(y as f64, ys as f64, ay, by, oh);
    let fwindow = match window_sampling {
        WindowSampling::Fractional => {
            let (fx, fy, fxs, fys) = base.fwindow;
            let (fx, fxs, _, _) = axis(fx, fxs, ax, bx, ow);
            let (fy, fys, _, _) = axis(fy, fys, ay, by, oh);
            (fx, fy, fxs, fys)
        }
        WindowSampling::Integer => (ox as f64, oy as f64, oxs as f64, oys as f64),
    };
    Some(Request { level: Some(level), size: (ow, oh), window: (ox, oy, oxs, oys), fwindow })
}

/// The level `gdal_translate -ovr` reads alone, `Some(None)` for full resolution; `None` when
/// `RasterIO` chooses (`AUTO`, and `AUTO-n` past full resolution). `AUTO-n` is `n` levels finer
/// than the first overview no wider than the output (`buf_width`), or the last.
pub(crate) fn fixed_level(selection: OverviewSelection, overviews: &[(usize, usize)], buf_width: usize) -> Option<Option<usize>> {
    let n = overviews.len();
    match selection {
        // GDAL parses AUTO-0 as AUTO, including its automatic per-read overview selection.
        OverviewSelection::Auto | OverviewSelection::AutoOffset(0) => None,
        OverviewSelection::None => Some(None),
        OverviewSelection::Level(i) if i < n => Some(Some(i)),
        OverviewSelection::Level(i) if n > 0 => {
            crate::warnings::warn(format!("cannot get overview level {i}; defaulting to level {}", n - 1));
            Some(Some(n - 1))
        }
        OverviewSelection::Level(i) => {
            crate::warnings::warn(format!("cannot get overview level {i}; defaulting to full resolution"));
            None
        }
        OverviewSelection::AutoOffset(_) if n == 0 => None,
        OverviewSelection::AutoOffset(offset) => {
            let first = (0..n - 1).find(|&i| overviews[i].0 <= buf_width).unwrap_or(n - 1);
            first.checked_sub(offset).map(Some)
        }
    }
}

/// The request of a level read alone (`gdal_translate -ovr`): the window scaled to the level, as
/// `gdal_translate`'s VRT source requests it of that level (`VRTSimpleSource::GetSrcDstWindow`):
/// offsets truncated, or rounded up within 0.001 of the next pixel, sizes rounded (at least 1)
/// and clamped to the level, and the floating-point window's values within 0.001 of a whole
/// pixel rounded to it (`RoundIfCloseToInt`).
fn fixed_request(full: Request, level: Option<usize>, (lw, lh): (usize, usize)) -> Request {
    let (w, h) = full.size;
    let (xf, yf) = (w as f64 / lw as f64, h as f64 / lh as f64);
    let (fx, fy, fxs, fys) = full.fwindow;
    let axis = |off: f64, len: f64, n: usize| {
        let (mut off, mut len) = (off, len);
        let mut start = off as usize;
        if off - start as f64 > 1.0 - 1e-3 {
            start += 1;
            off = start as f64;
        }
        let mut size = ((len + 0.5).floor() as usize).max(1);
        if start + size > n {
            size = n.saturating_sub(start).max(1);
        }
        if off + len > n as f64 {
            len = n as f64 - off;
        }
        (start, size, round_if_close(off), round_if_close(len))
    };
    let (x, xs, fx, fxs) = axis(fx / xf, fxs / xf, lw);
    let (y, ys, fy, fys) = axis(fy / yf, fys / yf, lh);
    Request { level, size: (lw, lh), window: (x.min(lw - 1), y.min(lh - 1), xs, ys), fwindow: (fx, fy, fxs, fys) }
}

/// Whether a level read alone has nothing to read: its window, scaled to the level of size
/// `(lw, lh)`, starts at the level's last column or row once rounded up (within 0.001 of the next
/// pixel), where `VRTSimpleSource::GetSrcDstWindow` reads nothing.
fn fixed_is_empty(full: Request, (lw, lh): (usize, usize)) -> bool {
    let (w, h) = full.size;
    let (fx, fy, _, _) = full.fwindow;
    let start = |off: f64| {
        let start = off as usize;
        if off - start as f64 > 1.0 - 1e-3 { start + 1 } else { start }
    };
    // Scaled as `fixed_request` scales it.
    start(fx / (w as f64 / lw as f64)) >= lw || start(fy / (h as f64 / lh as f64)) >= lh
}

/// The columns and rows GDAL's `RasterIO` samples by nearest neighbour (`GDALRasterBand::
/// IRasterIO`): the buffer's pixel centers in the floating-point window, plus 1e-10, clamped to
/// the level, columns stepped by repeated addition as GDAL steps them.
fn nearest_pixels(
    (fx, fy, fxs, fys): (f64, f64, f64, f64),
    (bw, bh): (usize, usize),
    (lw, lh): (usize, usize),
    output_bytes: Option<usize>,
) -> Result<(Vec<usize>, Vec<usize>)> {
    let coordinates = bw.checked_add(bh).and_then(|n| n.checked_mul(std::mem::size_of::<usize>()));
    let peak = coordinates.and_then(|coordinates| output_bytes.and_then(|output| coordinates.checked_add(output)));
    fallible::check_usable(peak, || "nearest-neighbour coordinates and output are too large to allocate".into())
        .map_err(Error::ResourceLimit)?;
    const EPS: f64 = 1e-10;
    let clamp = |v: f64, n: usize| v.max(0.0).min((n - 1) as f64) as usize;
    let (x_inc, y_inc) = (fxs / bw as f64, fys / bh as f64);
    let mut cols = Vec::new();
    fallible::reserve(&mut cols, bw, "nearest-neighbour columns")?;
    let mut x = 0.5 * x_inc + fx + EPS;
    for _ in 0..bw {
        cols.push(clamp(x, lw));
        x += x_inc;
    }
    let mut rows = Vec::new();
    fallible::reserve(&mut rows, bh, "nearest-neighbour rows")?;
    rows.extend((0..bh).map(|r| clamp((r as f64 + 0.5) * y_inc + fy + EPS, lh)));
    Ok((cols, rows))
}

/// Actual decoder windows and their output row/column spans, shared by prefetch and sampling.
fn sampled_windows<'a>(
    cols: &'a [usize],
    rows: &'a [usize],
    (block_w, block_h): (usize, usize),
) -> impl Iterator<Item = (Window, Range<usize>, Range<usize>)> + 'a {
    let (block_w, block_h) = (block_w.max(1), block_h.max(1));
    let mut spans: Vec<Range<usize>> = Vec::new();
    for (c, &col) in cols.iter().enumerate() {
        match spans.last_mut() {
            Some(span) if col / block_w <= cols[c - 1] / block_w + 1 => span.end = c + 1,
            _ => spans.push(c..c + 1),
        }
    }
    let (mut r0, mut r1, mut at) = (0, 0, 0);
    std::iter::from_fn(move || {
        if r0 >= rows.len() {
            return None;
        }
        if at == 0 {
            r1 = r0 + 1;
            while r1 < rows.len() && rows[r1] / block_h == rows[r0] / block_h {
                r1 += 1;
            }
        }
        let span = spans.get(at)?.clone();
        let window = Window::new(cols[span.start], rows[r0], cols[span.end - 1] - cols[span.start] + 1, rows[r1 - 1] - rows[r0] + 1);
        let result = (window, span, r0..r1);
        at += 1;
        if at == spans.len() {
            at = 0;
            r0 = r1;
        }
        Some(result)
    })
}

fn nearest_prefetch_windows(cols: &[usize], rows: &[usize], block: (usize, usize)) -> Option<Vec<Window>> {
    let windows: Vec<_> = sampled_windows(cols, rows, block).take(MAX_PREFETCH_CHUNKS + 1).map(|part| part.0).collect();
    (windows.len() <= MAX_PREFETCH_CHUNKS).then_some(windows)
}

/// Samples only the blocks holding the selected pixels, in the same windows as prefetch.
fn sample_by_blocks(
    cols: &[usize],
    rows: &[usize],
    block: (usize, usize),
    cancel: Option<&Cancellation>,
    read: &mut dyn FnMut(Window) -> Result<RasterData>,
) -> Result<RasterData> {
    let (bw, bh) = (cols.len(), rows.len());
    let mut out: Option<RasterData> = None;
    for (window, col_span, row_span) in sampled_windows(cols, rows, block) {
        if let Some(c) = cancel {
            c.check()?;
        }
        let part = read(window)?;
        let n = window.width * window.height;
        let bands = part.len() / n.max(1);
        let out = out.get_or_insert_with(|| RasterData::new_filled(part.data_type(), bands * bw * bh, 0.0));
        pick(out, &part, (bw, bh), window, (col_span, row_span), cols, rows)?;
    }
    out.ok_or_else(|| Error::InvalidArgument("nothing to sample".into()))
}

/// The pixels of some bands over a window, band after band, and each band's weights there (see
/// [`ResampledRead::read_rows_cancellable`]).
type Weighted = (RasterData, Vec<Mask>);

/// What the kernels of a read take for each band, beside its pixels.
#[derive(Clone, Copy)]
struct Inputs<'a> {
    nodata: &'a [Option<f64>],
    integer_nodata: &'a [Option<i128>],
    maxima: Option<&'a [Option<f64>]>,
    palettes: &'a [Arc<[[u8; 4]]>],
}

impl Inputs<'_> {
    /// One band without a nodata value, a sample maximum or a palette.
    const UNMASKED: Self = Self { nodata: &[None], integer_nodata: &[None], maxima: None, palettes: &[] };
}

/// Resamples with `resampled`, reading the source through `read` a strip of rows of blocks at a
/// time: `(bands, rows, cols)`. Bands read band by band take their own nodata value from
/// `nodata` and their palette from `palettes` (empty when not paletted); materialized sources
/// also supply each band's declared sample maximum.
/// The kernels write the type `buffer`, the source's when `None`.
fn resample(
    resampled: &ResampledRead,
    Inputs { nodata, integer_nodata, maxima, palettes }: Inputs<'_>,
    buffer: Option<DataType>,
    sample_bytes: usize,
    cancel: Option<&Cancellation>,
    read: &mut dyn FnMut(Window) -> Result<Weighted>,
) -> Result<RasterData> {
    let bands = nodata.len();
    let (x, _, w, _) = resampled.region();
    let (bw, bh) = resampled.buf;
    let blocks = resampled.row_blocks();
    let mut out: Option<RasterData> = None;
    let mut i = 0;
    while i < blocks.len() {
        if let Some(c) = cancel {
            c.check()?;
        }
        // Rows of blocks reading a strip of the source of at most STRIP_BYTES, at least one.
        let (y, mut end) = (blocks[i].1.0, blocks[i].1.0 + blocks[i].1.1);
        let mut j = i + 1;
        while j < blocks.len() {
            let next = end.max(blocks[j].1.0 + blocks[j].1.1);
            if (next - y) * w * bands * sample_bytes > STRIP_BYTES {
                break;
            }
            end = next;
            j += 1;
        }
        let rows = blocks[i].0.start..blocks[j - 1].0.end;
        let window = Window::new(x, y, w, end - y);
        let region = (x, y, w, end - y);
        if let Some(t) = buffer {
            // The output; for the strip, a band's results before they are stored and, as a margin, its rows
            // of the output, which are written in place; the source strip with a mask for each band; and
            // what the kernels hold.
            let what = "a resampled read";
            let output = fallible::len(&[bands, bw, bh, t.size_bytes()], what)?;
            let strip = fallible::len(&[bw, rows.len(), KERNEL_RESULT_BYTES + bands * t.size_bytes()], what)?;
            let source = fallible::len(&[w, end - y, bands, sample_bytes + 1], what)?.saturating_add(resampled.scratch_bytes(
                &rows,
                sample_bytes,
                bands,
            ));
            fallible::check_usable(output.checked_add(strip).and_then(|b| b.checked_add(source)), || {
                format!("{what} of {bw} x {bh} pixels in {bands} band(s) is too large to allocate")
            })
            .map_err(Error::ResourceLimit)?;
        }
        let (src, masks) = read(window)?;
        if let Some(c) = cancel {
            c.check()?;
        }
        // The blocks go to their rows of the output, band after band.
        let out = out.get_or_insert_with(|| RasterData::new_filled(buffer.unwrap_or(src.data_type()), bands * bw * bh, 0.0));
        let first = rows.start * bw;
        if resampled.dataset && buffer.is_none_or(|t| t == src.data_type()) {
            let place = (first, bw * bh);
            resampled.read_rows_into(&src, region, 0..bands, &masks, BandResampling::default(), rows, out, place, cancel)?;
        } else {
            for b in 0..bands {
                if let Some(c) = cancel {
                    c.check()?;
                }
                let mut request = resampled.clone();
                if let Some(maxima) = maxima.filter(|_| !resampled.dataset) {
                    request.max = maxima[b];
                }
                let palette = palettes.get(b).map_or(&[][..], |colors| &colors[..]);
                let band = BandResampling { nodata: nodata[b], integer_nodata: integer_nodata[b], palette };
                let place = (b * bw * bh + first, bw * bh);
                request.read_rows_into(&src, region, b..b + 1, &masks[b..b + 1], band, rows.clone(), out, place, cancel)?;
            }
        }
        i = j;
    }
    out.ok_or_else(|| Error::InvalidArgument("nothing to resample".into()))
}

/// Fill selected bands directly in the output type, preserving the empty-window nodata
/// policy without a full Float64 temporary. Casts match RasterData::from_f64_vec; see
/// `filled_bands_with_native` for exact Int64/UInt64 sentinels.
/// Reference: GDAL 3.13.3 RasterIO empty-window nodata fills.
pub(crate) fn filled_bands(data_type: DataType, n: usize, nodata: &[Option<f64>]) -> Result<RasterData> {
    filled_bands_with_native(data_type, n, nodata, |_| None)
}

/// Fills each band with its exact native sentinel when one is available.
/// `native(k)` is used only where [`exact_nodata`] finds it refines `nodata[k]`; a native value
/// the type cannot hold falls back to the float cast, as `filled_bands` does.
fn filled_bands_with_native(
    data_type: DataType,
    n: usize,
    nodata: &[Option<f64>],
    mut native: impl FnMut(usize) -> Option<i128>,
) -> Result<RasterData> {
    let what = "an empty resampled window";
    let len = fallible::len(&[n, nodata.len()], what)?;
    macro_rules! fill {
        ($variant:ident, $sample:ty, exact) => {
            fill!($variant, $sample, |k, nd: Option<f64>| {
                exact_nodata(native(k), nd).and_then(|v| <$sample>::try_from(v).ok()).unwrap_or(nd.unwrap_or(0.0) as $sample)
            })
        };
        ($variant:ident, $sample:ty) => {
            fill!($variant, $sample, |_, nd: Option<f64>| nd.unwrap_or(0.0) as $sample)
        };
        ($variant:ident, $sample:ty, $value:expr) => {{
            let mut values = Vec::new();
            fallible::reserve(&mut values, len, what)?;
            for (k, &nd) in nodata.iter().enumerate() {
                let value = ($value)(k, nd);
                values.extend(std::iter::repeat_n(value, n));
            }
            Ok(RasterData::$variant(values))
        }};
    }
    match data_type {
        DataType::U8 => fill!(U8, u8),
        DataType::I8 => fill!(I8, i8),
        DataType::U16 => fill!(U16, u16),
        DataType::I16 => fill!(I16, i16),
        DataType::U32 => fill!(U32, u32),
        DataType::I32 => fill!(I32, i32),
        DataType::U64 => fill!(U64, u64, exact),
        DataType::I64 => fill!(I64, i64, exact),
        DataType::F32 => fill!(F32, f32),
        DataType::F64 => fill!(F64, f64),
    }
}

/// Runs `$body` with `$a` and `$b` the values of two buffers of one type.
macro_rules! with_pair {
    ($a:expr, $b:expr, $x:ident, $y:ident => $body:expr) => {
        match ($a, $b) {
            (RasterData::U8($x), RasterData::U8($y)) => $body,
            (RasterData::I8($x), RasterData::I8($y)) => $body,
            (RasterData::U16($x), RasterData::U16($y)) => $body,
            (RasterData::I16($x), RasterData::I16($y)) => $body,
            (RasterData::U32($x), RasterData::U32($y)) => $body,
            (RasterData::I32($x), RasterData::I32($y)) => $body,
            (RasterData::U64($x), RasterData::U64($y)) => $body,
            (RasterData::I64($x), RasterData::I64($y)) => $body,
            (RasterData::F32($x), RasterData::F32($y)) => $body,
            (RasterData::F64($x), RasterData::F64($y)) => $body,
            _ => unreachable!("buffers of one type"),
        }
    };
}

/// Copies `len` values of `src` from `from` into `dst` at `at`; `src` in `dst`'s type.
pub(crate) fn copy_into(dst: &mut RasterData, at: usize, src: &RasterData, from: usize, len: usize) {
    let converted;
    let src = if src.data_type() == dst.data_type() {
        src
    } else {
        converted = RasterData::from_f64_vec(dst.data_type(), src.to_f64_vec());
        &converted
    };
    with_pair!(dst, src, d, s => d[at..at + len].copy_from_slice(&s[from..from + len]));
}

/// Places all of `src` into `dst` at `at`.
fn place(dst: &mut RasterData, src: &RasterData, at: usize) {
    copy_into(dst, at, src, 0, src.len());
}

/// Picks the samples of the output columns `span` and rows `out_rows` from `part`, a read
/// `window` of every band, into `out` (`(bands, rows, cols)` of size `(bw, bh)`).
fn pick(
    out: &mut RasterData,
    part: &RasterData,
    (bw, bh): (usize, usize),
    window: Window,
    (span, out_rows): (Range<usize>, Range<usize>),
    cols: &[usize],
    rows: &[usize],
) -> Result<()> {
    let n = window.width * window.height;
    let bands = part.len() / n.max(1);
    let converted;
    let part = if part.data_type() == out.data_type() {
        part
    } else {
        converted = RasterData::from_f64_vec(out.data_type(), part.to_f64_vec());
        &converted
    };
    with_pair!(out, part, o, p => {
        for b in 0..bands {
            for r in out_rows.clone() {
                let src_row = &p[b * n + (rows[r] - window.y) * window.width..][..window.width];
                let dst_row = &mut o[b * bw * bh + r * bw..][..bw];
                for c in span.clone() {
                    dst_row[c] = src_row[cols[c] - window.x];
                }
            }
        }
    });
    Ok(())
}

/// Band `band` of a buffer of bands of `n` values each.
fn band_of(data: &RasterData, band: usize, n: usize) -> RasterData {
    crate::pixel::map_data!(data, v => v[band * n..(band + 1) * n].to_vec())
}

/// Buffers one after the other.
fn concat(parts: Vec<RasterData>) -> RasterData {
    let Some(first) = parts.first() else { return RasterData::U8(Vec::new()) };
    // Allocated once, each part copied in at its offset.
    let mut out = RasterData::new_filled(first.data_type(), parts.iter().map(RasterData::len).sum(), 0.0);
    let mut at = 0;
    for part in &parts {
        place(&mut out, part, at);
        at += part.len();
    }
    out
}

/// The mask GDAL's `GDALNoDataMaskBand` gives band `band` (of `n` values) of a buffer: 0 where
/// the value is the nodata value, else 255; `None` when the nodata value is not one of the
/// type's values (the band is then all valid). Only 64-bit integer buffers can use `native`.
fn nodata_mask(data: &RasterData, band: usize, n: usize, nodata: f64, native: impl FnOnce() -> Option<i128>) -> Option<Vec<u8>> {
    fn mask<T: Sample>(v: &[T], nd: f64) -> Option<Vec<u8>> {
        T::nodata_in_range(nd).then(|| v.iter().map(move |x| if x.is_nodata(nd) { 0 } else { 255 }).collect())
    }
    fn int64_mask<T: Sample + TryFrom<i128>>(v: &[T], nd: f64, native: Option<i128>) -> Option<Vec<u8>> {
        // A native value the type cannot hold is out of range, as `nodata_in_range` finds of
        // the float value it equals: no pixel is nodata.
        if let Some(native) = exact_nodata(native, Some(nd)) {
            let native = T::try_from(native).ok()?;
            Some(v.iter().map(move |&x| if x == native { 0 } else { 255 }).collect())
        } else {
            mask(v, nd)
        }
    }
    let span = band * n..(band + 1) * n;
    match data {
        RasterData::I64(v) => int64_mask(&v[span], nodata, native()),
        RasterData::U64(v) => int64_mask(&v[span], nodata, native()),
        _ => crate::pixel::with_data!(data, v => mask(&v[span], nodata)),
    }
}

/// An alpha band's values as the mask band GDAL makes of it: a Byte band's as they are, a UInt16
/// one's rescaled as `GDALRescaledAlphaBand` rescales them (1 to 256 give 1, the others times
/// 255 / 65535).
fn alpha_mask(values: &RasterData) -> Vec<u8> {
    match values {
        RasterData::U8(v) => v.clone(),
        RasterData::U16(v) => v.iter().map(|&a| if a > 0 && a < 257 { 1 } else { (u32::from(a) * 255 / 65535) as u8 }).collect(),
        other => other.to_f64_vec().into_iter().map(|a| a.clamp(0.0, 255.0) as u8).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::Gcp;
    use crate::pixel::Pixel;

    /// A raster in memory of `bands` bands of `cols` x `rows` pixels holding `data`.
    fn raster(data: RasterData, cols: usize, rows: usize, bands: usize, nodata: Option<f64>) -> LazyRaster {
        let cfg = crate::raster::RasterConfig {
            cols,
            rows,
            bands,
            data_type: data.data_type(),
            nodata: nodata.unwrap_or(-9999.0),
            ..Default::default()
        };
        let mut ds = RasterDataset::new(crate::pixel::raster_from_data(cfg, data).unwrap(), nodata.is_some());
        ds.set_geo_transform([1000.0, 10.0, 0.0, 2000.0, 0.0, -10.0]);
        ds.gcps = vec![Gcp { pixel: 4.0, line: 6.0, x: 1.0, y: 2.0, ..Default::default() }];
        LazyRaster::from(ds)
    }

    /// A window may start before the raster by less than an output pixel, as GDAL's virtual
    /// datasets give one to a source whose edge falls within an output pixel: its pixels are
    /// sampled where GDAL samples them, the first ones clamped to the raster.
    #[test]
    fn windows_start_before_the_raster_by_less_than_an_output_pixel() {
        let mut source = raster(RasterData::U8((0..100).map(|i| (i % 10) as u8).collect()), 10, 10, 1, None);
        let read = |source: &mut LazyRaster, x: f64| {
            source.read_resampled(&ResampledReadOptions { window: Some((x, 0.0, 10.5, 10.0)), size: (5, 5), ..Default::default() })
        };
        // Columns sampled at (i + 0.5) * 2.1 - 0.5: 0.55, 2.65, 4.75, 6.85, 8.95.
        let ds = read(&mut source, -0.5).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec()[..5], [0.0, 2.0, 4.0, 6.0, 8.0]);
        // More than an output pixel (2.1 source pixels) before it: refused.
        assert!(read(&mut source, -2.2).is_err());
    }

    /// GDAL 3.13.3 preserves in-memory NBITS through an AUTO RasterIO copy.
    #[test]
    fn auto_memory_reads_retain_packed_metadata() {
        let source = raster(RasterData::U8(vec![7; 16]), 4, 4, 1, None);
        let mut ds = source.dataset().unwrap().clone();
        ds.set_sample_bits(4);
        let mut source = LazyRaster::from(ds);
        let result = source.read_resampled(&ResampledReadOptions { size: (2, 2), ..Default::default() }).unwrap();
        let options = crate::RasterWriteOptions::default().inherited_from(&result, Some(crate::formats::RasterDriver::GTiff));
        assert!(options.creation_options.iter().any(|(key, value)| key == "NBITS" && value == "4"));
        assert_eq!(result.raster.data.to_f64_vec(), vec![7.0; 4]);
    }

    /// GDAL 3.13.3 uses the final selected band's NBITS for a shared dataset kernel.
    #[test]
    fn memory_resampling_uses_selected_band_sample_domains() {
        let mut values = [0, 0, 0, 15, 15, 0, 0, 0].repeat(4);
        values.extend([0, 0, 0, 127, 127, 0, 0, 0].repeat(4));
        let source = raster(RasterData::U8(values), 8, 4, 2, None);
        let mut ds = source.dataset().unwrap().clone();
        ds.metadata_domains = vec![
            (Some(0), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "4".into())]),
            (Some(1), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "7".into())]),
        ];
        let mut source = LazyRaster::from(ds);
        for (bands, together, expected) in [
            (vec![1], true, vec![15.]),
            (vec![2], true, vec![127.]),
            (vec![1, 2], true, vec![17., 127.]),
            (vec![2, 1], true, vec![15., 15.]),
            (vec![2, 1], false, vec![127., 15.]),
        ] {
            let options = ResampledReadOptions { bands, size: (32, 4), resampling: Resampling::Cubic, ..Default::default() };
            let result = if together { source.read_resampled(&options) } else { source.read_resampled_by_band(&options) }.unwrap();
            let maxima: Vec<_> = result
                .raster
                .data
                .to_f64_vec()
                .chunks(128)
                .map(|values| values.iter().copied().fold(f64::NEG_INFINITY, f64::max))
                .collect();
            assert_eq!(maxima, expected);
        }
    }

    /// The levels GDAL 3.13.2 reads from (found by reading rasters whose levels hold markers):
    /// full resolution is a candidate, and the search stops within 0.1 of the desired reduction.
    #[test]
    fn overview_choices_are_gdals() {
        let ovr = [(500, 400), (250, 200), (125, 100), (63, 50)];
        let full = (0, 0, 1000, 800);
        // A desired reduction of 3.88: overview 1 (4) is too reduced for interpolating kernels
        // (below 3.88 + 0.1), not for nearest neighbour (1.2 x 3.88 + 0.1), and not within 0.1.
        assert_eq!(best_overview((1000, 800), &ovr, full, (257, 206), 1.0), Some(0));
        assert_eq!(best_overview((1000, 800), &ovr, full, (257, 206), 1.2), Some(1));
        // 1.89: overview 0 (2) is past 1.89 + 0.1, full resolution is read.
        assert_eq!(best_overview((1000, 800), &ovr, full, (530, 424), 1.0), None);
        // The least reduced axis: 1000 / 400 = 2.5 against 800 / 100 = 8 (overview 1 is past
        // 1.2 x 2.5 + 0.1).
        assert_eq!(best_overview((1000, 800), &ovr, full, (400, 100), 1.2), Some(0));
        // A buffer of one row: the columns' reduction, overviews no more reduced than the row.
        assert_eq!(best_overview((1001, 1), &[(501, 1), (251, 1)], (584, 0, 156, 1), (134, 1), 1.2), None);
        // GDAL_OVERVIEW_OVERSAMPLING_THRESHOLD=2 on 997 x 613: full resolution within 0.1 of
        // 1.0994; overview 0 (1.9967) within 0.1 of 2.0962; overview 1 (2.99) below 1.89 x 2 + 0.1.
        let ovr = [(499, 307), (333, 205), (143, 88), (63, 39)];
        let window = (223, 16, 763, 556);
        assert_eq!(best_overview((997, 613), &ovr, window, (694, 235), 2.0), None);
        assert_eq!(best_overview((997, 613), &ovr, window, (364, 235), 2.0), Some(0));
        assert_eq!(best_overview((997, 613), &ovr, window, (403, 235), 2.0), Some(1));
    }

    #[test]
    fn overview_metadata_only_reads_improving_candidates() {
        let sizes = [(500, 400), (250, 200), (125, 100)];
        let mut looked_up = Vec::new();
        let selected = best_overview_filtered((1000, 800), sizes.into_iter().enumerate(), (0, 0, 1000, 800), (500, 400), 1.2, |index| {
            looked_up.push(index);
            false
        });
        assert_eq!(selected, None);
        assert_eq!(looked_up, [0]); // Larger reductions cannot win, so their tags are not read.
    }

    #[test]
    fn nonreducing_overviews_are_not_selected() {
        let full = (0, 0, 1000, 800);
        // Custom WindowSource graphs may point at the same or a larger level. They cannot
        // advance selection, so neither a self-edge nor an edge back to a parent can loop.
        for sizes in [&[(1000, 800)][..], &[(2000, 1600)][..], &[(1000, 400)][..]] {
            assert_eq!(best_overview((1000, 800), sizes, full, (100, 80), 1.2), None);
        }
    }

    /// The levels `gdal_translate -ovr` reads alone.
    #[test]
    fn fixed_levels_are_gdal_translates() {
        let ovr = [(32, 24), (16, 12), (8, 6)];
        assert_eq!(fixed_level(OverviewSelection::Auto, &ovr, 20), None);
        assert_eq!(fixed_level(OverviewSelection::None, &ovr, 20), Some(None));
        assert_eq!(fixed_level(OverviewSelection::Level(1), &ovr, 20), Some(Some(1)));
        // A level past the last: the last, with a warning; none without overviews.
        assert_eq!(fixed_level(OverviewSelection::Level(9), &ovr, 20), Some(Some(2)));
        assert_eq!(fixed_level(OverviewSelection::Level(0), &[], 20), None);
        // AUTO-n: the first overview no wider than the output (16 for 20), n levels finer, or
        // RasterIO's choice past full resolution. AUTO-0 is AUTO, not that overview.
        assert_eq!(fixed_level(OverviewSelection::AutoOffset(1), &ovr, 20), Some(Some(0)));
        assert_eq!(fixed_level(OverviewSelection::AutoOffset(2), &ovr, 20), None);
        assert_eq!(fixed_level(OverviewSelection::AutoOffset(1), &ovr, 4), Some(Some(1)));
        assert_eq!(fixed_level(OverviewSelection::AutoOffset(0), &ovr, 100), None);
        assert_eq!(fixed_level(OverviewSelection::AutoOffset(0), &ovr, 20), fixed_level(OverviewSelection::Auto, &ovr, 20));
    }

    /// A level read alone takes the window as `gdal_translate`'s source requests it.
    #[test]
    fn fixed_requests_round_as_vrt_sources_do() {
        let full = Request { level: None, size: (64, 48), window: (3, 5, 54, 38), fwindow: (3.0, 5.0, 54.0, 38.0) };
        let r = fixed_request(full, Some(1), (16, 12));
        assert_eq!(r.window, (0, 1, 14, 10));
        assert_eq!(r.fwindow, (0.75, 1.25, 13.5, 9.5));
        // Within 0.001 of whole pixels: whole.
        let full = Request { level: None, size: (997, 613), window: (0, 0, 997, 613), fwindow: (0.0, 0.0, 997.0, 613.0) };
        let r = fixed_request(full, Some(0), (499, 307));
        assert_eq!((r.window, r.fwindow), ((0, 0, 499, 307), (0.0, 0.0, 499.0, 307.0)));
    }

    /// GDAL samples columns by repeated addition, rows by multiplication.
    #[test]
    fn nearest_pixels_are_gdals() {
        let (cols, rows) = nearest_pixels((0.75, 1.25, 13.5, 9.5), (13, 9), (16, 12), Some(13 * 9)).unwrap();
        assert_eq!(cols, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
        assert_eq!(rows, [1, 2, 3, 4, 6, 7, 8, 9, 10]);
        // Clamped to the level.
        assert_eq!(nearest_pixels((0.0, 0.0, 4.0, 4.0), (8, 8), (4, 4), Some(64)).unwrap().0, [0, 0, 1, 1, 2, 2, 3, 3]);
        assert!(matches!(nearest_pixels((0.0, 0.0, 1.0, 1.0), (usize::MAX, 1), (1, 1), Some(1)), Err(Error::ResourceLimit(_))));
    }

    /// The output covers the window at its size, its GCPs scaled with it; bands and the nodata
    /// value are kept.
    #[test]
    fn outputs_are_georeferenced_to_the_window() {
        let mut r = raster(RasterData::U8((0..200).map(|v| v as u8).collect()), 10, 10, 2, Some(7.0));
        let o = ResampledReadOptions { bands: vec![2], window: Some((2.0, 4.0, 6.0, 4.0)), size: (3, 2), ..Default::default() };
        let ds = r.read_resampled(&o).unwrap();
        assert_eq!((ds.raster.cols, ds.raster.rows, ds.raster.bands), (3, 2, 1));
        assert_eq!(ds.geo_transform(), [1020.0, 20.0, 0.0, 1960.0, 0.0, -20.0]);
        assert_eq!((ds.gcps[0].pixel, ds.gcps[0].line), (1.0, 1.0));
        assert_eq!(ds.band_nodata(1), Some(7.0));
        // Nearest neighbour: columns 3, 5, 7 of rows 5 and 7 of band 2.
        assert_eq!(read_values_u8(&ds.raster.data), [153, 155, 157, 173, 175, 177]);
        // A window of the output's size at whole pixels is a copy.
        let o = ResampledReadOptions { window: Some((2.0, 4.0, 3.0, 2.0)), size: (3, 2), ..Default::default() };
        let copy = r.read_window(Window::new(2, 4, 3, 2), &WindowOptions::default()).unwrap();
        assert_eq!(read_values_u8(&r.read_resampled(&o).unwrap().raster.data), read_values_u8(&copy.raster.data));
    }

    /// Nodata masks: a nodata value outside the type's range masks nothing, NaN masks NaN.
    #[test]
    fn nodata_masks_are_gdals() {
        let mut r = raster(RasterData::U8(vec![7, 1, 7, 2]), 2, 2, 1, Some(7.0));
        let o = ResampledReadOptions { size: (4, 4), ..Default::default() };
        let (ds, masks) = r.read_resampled_with_masks(&o).unwrap();
        assert_eq!(masks, r.read_resampled_masks(&o).unwrap());
        let expected: Vec<u8> = read_values_u8(&ds.raster.data).iter().map(|&v| if v == 7 { 0 } else { 255 }).collect();
        assert_eq!(masks, expected);
        let mut r = raster(RasterData::U8(vec![7, 1, 7, 2]), 2, 2, 1, Some(-1.0));
        assert!(r.read_resampled_masks(&o).unwrap().iter().all(|&m| m == 255));
        assert_eq!(r.read_band_mask(1, Window::full(2, 2), None).unwrap(), [255; 4]);
        let mut r = raster(RasterData::U8(vec![7, 1, 7, 2]), 2, 2, 1, Some(7.5));
        assert_eq!(r.read_band_mask(1, Window::full(2, 2), None).unwrap(), [0, 255, 0, 255]);
        let mut r = raster(RasterData::F32(vec![-9999.1, -9999.0]), 2, 1, 1, Some(-9999.1));
        assert_eq!(r.read_band_mask(1, Window::full(2, 1), None).unwrap(), [0, 255]);
        let mut r = raster(RasterData::F32(vec![f32::NAN, 1.0, 2.0, 3.0]), 2, 2, 1, Some(f64::NAN));
        let masks = r.read_resampled_masks(&ResampledReadOptions { size: (2, 2), ..Default::default() }).unwrap();
        assert_eq!(masks, [0, 255, 255, 255]);
        assert_eq!(r.read_band_mask(1, Window::full(2, 2), None).unwrap(), masks);
    }

    /// GDAL 3.10.3 and 3.12.1 compare TIFF Int64/UInt64 nodata before rounding to double.
    #[test]
    fn native_integer_nodata_masks_distinguish_adjacent_values() {
        use std::io::Cursor;
        use tiff::encoder::{TiffEncoder, colortype};
        use tiff::tags::Tag;

        fn check<C: colortype::ColorType>(nodata: &str, values: &[C::Inner])
        where
            [C::Inner]: tiff::encoder::TiffValue,
        {
            let mut bytes = Cursor::new(Vec::new());
            let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
            let mut base = encoder.new_image::<C>(4, 1).unwrap();
            base.encoder().write_tag(Tag::Unknown(42113), nodata).unwrap();
            base.write_data(values).unwrap();
            let mut overview = encoder.new_image::<C>(2, 1).unwrap();
            overview.encoder().write_tag(Tag::NewSubfileType, 1u32).unwrap();
            overview.encoder().write_tag(Tag::Unknown(42113), nodata).unwrap();
            overview.write_data(&values[1..3]).unwrap();

            let mut source = LazyRaster::from_tiff_bytes(bytes.into_inner()).unwrap().unwrap();
            assert_eq!(source.read_band_mask(1, Window::full(4, 1), None).unwrap(), [0, 255, 0, 255]);
            assert_eq!(source.read_band_mask(1, Window::new(1, 0, 2, 1), None).unwrap(), [255, 0]);
            assert_eq!(source.read_band_mask(1, Window::full(2, 1), Some(0)).unwrap(), [255, 0]);

            for overview in [OverviewSelection::None, OverviewSelection::Level(0)] {
                let window = (overview == OverviewSelection::None).then_some((1.0, 0.0, 2.0, 1.0));
                let options = ResampledReadOptions { size: (4, 1), window, overview, ..Default::default() };
                let expected = [255, 255, 0, 0];
                assert_eq!(source.read_resampled_masks(&options).unwrap(), expected);
                assert_eq!(source.read_resampled_with_masks(&options).unwrap().1, expected);
            }

            let average = ResampledReadOptions {
                window: Some((2.0, 0.0, 2.0, 1.0)),
                size: (1, 1),
                resampling: Resampling::Average,
                overview: OverviewSelection::None,
                ..Default::default()
            };
            let (pixels, masks) = source.read_resampled_with_masks(&average).unwrap();
            crate::pixel::with_data!(&pixels.raster.data, samples => assert_eq!(samples[0].to_f64(), 10.0));
            assert_eq!(masks, [255]);

            let empty = ResampledReadOptions {
                window: Some((3.9999, 0.0, 0.0001, 1.0)),
                size: (2, 1),
                overview: OverviewSelection::None,
                ..Default::default()
            };
            assert_eq!(source.read_resampled_with_masks(&empty).unwrap().1, [0, 0]);
        }

        for (nodata, adjacent) in [(u64::MAX - 1, u64::MAX), ((1 << 53) + 1, 1 << 53)] {
            check::<colortype::Gray64>(&nodata.to_string(), &[nodata, adjacent, nodata, 10]);
        }
        for (nodata, adjacent) in [(9_007_199_254_740_993i64, 9_007_199_254_740_992), (-9_007_199_254_740_993, -9_007_199_254_740_992)] {
            check::<colortype::GrayI64>(&nodata.to_string(), &[nodata, adjacent, nodata, 10]);
        }
    }

    /// A native value that is not the one the float nodata was rounded from (a `.ovr` tag under
    /// a base's inherited nodata) is ignored, in masks and in empty-window fills.
    #[test]
    fn native_integer_nodata_applies_only_when_it_refines_the_float_value() {
        let nodata = (1u64 << 53) as f64;
        let data = RasterData::U64(vec![(1 << 53) + 1, 1 << 53, 7]);
        let refines = || Some((1i128 << 53) + 1);
        let other = || Some(7i128);
        assert_eq!(nodata_mask(&data, 0, 3, nodata, refines), Some(vec![0, 255, 255]));
        assert_eq!(nodata_mask(&data, 0, 3, nodata, other), Some(vec![255, 0, 255]));
        assert_eq!(nodata_mask(&data, 0, 3, nodata, || None), Some(vec![255, 0, 255]));

        let filled = |native: Option<i128>, nodata: Option<f64>| match filled_bands_with_native(DataType::I64, 1, &[nodata], |_| native) {
            Ok(RasterData::I64(v)) => v,
            other => panic!("expected Int64 values, got {other:?}"),
        };
        assert_eq!(filled(Some(-(1 << 53) - 1), Some(-(2f64.powi(53)))), [-(1 << 53) - 1]);
        assert_eq!(filled(Some(7), Some(-1.0)), [-1]);
        assert_eq!(filled(Some(7), None), [0]);
        let unsigned = filled_bands_with_native(DataType::U64, 1, &[Some(u64::MAX as f64)], |_| Some(u64::MAX as i128 - 1));
        assert!(matches!(unsigned, Ok(RasterData::U64(v)) if v == [u64::MAX - 1]));
    }

    /// Per-band PAM nodata overrides and explicit mask precedence also apply to native TIFF nodata.
    #[test]
    fn native_integer_nodata_masks_respect_sidecars() {
        use tiff::encoder::{TiffEncoder, colortype};
        use tiff::tags::Tag;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("integer.tif");
        let path = path.to_str().unwrap();
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        let mut image = encoder.new_image::<colortype::Gray64>(4, 1).unwrap();
        image.encoder().write_tag(Tag::Unknown(42113), "18446744073709551614").unwrap();
        image.write_data(&[u64::MAX - 1, 10, u64::MAX, 10]).unwrap();
        std::fs::write(
            format!("{path}.aux.xml"),
            "<PAMDataset><PAMRasterBand band=\"1\"><NoDataValue>10</NoDataValue></PAMRasterBand></PAMDataset>",
        )
        .unwrap();
        let window = Window::full(4, 1);
        let options = ResampledReadOptions { size: (4, 1), ..Default::default() };
        let mut source = LazyRaster::open(path).unwrap();
        assert_eq!(source.read_band_mask(1, window, None).unwrap(), [255, 0, 255, 0]);
        assert_eq!(source.read_resampled_masks(&options).unwrap(), [255, 0, 255, 0]);

        let mut encoder = TiffEncoder::new(std::fs::File::create(format!("{path}.msk")).unwrap()).unwrap();
        let mut mask = encoder.new_image::<colortype::Gray8>(4, 1).unwrap();
        mask.encoder()
            .write_tag(Tag::Unknown(42112), "<GDALMetadata><Item name=\"INTERNAL_MASK_FLAGS_1\">2</Item></GDALMetadata>")
            .unwrap();
        mask.write_data(&[255, 255, 0, 255]).unwrap();
        let mut source = LazyRaster::open(path).unwrap();
        assert_eq!(source.read_band_mask(1, window, None).unwrap(), [255, 255, 0, 255]);
        assert_eq!(source.read_resampled_masks(&options).unwrap(), [255, 255, 0, 255]);
    }

    fn read_values_u8(data: &RasterData) -> Vec<u8> {
        match data {
            RasterData::U8(v) => v.clone(),
            other => panic!("not Byte: {:?}", other.data_type()),
        }
    }

    #[test]
    fn refusals() {
        let mut r = raster(RasterData::U8(vec![0; 16]), 4, 4, 1, None);
        let read = |r: &mut LazyRaster, o: ResampledReadOptions| r.read_resampled(&o).unwrap_err().to_string();
        let o = ResampledReadOptions { size: (2, 2), ..Default::default() };
        assert!(read(&mut r, ResampledReadOptions { size: (0, 2), ..o.clone() }).contains("empty"));
        assert!(read(&mut r, ResampledReadOptions { bands: vec![2], ..o.clone() }).contains("no band 2"));
        // Windows past the raster, and empty ones.
        for window in [(3.0, 0.0, 2.0, 2.0), (-1.0, 0.0, 2.0, 2.0), (0.0, 0.0, 0.0, 2.0), (0.0, 0.0, f64::NAN, 1.0)] {
            assert!(read(&mut r, ResampledReadOptions { window: Some(window), ..o.clone() }).contains("not within"), "{window:?}");
        }
        assert!(read(&mut r, ResampledReadOptions { resampling: Resampling::Max, ..o.clone() }).contains("warps"));
        // Past an edge by less than an output pixel (half the window's width here): read, as
        // GDAL's virtual datasets request it; by a whole one, refused.
        assert!(r.read_resampled(&ResampledReadOptions { window: Some((0.0, 0.0, 7.5, 4.0)), ..o.clone() }).is_ok());
        assert!(r.read_resampled(&ResampledReadOptions { window: Some((-0.5, 0.0, 2.0, 2.0)), ..o.clone() }).is_ok());
        assert!(read(&mut r, ResampledReadOptions { window: Some((0.0, 0.0, 8.0, 4.0)), ..o.clone() }).contains("not within"));
    }

    /// Overview indices must retain their own palette, including through GDAL-style translation.
    #[test]
    fn overview_resampling_retains_the_selected_palette() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("palette.tif");
        let mut ds = RasterDataset::new(
            crate::pixel::raster_from_data(
                crate::raster::RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::U8, ..Default::default() },
                RasterData::U8(vec![1; 16]),
            )
            .unwrap(),
            false,
        );
        ds.color_table = vec![[0, 0, 0, 255], [255, 0, 0, 255]];
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        {
            let mut output = std::fs::File::create(dir.path().join("palette.tif.ovr")).unwrap();
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut output).unwrap();
            let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(2, 2).unwrap();
            image.encoder().write_tag(tiff::tags::Tag::NewSubfileType, 1u32).unwrap();
            image.encoder().write_tag(tiff::tags::Tag::PhotometricInterpretation, 3u16).unwrap();
            let mut colors = vec![0u16; 768];
            colors[257] = u16::MAX; // Index 1 is green in the overview, red in the base.
            image.encoder().write_tag(tiff::tags::Tag::ColorMap, colors.as_slice()).unwrap();
            image.write_data(&[1u8; 4]).unwrap();
        }
        let mut source = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(source.overviews(), [(2, 2)]);
        for overview in [OverviewSelection::Auto, OverviewSelection::Level(0)] {
            for resampling in [Resampling::Average, Resampling::Rms] {
                let result = source
                    .read_resampled(&ResampledReadOptions { bands: vec![1], size: (1, 1), overview, resampling, ..Default::default() })
                    .unwrap();
                assert_eq!(read_values_u8(&result.raster.data), [1]);
                assert_eq!(result.color_table[1], [0, 255, 0, 255]);
            }
        }
        let result = crate::ops::translate::translate_path(
            path.to_str().unwrap(),
            &crate::ops::translate::TranslateOptions {
                out_size: Some((crate::ops::translate::Size::Pixels(1), crate::ops::translate::Size::Pixels(1))),
                resampling: Some(Resampling::Average),
                ..Default::default()
            },
            OverviewSelection::Auto,
        )
        .unwrap();
        assert_eq!(result.color_table[1], [0, 255, 0, 255]);
        // An output of another type holds the same indices, as GDAL 3.13.3 writes them.
        let retyped = crate::ops::translate::translate_path(
            path.to_str().unwrap(),
            &crate::ops::translate::TranslateOptions {
                out_size: Some((crate::ops::translate::Size::Pixels(1), crate::ops::translate::Size::Pixels(1))),
                resampling: Some(Resampling::Average),
                output_type: Some(DataType::F32),
                ..Default::default()
            },
            OverviewSelection::Auto,
        )
        .unwrap();
        assert_eq!(retyped.raster.data.to_f64_vec(), result.raster.data.to_f64_vec());
        for options in [
            crate::ops::translate::TranslateOptions { scale: Some(Default::default()), ..Default::default() },
            crate::ops::translate::TranslateOptions { exponent: Some(1.0), ..Default::default() },
            crate::ops::translate::TranslateOptions { src_win: Some((-1.0, 0.0, 4.0, 4.0)), ..Default::default() },
        ] {
            let error = crate::ops::translate::translate_path(
                path.to_str().unwrap(),
                &crate::ops::translate::TranslateOptions {
                    out_size: Some((crate::ops::translate::Size::Pixels(1), crate::ops::translate::Size::Pixels(1))),
                    resampling: Some(Resampling::Average),
                    ..options
                },
                OverviewSelection::Auto,
            )
            .unwrap_err();
            assert!(matches!(error, Error::Unsupported(_)), "{error}");
        }
    }

    /// GDAL 3.13.3's palette branch matches RGB distances in index order and ignores alpha zero.
    #[test]
    fn resampled_palette_colors_return_palette_indices() {
        let mut ds = RasterDataset::new(
            crate::pixel::raster_from_data(
                crate::raster::RasterConfig { cols: 12, rows: 1, bands: 2, data_type: DataType::U8, ..Default::default() },
                RasterData::U8([vec![1, 7, 4, 4, 0, 2, 0, 1, 2, 7, 9, 9], [10, 20].repeat(6)].concat()),
            )
            .unwrap(),
            false,
        );
        ds.color_table = vec![
            [240, 240, 240, 0],
            [20, 20, 20, 127],
            [100, 100, 100, 255],
            [60, 60, 60, 255],
            [60, 60, 60, 255],
            [72, 72, 72, 255],
            [0, 0, 0, 255],
            [100, 100, 100, 255],
        ];
        ds.band_nodata = vec![Some(2.0), None];
        // GDAL 3.13.3 casts out-of-range nodata through undefined C++ conversions.
        // Refuse those integer-palette requests rather than return platform-dependent indices.
        for nodata in [-9999.0, 300.0] {
            for resampling in [Resampling::Average, Resampling::Rms] {
                let mut invalid = ds.clone();
                invalid.band_nodata[0] = Some(nodata);
                let error = LazyRaster::from(invalid)
                    .read_resampled(&ResampledReadOptions { bands: vec![1], size: (6, 1), resampling, ..Default::default() })
                    .unwrap_err();
                assert!(matches!(error, Error::Unsupported(_)), "{error}");
            }
        }
        let mut transparent = ds.clone();
        transparent.band_nodata.clear();
        transparent.color_table[6][3] = 0;
        let mut transparent_fill = LazyRaster::from(transparent);
        let mut paletted = LazyRaster::from(ds);
        for (resampling, numeric, indices) in [(Resampling::Average, 15, [3, 3, 2, 1, 7, 2]), (Resampling::Rms, 16, [5, 3, 2, 1, 7, 2])] {
            let options = ResampledReadOptions { bands: vec![2, 1, 1], size: (6, 1), resampling, ..Default::default() };
            let (out, masks) = paletted.read_resampled_with_masks(&options).unwrap();
            assert_eq!(read_values_u8(&out.raster.data), [[numeric; 6], indices, indices].concat());
            assert_eq!(masks, [[255; 6], [255, 255, 0, 255, 255, 0], [255, 255, 0, 255, 255, 0]].concat());
        }
        let options = ResampledReadOptions { bands: vec![1], size: (6, 1), ..Default::default() };
        let nearest = paletted.read_resampled(&options).unwrap();
        for resampling in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
            let out = paletted.read_resampled(&ResampledReadOptions { resampling, ..options.clone() }).unwrap();
            assert_eq!(read_values_u8(&out.raster.data), read_values_u8(&nearest.raster.data));
        }

        // A transparent palette fill never adds a nodata declaration to the output.
        let options =
            ResampledReadOptions { window: Some((10.0, 0.0, 2.0, 1.0)), size: (1, 1), resampling: Resampling::Average, ..options };
        let (out, mask) = transparent_fill.read_resampled_with_masks(&options).unwrap();
        assert_eq!(read_values_u8(&out.raster.data), [0]);
        assert_eq!(out.nodata(), None);
        assert_eq!(mask, [255]);
    }

    #[test]
    fn resampled_reads_respect_cancellation() {
        use crate::cancel::{CancelToken, Cancellation};
        let ds = crate::ops::build_raster_data(
            crate::ops::Grid { width: 32, height: 32, geo_transform: [0.0, 1.0, 0.0, 32.0, 0.0, -1.0] },
            RasterData::U8((0..1024).map(|i| (i % 251) as u8).collect()),
            1,
            None,
            &crate::crs::SpatialRef::parse("EPSG:3857").unwrap(),
        )
        .unwrap();
        let mut lazy = LazyRaster::from(ds);
        let token = CancelToken::new();
        token.cancel();
        let cancelled = Cancellation::from_token(token);

        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average] {
            let options = ResampledReadOptions { size: (8, 8), resampling, ..Default::default() };
            assert!(matches!(lazy.read_resampled_with_cancel(&options, Some(&cancelled)), Err(Error::Cancelled)));
            assert!(matches!(lazy.read_resampled_masks_with_cancel(&options, Some(&cancelled)), Err(Error::Cancelled)));
            assert!(matches!(lazy.read_resampled_with_masks_and_cancel(&options, Some(&cancelled)), Err(Error::Cancelled)));

            let active = Cancellation::from_token(CancelToken::new());
            let (out, masks) = lazy.read_resampled_with_masks_and_cancel(&options, Some(&active)).unwrap();
            assert_eq!((out.raster.cols, out.raster.rows), (8, 8));
            assert_eq!(masks.len(), 64);
        }
    }
}
