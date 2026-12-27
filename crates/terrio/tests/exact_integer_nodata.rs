// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Baseline characterization of exact 64-bit integer nodata round trips across GeoTIFF/COG,
//! netCDF, and Zarr for values whose `f64` projection collides with a valid adjacent integer:
//! `-9223372036854775806i64` (`NC_FILL_INT64`), `18446744073709551614u64` (`NC_FILL_UINT64`),
//! and `±(2^53 + 1)`.
//!
//! Captures reader, mask (explicit vs synthesized), persisted metadata, and writer results
//! across materialized and lazy routes without production edits.

use std::io::Cursor;
use terrio::formats::RasterDriver;
use terrio::ops::Resampling;
use terrio::ops::overview::OverviewSelection;
use terrio::raster::RasterData;
#[cfg(any(feature = "netcdf-hdf5", feature = "zarr"))]
use terrio::{DataType, Raster, RasterConfig, RasterDataset};
use terrio::{
    Dataset, FloatReadOptions, GeoTiffWriter, LazyRaster, RasterWriteOptions, ResampledReadOptions, WholeDataset, Window, WindowOptions,
};

const NC_FILL_I64: i64 = -9_223_372_036_854_775_806;
const NC_FILL_U64: u64 = 18_446_744_073_709_551_614;
const TWO_53_PLUS_1_U64: u64 = (1 << 53) + 1;
const TWO_53_U64: u64 = 1 << 53;
const TWO_53_PLUS_1_I64: i64 = 9_007_199_254_740_993;
const TWO_53_I64: i64 = 9_007_199_254_740_992;

#[derive(Clone, Copy, Debug)]
enum Int64Case {
    Signed { label: &'static str, nodata: i64, adjacent: i64 },
    Unsigned { label: &'static str, nodata: u64, adjacent: u64 },
}

impl Int64Case {
    #[cfg(any(feature = "netcdf-hdf5", feature = "zarr"))]
    fn data_type(self) -> DataType {
        match self {
            Self::Signed { .. } => DataType::I64,
            Self::Unsigned { .. } => DataType::U64,
        }
    }

    fn nodata_str(self) -> String {
        match self {
            Self::Signed { nodata, .. } => nodata.to_string(),
            Self::Unsigned { nodata, .. } => nodata.to_string(),
        }
    }

    fn nodata_f64(self) -> f64 {
        match self {
            Self::Signed { nodata, .. } => nodata as f64,
            Self::Unsigned { nodata, .. } => nodata as f64,
        }
    }

    fn adjacent_f64(self) -> f64 {
        match self {
            Self::Signed { adjacent, .. } => adjacent as f64,
            Self::Unsigned { adjacent, .. } => adjacent as f64,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Signed { label, .. } | Self::Unsigned { label, .. } => label,
        }
    }

    /// 4x1 pixels: `[nodata, adjacent_valid, nodata, 10]`.
    fn four_pixels(self) -> RasterData {
        match self {
            Self::Signed { nodata, adjacent, .. } => RasterData::I64(vec![nodata, adjacent, nodata, 10]),
            Self::Unsigned { nodata, adjacent, .. } => RasterData::U64(vec![nodata, adjacent, nodata, 10]),
        }
    }

    /// 4x1 pixels where the second half `[2..4]` is all nodata (for chunked Zarr missing-chunk tests).
    #[cfg(feature = "zarr")]
    fn chunked_four_pixels(self) -> RasterData {
        match self {
            Self::Signed { nodata, adjacent, .. } => RasterData::I64(vec![nodata, adjacent, nodata, nodata]),
            Self::Unsigned { nodata, adjacent, .. } => RasterData::U64(vec![nodata, adjacent, nodata, nodata]),
        }
    }

    #[cfg(feature = "netcdf-hdf5")]
    fn dataset(self, has_nodata: bool, driver: RasterDriver) -> RasterDataset {
        let cfg = RasterConfig {
            cols: 4,
            rows: 1,
            bands: 1,
            nodata: if has_nodata { self.nodata_f64() } else { 0.0 },
            data_type: self.data_type(),
            ..Default::default()
        };
        let r = Raster::from_data_native(cfg, self.four_pixels()).unwrap();
        RasterDataset::with_driver(r, driver, has_nodata)
    }

    fn assert_four_pixels(self, actual: &RasterData, ctx: &str) {
        let expected = self.four_pixels();
        assert!(raster_data_eq(actual, &expected), "{ctx} ({}): expected {expected:?}, got {actual:?}", self.label());
    }

    fn assert_f64_projected_collision(self) {
        assert_eq!(self.nodata_f64(), self.adjacent_f64(), "{}: f64 projection must collide", self.label());
    }
}

fn raster_data_eq(a: &RasterData, b: &RasterData) -> bool {
    match (a, b) {
        (RasterData::I64(x), RasterData::I64(y)) => x == y,
        (RasterData::U64(x), RasterData::U64(y)) => x == y,
        _ => false,
    }
}

const ALL_CASES: [Int64Case; 5] = [
    Int64Case::Signed { label: "nc_fill_i64", nodata: NC_FILL_I64, adjacent: i64::MIN },
    Int64Case::Unsigned { label: "nc_fill_u64", nodata: NC_FILL_U64, adjacent: u64::MAX },
    Int64Case::Signed { label: "pos_2p53_plus_1_i64", nodata: TWO_53_PLUS_1_I64, adjacent: TWO_53_I64 },
    Int64Case::Signed { label: "neg_2p53_plus_1_i64", nodata: -TWO_53_PLUS_1_I64, adjacent: -TWO_53_I64 },
    Int64Case::Unsigned { label: "pos_2p53_plus_1_u64", nodata: TWO_53_PLUS_1_U64, adjacent: TWO_53_U64 },
];

fn assert_lazy_read_and_masks(lazy: &mut LazyRaster, case: Int64Case, ctx: &str) {
    let label = case.label();
    assert_eq!(lazy.nodata(), Some(case.nodata_f64()), "{ctx} ({label}): lazy.nodata");
    assert_eq!(lazy.band_nodata(1), Some(case.nodata_f64()), "{ctx} ({label}): lazy.band_nodata");
    assert_eq!(lazy.band_nodata_for_type(1, None), Some(case.nodata_f64()), "{ctx} ({label}): band_nodata_for_type");

    // Persisted nodata metadata does not synthesize an explicit per-dataset mask.
    assert!(!lazy.has_mask(), "{ctx} ({label}): has_mask should be false");
    assert_eq!(lazy.read_mask(Window::full(4, 1), None).unwrap(), None, "{ctx} ({label}): explicit read_mask");

    // Pixels via full read and window read preserve exact integers.
    let full = lazy.read().unwrap();
    case.assert_four_pixels(&full.raster.data, &format!("{ctx} lazy.read"));
    let win = lazy.read_window(Window::full(4, 1), &WindowOptions::default()).unwrap();
    case.assert_four_pixels(&win.raster.data, &format!("{ctx} lazy.read_window"));

    // Synthesized masks must distinguish exact nodata from adjacent valid pixel.
    assert_eq!(lazy.read_band_mask(1, Window::full(4, 1), None).unwrap(), [0, 255, 0, 255], "{ctx} ({label}): read_band_mask");
    assert_eq!(lazy.read_band_mask(1, Window::new(1, 0, 2, 1), None).unwrap(), [255, 0], "{ctx} ({label}): read_band_mask subwindow");

    let resampled_opts = ResampledReadOptions { size: (4, 1), overview: OverviewSelection::None, ..Default::default() };
    assert_eq!(lazy.read_resampled_masks(&resampled_opts).unwrap(), [0, 255, 0, 255], "{ctx} ({label}): read_resampled_masks");
    let (resampled_ds, resampled_masks) = lazy.read_resampled_with_masks(&resampled_opts).unwrap();
    assert_eq!(resampled_masks, [0, 255, 0, 255], "{ctx} ({label}): read_resampled_with_masks masks");
    case.assert_four_pixels(&resampled_ds.raster.data, &format!("{ctx} read_resampled_with_masks data"));

    // Average over [nodata, 10] ignores nodata and yields 10.0.
    let avg_opts = ResampledReadOptions {
        window: Some((2.0, 0.0, 2.0, 1.0)),
        size: (1, 1),
        resampling: Resampling::Average,
        overview: OverviewSelection::None,
        ..Default::default()
    };
    let (avg_ds, avg_mask) = lazy.read_resampled_with_masks(&avg_opts).unwrap();
    assert_eq!(avg_mask, [255], "{ctx} ({label}): average mask");
    assert_eq!(avg_ds.raster.data.to_f64_vec(), [10.0], "{ctx} ({label}): average data");

    // Floating-point window read masks only the exact nodata pixels to NaN.
    let f64_vals = lazy.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
    assert!(f64_vals[0].is_nan(), "{ctx} ({label}): pixel 0 should be NaN");
    assert_eq!(f64_vals[1], case.adjacent_f64(), "{ctx} ({label}): adjacent valid pixel 1");
    assert!(f64_vals[2].is_nan(), "{ctx} ({label}): pixel 2 should be NaN");
    assert_eq!(f64_vals[3], 10.0, "{ctx} ({label}): pixel 3");
}

// ============================================================================
// GeoTIFF / COG
// ============================================================================

fn build_tiff_with_exact_nodata(case: Int64Case, with_overview: bool) -> Vec<u8> {
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;

    fn write_all<C: colortype::ColorType>(nodata: &str, values: &[C::Inner], with_overview: bool) -> Vec<u8>
    where
        [C::Inner]: tiff::encoder::TiffValue,
    {
        let mut bytes = Cursor::new(Vec::new());
        let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
        let mut base = encoder.new_image::<C>(4, 1).unwrap();
        base.encoder().write_tag(Tag::Unknown(42113), nodata).unwrap();
        base.write_data(values).unwrap();
        if with_overview {
            let mut ovr = encoder.new_image::<C>(2, 1).unwrap();
            ovr.encoder().write_tag(Tag::NewSubfileType, 1u32).unwrap();
            ovr.encoder().write_tag(Tag::Unknown(42113), nodata).unwrap();
            ovr.write_data(&values[1..3]).unwrap();
        }
        bytes.into_inner()
    }

    let nd = case.nodata_str();
    match case.four_pixels() {
        RasterData::I64(v) => write_all::<colortype::GrayI64>(&nd, &v, with_overview),
        RasterData::U64(v) => write_all::<colortype::Gray64>(&nd, &v, with_overview),
        _ => unreachable!(),
    }
}

fn read_tiff_gdal_nodata_tag(bytes: &[u8]) -> Option<String> {
    use tiff::decoder::Decoder;
    use tiff::tags::Tag;

    let mut dec = Decoder::new(Cursor::new(bytes)).unwrap();
    dec.find_tag(Tag::Unknown(42113)).unwrap().map(|v| v.into_string().unwrap())
}

#[test]
fn geotiff_reader_and_synthesized_masks_preserve_exact_values_and_distinguish_adjacent() {
    let dir = tempfile::tempdir().unwrap();
    for case in ALL_CASES {
        case.assert_f64_projected_collision();
        let bytes = build_tiff_with_exact_nodata(case, true);
        let path = dir.path().join(format!("{}.tif", case.label()));
        std::fs::write(&path, &bytes).unwrap();
        let path_str = path.to_str().unwrap();

        // Persisted TIFF tag contains the exact integer string.
        assert_eq!(read_tiff_gdal_nodata_tag(&bytes).as_deref(), Some(case.nodata_str().as_str()));

        // Materialized routes: open, open_raster, memory::open_raster_bytes.
        let ds_open = match terrio::open(path_str).unwrap() {
            Dataset::Raster(r) => r,
            Dataset::Vector(_) => panic!("expected raster"),
        };
        let ds_raster = terrio::open_raster(path_str).unwrap();
        let ds_mem = terrio::memory::open_raster_bytes(bytes.clone(), "exact.tif").unwrap();

        for (route, ds) in [("open", &ds_open), ("open_raster", &ds_raster), ("open_raster_bytes", &ds_mem)] {
            assert!(ds.has_nodata, "{route} ({}): has_nodata", case.label());
            assert_eq!(ds.nodata(), Some(case.nodata_f64()), "{route} ({}): nodata", case.label());
            assert_eq!(ds.band_nodata(1), Some(case.nodata_f64()), "{route} ({}): band_nodata", case.label());
            case.assert_four_pixels(&ds.raster.data, &format!("geotiff {route}"));
        }

        // Materialized-in-LazyRaster routes (`open_whole`, `LazyRaster::open_whole`, `open_raster_whole_bytes`)
        // materialize into `Inner::Memory(RasterDataset)` (`reads_by_window() == false`): they read pixels
        // accurately, while synthesized masks lose exact integer precision (tested separately below).
        let mut lazy_whole = match terrio::open_whole(path_str).unwrap() {
            WholeDataset::Raster(r) => *r,
            _ => panic!("expected raster"),
        };
        assert!(!lazy_whole.reads_by_window(), "open_whole materializes in memory");
        case.assert_four_pixels(&lazy_whole.read().unwrap().raster.data, "geotiff open_whole read");

        // Lazy routes: open_raster_lazy, open_raster_by_window, open_raster_lazy_or_whole, memory::open_raster_lazy_bytes, from_tiff_bytes.
        let mut lazy_file = terrio::open_raster_lazy(path_str).unwrap();
        let mut lazy_win = terrio::open_raster_by_window(path_str).expect("GeoTIFF supports lazy window open");
        let mut lazy_or_whole = terrio::open_raster_lazy_or_whole(path_str).unwrap().into_lazy();
        let mut lazy_mem_bytes = terrio::memory::open_raster_lazy_bytes(bytes.clone(), "exact.tif").unwrap();
        let mut lazy_tiff_bytes = LazyRaster::from_tiff_bytes(bytes).unwrap().unwrap();

        for (route, lazy) in [
            ("open_raster_lazy", &mut lazy_file),
            ("open_raster_by_window", &mut lazy_win),
            ("open_raster_lazy_or_whole", &mut lazy_or_whole),
            ("open_raster_lazy_bytes", &mut lazy_mem_bytes),
            ("from_tiff_bytes", &mut lazy_tiff_bytes),
        ] {
            assert!(lazy.reads_by_window(), "{route}: reads_by_window");
            assert_lazy_read_and_masks(lazy, case, &format!("geotiff {route}"));
            // Overview mask check.
            assert_eq!(lazy.read_band_mask(1, Window::full(2, 1), Some(0)).unwrap(), [255, 0], "{route}: overview mask");
        }
    }
}

#[test]
fn geotiff_materialized_paths_lose_exact_mask_distinction() {
    // Baseline defect characterization:
    // - `RasterDataset::read_window_f64` passes `None` for `integer_nodata` (float_read.rs:321),
    //   and `open_whole` / `LazyRaster::open_whole` materialize into `Inner::Memory(RasterDataset)`.
    // - Casting the projected f64 (`nodata_f64()`) back to i64/u64 saturates `-9223372036854775808.0`
    //   to `i64::MIN`, `2^64` to `u64::MAX`, and `2^53` to `2^53`, so pixel 0 (the true nodata) stays
    //   valid while pixel 1 (the adjacent valid integer) is wrongly masked!
    let dir = tempfile::tempdir().unwrap();
    for case in ALL_CASES {
        let bytes = build_tiff_with_exact_nodata(case, false);
        let path = dir.path().join(format!("{}.tif", case.label()));
        std::fs::write(&path, &bytes).unwrap();
        let path_str = path.to_str().unwrap();

        let ds = terrio::open_raster(path_str).unwrap();
        let f64_vals = ds.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
        assert!(!f64_vals[0].is_nan(), "{}: baseline RasterDataset::read_window_f64 leaves nodata pixel 0 unmasked", case.label());
        assert!(f64_vals[1].is_nan(), "{}: baseline RasterDataset::read_window_f64 masks adjacent valid pixel 1", case.label());

        let mut whole = LazyRaster::open_whole(path_str).unwrap();
        let mask = whole.read_band_mask(1, Window::full(4, 1), None).unwrap();
        assert_eq!(mask, [255, 0, 255, 255], "{}: baseline open_whole inverts nodata/adjacent mask", case.label());

        let mut mem_whole = terrio::memory::open_raster_whole_bytes(bytes, "whole.tif").unwrap();
        assert_eq!(
            mem_whole.read_band_mask(1, Window::full(4, 1), None).unwrap(),
            [255, 0, 255, 255],
            "{}: baseline open_raster_whole_bytes inverts nodata/adjacent mask",
            case.label()
        );
    }
}

#[test]
#[ignore = "Materialized GeoTIFF paths (RasterDataset::read_window_f64, open_whole, open_raster_whole_bytes) drop exact integer nodata — fails with: cargo test -p terrio --test exact_integer_nodata geotiff_materialized_exact_masks_target -- --ignored"]
fn geotiff_materialized_exact_masks_target() {
    let dir = tempfile::tempdir().unwrap();
    for case in ALL_CASES {
        let bytes = build_tiff_with_exact_nodata(case, false);
        let path = dir.path().join(format!("{}.tif", case.label()));
        std::fs::write(&path, &bytes).unwrap();
        let path_str = path.to_str().unwrap();

        let ds = terrio::open_raster(path_str).unwrap();
        let f64_vals = ds.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
        assert!(f64_vals[0].is_nan() && !f64_vals[1].is_nan() && f64_vals[2].is_nan() && f64_vals[3] == 10.0);

        let mut whole = LazyRaster::open_whole(path_str).unwrap();
        assert_eq!(whole.read_band_mask(1, Window::full(4, 1), None).unwrap(), [0, 255, 0, 255]);
    }
}

#[test]
fn geotiff_lazy_write_and_dataset_write_baseline_failures() {
    let dir = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    for case in ALL_CASES {
        let src_bytes = build_tiff_with_exact_nodata(case, false);
        let src_path = dir.path().join(format!("src_{}.tif", case.label()));
        std::fs::write(&src_path, &src_bytes).unwrap();

        // 1. LazyRaster::write (GTiff & COG)
        for (ext, driver) in [("tif", RasterDriver::GTiff), ("cog.tif", RasterDriver::Cog)] {
            let mut lazy = terrio::open_raster_lazy(src_path.to_str().unwrap()).unwrap();
            let dst = dir.path().join(format!("lazy_{}.{ext}", case.label()));
            let opts = RasterWriteOptions { driver: Some(driver), ..Default::default() };
            lazy.write(dst.to_str().unwrap(), &opts).unwrap();
            let written_bytes = std::fs::read(&dst).unwrap();
            let tag = read_tiff_gdal_nodata_tag(&written_bytes);
            let mut reopened = terrio::open_raster_lazy(dst.to_str().unwrap()).unwrap();
            let mask = reopened.read_band_mask(1, Window::full(4, 1), None).unwrap();
            if tag.as_deref() != Some(case.nodata_str().as_str()) || mask != [0, 255, 0, 255] {
                failures.push(format!("LazyRaster::write({driver:?}, {}): tag={tag:?}, mask={mask:?}", case.label()));
            }
        }

        // 2. Materialized open_raster -> write_raster_dataset / write_raster / memory::write_raster_bytes / GeoTiffWriter
        let ds = terrio::open_raster(src_path.to_str().unwrap()).unwrap();
        let dst_ds = dir.path().join(format!("ds_{}.tif", case.label()));
        terrio::write_raster_dataset(&ds, dst_ds.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        let tag_ds = read_tiff_gdal_nodata_tag(&std::fs::read(&dst_ds).unwrap());
        let mask_ds = terrio::open_raster_lazy(dst_ds.to_str().unwrap()).unwrap().read_band_mask(1, Window::full(4, 1), None).unwrap();
        if tag_ds.as_deref() != Some(case.nodata_str().as_str()) || mask_ds != [0, 255, 0, 255] {
            failures.push(format!("write_raster_dataset({}): tag={tag_ds:?}, mask={mask_ds:?}", case.label()));
        }

        let dst_r = dir.path().join(format!("raster_{}.tif", case.label()));
        terrio::write_raster(&ds.raster, dst_r.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        let tag_r = read_tiff_gdal_nodata_tag(&std::fs::read(&dst_r).unwrap());
        if tag_r.as_deref() != Some(case.nodata_str().as_str()) {
            failures.push(format!("write_raster({}): tag={tag_r:?}", case.label()));
        }

        let mem_bytes = terrio::memory::write_raster_bytes(&ds, "out.tif", &RasterWriteOptions::default()).unwrap();
        let tag_mem = read_tiff_gdal_nodata_tag(&mem_bytes);
        if tag_mem.as_deref() != Some(case.nodata_str().as_str()) {
            failures.push(format!("memory::write_raster_bytes({}): tag={tag_mem:?}", case.label()));
        }

        let dst_gw = dir.path().join(format!("gw_{}.tif", case.label()));
        let mut gw = GeoTiffWriter::create(dst_gw.to_str().unwrap(), &ds, &RasterWriteOptions::default()).unwrap();
        gw.write_rows(&ds.raster.data, 1, None).unwrap();
        gw.finish().unwrap();
        let tag_gw = read_tiff_gdal_nodata_tag(&std::fs::read(&dst_gw).unwrap());
        if tag_gw.as_deref() != Some(case.nodata_str().as_str()) {
            failures.push(format!("GeoTiffWriter({}): tag={tag_gw:?}", case.label()));
        }
    }
    // Every baseline case fails because gtiff_write::format_nodata_for converts from f64.
    assert_eq!(failures.len(), ALL_CASES.len() * 6, "unexpected baseline passes: {failures:?}");
}

#[test]
#[ignore = "GeoTIFF writer formats GDAL_NODATA via f64, rounding -9223372036854775806i64, 18446744073709551614u64, and 2^53+1 — fails with: cargo test -p terrio --test exact_integer_nodata geotiff_exact_roundtrip_target -- --ignored"]
fn geotiff_exact_roundtrip_target() {
    let dir = tempfile::tempdir().unwrap();
    for case in ALL_CASES {
        let src_bytes = build_tiff_with_exact_nodata(case, false);
        let src_path = dir.path().join(format!("src_{}.tif", case.label()));
        std::fs::write(&src_path, &src_bytes).unwrap();

        let mut lazy = terrio::open_raster_lazy(src_path.to_str().unwrap()).unwrap();
        let dst = dir.path().join(format!("lazy_{}.tif", case.label()));
        lazy.write(dst.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        assert_eq!(read_tiff_gdal_nodata_tag(&std::fs::read(&dst).unwrap()).as_deref(), Some(case.nodata_str().as_str()));
        let mut reopened = terrio::open_raster_lazy(dst.to_str().unwrap()).unwrap();
        assert_eq!(reopened.read_band_mask(1, Window::full(4, 1), None).unwrap(), [0, 255, 0, 255]);

        let ds = terrio::open_raster(src_path.to_str().unwrap()).unwrap();
        let dst_ds = dir.path().join(format!("ds_{}.tif", case.label()));
        terrio::write_raster_dataset(&ds, dst_ds.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        assert_eq!(read_tiff_gdal_nodata_tag(&std::fs::read(&dst_ds).unwrap()).as_deref(), Some(case.nodata_str().as_str()));
        let mut reopened_ds = terrio::open_raster_lazy(dst_ds.to_str().unwrap()).unwrap();
        assert_eq!(reopened_ds.read_band_mask(1, Window::full(4, 1), None).unwrap(), [0, 255, 0, 255]);
    }
}

// ============================================================================
// netCDF (explicit _FillValue, missing_value, and implicit NC_FILL defaults)
// ============================================================================

#[cfg(feature = "netcdf-hdf5")]
mod netcdf_tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use terrio::multidim::{Array, ArrayInfo, Buffer, Dataset as MdDataset, Dimension, Group, NetcdfWriter};

    #[derive(Clone, Copy)]
    enum NcFillAttr {
        FillValue,
        MissingValue,
        ImplicitDefault,
    }

    fn write_nc4_fixture(path: &Path, case: Int64Case, fill_attr: NcFillAttr) {
        let dim = |name: &str, size: usize| Dimension {
            name: name.into(),
            path: format!("/{name}"),
            size,
            unlimited: false,
            indexing_variable: None,
        };
        let dims = vec![dim("y", 1), dim("x", 4)];
        let attrs = match (fill_attr, case) {
            (NcFillAttr::FillValue, Int64Case::Signed { nodata, .. }) => json!({"_FillValue": nodata}),
            (NcFillAttr::FillValue, Int64Case::Unsigned { nodata, .. }) => json!({"_FillValue": nodata}),
            (NcFillAttr::MissingValue, Int64Case::Signed { nodata, .. }) => json!({"missing_value": nodata}),
            (NcFillAttr::MissingValue, Int64Case::Unsigned { nodata, .. }) => json!({"missing_value": nodata}),
            (NcFillAttr::ImplicitDefault, _) => json!({}),
        };
        let mut arr = Array::declare(ArrayInfo {
            name: "band1".into(),
            path: "/band1".into(),
            data_type: case.data_type(),
            dimensions: dims.clone(),
            chunks: Some(vec![1, 4]),
            attributes: attrs,
            coordinates: vec![],
        })
        .unwrap();
        match fill_attr {
            NcFillAttr::FillValue => arr.set_attribute_type("_FillValue", case.data_type()).unwrap(),
            NcFillAttr::MissingValue => arr.set_attribute_type("missing_value", case.data_type()).unwrap(),
            NcFillAttr::ImplicitDefault => {}
        }
        let mut root = Group::new("/");
        root.dimensions = dims;
        root.arrays = vec![arr];
        let bytes = match case.four_pixels() {
            RasterData::I64(v) => v.into_iter().flat_map(i64::to_le_bytes).collect(),
            RasterData::U64(v) => v.into_iter().flat_map(u64::to_le_bytes).collect(),
            _ => unreachable!(),
        };
        let buf = Buffer { data_type: case.data_type(), shape: vec![1, 4], bytes };
        let mut writer = NetcdfWriter::create(path, &MdDataset { driver: "Memory".into(), root }).unwrap();
        writer.write_window("/band1", &[0, 0], &buf).unwrap();
        writer.close().unwrap();
    }

    fn inspect_nc_fill_attr(path: &Path, attr_name: &str) -> (Option<serde_json::Value>, Option<DataType>) {
        let md = terrio::multidim::open(path.to_str().unwrap()).unwrap();
        let arr = md.root.arrays_recursive().into_iter().find(|a| a.info.name == "Band1" || a.info.name == "band1").unwrap();
        (arr.info.attributes.get(attr_name).cloned(), arr.attribute_type(attr_name))
    }

    #[test]
    fn netcdf_reader_preserves_pixels_and_distinguishes_persisted_metadata_from_implicit_defaults() {
        let dir = tempfile::tempdir().unwrap();
        for case in ALL_CASES {
            for (kind, name) in [(NcFillAttr::FillValue, "fill"), (NcFillAttr::MissingValue, "missing")] {
                let path = dir.path().join(format!("{name}_{}.nc", case.label()));
                write_nc4_fixture(&path, case, kind);
                let path_str = path.to_str().unwrap();

                let attr_key = if matches!(kind, NcFillAttr::FillValue) { "_FillValue" } else { "missing_value" };
                let (attr_val, attr_dt) = inspect_nc_fill_attr(&path, attr_key);
                assert_eq!(attr_dt, Some(case.data_type()), "{name} ({}): persisted attr dtype", case.label());
                match case {
                    Int64Case::Signed { nodata, .. } => assert_eq!(attr_val.as_ref().and_then(|v| v.as_i64()), Some(nodata)),
                    Int64Case::Unsigned { nodata, .. } => assert_eq!(attr_val.as_ref().and_then(|v| v.as_u64()), Some(nodata)),
                }

                // Materialized read routes.
                let ds_open = terrio::open_raster(path_str).unwrap();
                let ds_mem = terrio::memory::open_raster_bytes(std::fs::read(&path).unwrap(), "test.nc").unwrap();
                for (route, ds) in [("open_raster", &ds_open), ("open_raster_bytes", &ds_mem)] {
                    assert!(ds.has_nodata, "{route} ({}): has_nodata", case.label());
                    assert_eq!(ds.nodata(), Some(case.nodata_f64()), "{route} ({}): nodata", case.label());
                    case.assert_four_pixels(&ds.raster.data, &format!("netcdf {name} {route}"));
                }

                // Lazy routes.
                assert!(terrio::open_raster_by_window(path_str).is_none(), "netCDF is opened lazily via open_raster_lazy");
                let mut lazy_whole = match terrio::open_whole(path_str).unwrap() {
                    WholeDataset::Raster(r) => *r,
                    _ => panic!("expected raster"),
                };
                let mut lazy = terrio::open_raster_lazy(path_str).unwrap();
                let mut lazy_or_whole = terrio::open_raster_lazy_or_whole(path_str).unwrap().into_lazy();
                for (route, l) in
                    [("open_whole", &mut lazy_whole), ("open_raster_lazy", &mut lazy), ("open_raster_lazy_or_whole", &mut lazy_or_whole)]
                {
                    assert_eq!(l.nodata(), Some(case.nodata_f64()), "{route}: nodata");
                    assert!(!l.has_mask(), "{route}: explicit mask should be false");
                    assert_eq!(l.read_mask(Window::full(4, 1), None).unwrap(), None);
                    case.assert_four_pixels(&l.read().unwrap().raster.data, &format!("netcdf {name} {route} read"));
                    case.assert_four_pixels(
                        &l.read_window(Window::full(4, 1), &WindowOptions::default()).unwrap().raster.data,
                        &format!("netcdf {name} {route} read_window"),
                    );
                }
            }
        }

        // Implicit NC_FILL defaults (no _FillValue / missing_value attribute persisted in file).
        for case in [ALL_CASES[0], ALL_CASES[1]] {
            let path = dir.path().join(format!("implicit_{}.nc", case.label()));
            write_nc4_fixture(&path, case, NcFillAttr::ImplicitDefault);
            assert_eq!(inspect_nc_fill_attr(&path, "_FillValue").0, None, "no persisted _FillValue");
            assert_eq!(inspect_nc_fill_attr(&path, "missing_value").0, None, "no persisted missing_value");

            let ds = terrio::open_raster(path.to_str().unwrap()).unwrap();
            assert!(ds.has_nodata, "implicit default reports has_nodata=true");
            assert_eq!(ds.nodata(), Some(case.nodata_f64()), "implicit default f64");
            case.assert_four_pixels(&ds.raster.data, "netcdf implicit default open_raster");

            let mut lazy = terrio::open_raster_lazy(path.to_str().unwrap()).unwrap();
            assert_eq!(lazy.nodata(), Some(case.nodata_f64()), "implicit default lazy.nodata");
            assert!(!lazy.has_mask(), "implicit default has_mask=false");
            assert_eq!(lazy.read_mask(Window::full(4, 1), None).unwrap(), None);
        }
    }

    #[test]
    fn netcdf_synthesized_masks_and_writers_baseline_failures() {
        let dir = tempfile::tempdir().unwrap();
        let mut mask_failures = Vec::new();
        let mut write_failures = Vec::new();

        for case in ALL_CASES {
            let path = dir.path().join(format!("src_{}.nc", case.label()));
            write_nc4_fixture(&path, case, NcFillAttr::FillValue);
            let mut lazy = terrio::open_raster_lazy(path.to_str().unwrap()).unwrap();
            let mask = lazy.read_band_mask(1, Window::full(4, 1), None).unwrap();
            if mask != [0, 255, 0, 255] {
                mask_failures.push(format!("reader({}): mask={mask:?}", case.label()));
            }

            // Write via write_raster_dataset, write_netcdf_groups, memory::write_raster_bytes, LazyRaster::write.
            let ds = terrio::open_raster(path.to_str().unwrap()).unwrap();
            let opts = RasterWriteOptions {
                driver: Some(RasterDriver::NetCDF),
                creation_options: vec![("FORMAT".into(), "NC4".into())],
                ..Default::default()
            };
            let dst_ds = dir.path().join(format!("w_ds_{}.nc", case.label()));
            terrio::write_raster_dataset(&ds, dst_ds.to_str().unwrap(), &opts).unwrap();
            let (attr_val, _) = inspect_nc_fill_attr(&dst_ds, "_FillValue");
            let exact_ok = match case {
                Int64Case::Signed { nodata, .. } => attr_val.as_ref().and_then(|v| v.as_i64()) == Some(nodata),
                Int64Case::Unsigned { nodata, .. } => attr_val.as_ref().and_then(|v| v.as_u64()) == Some(nodata),
            };
            if !exact_ok {
                write_failures.push(format!("write_raster_dataset({}): _FillValue={attr_val:?}", case.label()));
            }

            let dst_grp = dir.path().join(format!("w_grp_{}.nc", case.label()));
            terrio::write_netcdf_groups(&[("/g", &ds)], dst_grp.to_str().unwrap(), &opts).unwrap();
            let md_grp = terrio::multidim::open(dst_grp.to_str().unwrap()).unwrap();
            let arr_grp = md_grp.root.arrays_recursive().into_iter().find(|a| a.info.name == "Band1").unwrap();
            let grp_val = arr_grp.info.attributes.get("_FillValue").cloned();
            let grp_ok = match case {
                Int64Case::Signed { nodata, .. } => grp_val.as_ref().and_then(|v| v.as_i64()) == Some(nodata),
                Int64Case::Unsigned { nodata, .. } => grp_val.as_ref().and_then(|v| v.as_u64()) == Some(nodata),
            };
            if !grp_ok {
                write_failures.push(format!("write_netcdf_groups({}): _FillValue={grp_val:?}", case.label()));
            }

            let dst_lazy = dir.path().join(format!("w_lazy_{}.nc", case.label()));
            lazy.write(dst_lazy.to_str().unwrap(), &opts).unwrap();
            let (lazy_val, _) = inspect_nc_fill_attr(&dst_lazy, "_FillValue");
            let lazy_ok = match case {
                Int64Case::Signed { nodata, .. } => lazy_val.as_ref().and_then(|v| v.as_i64()) == Some(nodata),
                Int64Case::Unsigned { nodata, .. } => lazy_val.as_ref().and_then(|v| v.as_u64()) == Some(nodata),
            };
            if !lazy_ok {
                write_failures.push(format!("LazyRaster::write({}): _FillValue={lazy_val:?}", case.label()));
            }
        }

        // Baseline: NetcdfSource lacks band_integer_nodata, so all 5 cases fail mask distinction.
        assert_eq!(mask_failures.len(), ALL_CASES.len(), "unexpected mask passes: {mask_failures:?}");
        // Baseline: netcdf_write encodes explicit nodata via f64, losing precision on all 5 cases.
        assert_eq!(write_failures.len(), ALL_CASES.len() * 3, "unexpected write passes: {write_failures:?}");
    }

    #[test]
    fn netcdf_writer_without_nodata_emits_exact_default_fill_value() {
        // When has_nodata = false, netcdf_write emits exact NC_FILL_INT64 / NC_FILL_UINT64 bytes.
        let dir = tempfile::tempdir().unwrap();
        for case in [ALL_CASES[0], ALL_CASES[1]] {
            let ds = case.dataset(false, RasterDriver::NetCDF);
            let dst = dir.path().join(format!("no_nd_{}.nc", case.label()));
            let opts = RasterWriteOptions {
                driver: Some(RasterDriver::NetCDF),
                creation_options: vec![("FORMAT".into(), "NC4".into())],
                ..Default::default()
            };
            terrio::write_raster_dataset(&ds, dst.to_str().unwrap(), &opts).unwrap();
            let (attr_val, attr_dt) = inspect_nc_fill_attr(&dst, "_FillValue");
            assert_eq!(attr_dt, Some(case.data_type()));
            match case {
                Int64Case::Signed { nodata, .. } => assert_eq!(attr_val.and_then(|v| v.as_i64()), Some(nodata)),
                Int64Case::Unsigned { nodata, .. } => assert_eq!(attr_val.and_then(|v| v.as_u64()), Some(nodata)),
            }
        }
    }

    #[test]
    #[ignore = "netCDF reader/mask/writer go through f64 (attr_f64 and encode_value), collapsing -9223372036854775806i64, 18446744073709551614u64, and 2^53+1 — fails with: cargo test -p terrio --test exact_integer_nodata netcdf_exact_roundtrip_target -- --ignored"]
    fn netcdf_exact_roundtrip_target() {
        let dir = tempfile::tempdir().unwrap();
        for case in ALL_CASES {
            for fill_attr in [NcFillAttr::FillValue, NcFillAttr::MissingValue, NcFillAttr::ImplicitDefault] {
                if matches!(fill_attr, NcFillAttr::ImplicitDefault) && !matches!(case.label(), "nc_fill_i64" | "nc_fill_u64") {
                    continue;
                }
                let src = dir.path().join(format!("src_{}.nc", case.label()));
                write_nc4_fixture(&src, case, fill_attr);
                let mut lazy = terrio::open_raster_lazy(src.to_str().unwrap()).unwrap();
                assert_lazy_read_and_masks(&mut lazy, case, "netcdf");

                let dst = dir.path().join(format!("dst_{}.nc", case.label()));
                let opts = RasterWriteOptions {
                    driver: Some(RasterDriver::NetCDF),
                    creation_options: vec![("FORMAT".into(), "NC4".into())],
                    ..Default::default()
                };
                lazy.write(dst.to_str().unwrap(), &opts).unwrap();
                let (attr_val, _) = inspect_nc_fill_attr(&dst, "_FillValue");
                match case {
                    Int64Case::Signed { nodata, .. } => assert_eq!(attr_val.and_then(|v| v.as_i64()), Some(nodata)),
                    Int64Case::Unsigned { nodata, .. } => assert_eq!(attr_val.and_then(|v| v.as_u64()), Some(nodata)),
                }
                let mut reopened = terrio::open_raster_lazy(dst.to_str().unwrap()).unwrap();
                assert_lazy_read_and_masks(&mut reopened, case, "netcdf reopened");
            }
        }
    }
}

// ============================================================================
// Zarr (v2 and v3)
// ============================================================================

#[cfg(feature = "zarr")]
mod zarr_tests {
    use super::*;
    use serde_json::{Value, json};
    use std::path::Path;
    use terrio::ZarrWriter;

    fn zarr_fill_json(case: Int64Case) -> Value {
        match case {
            Int64Case::Signed { nodata, .. } => json!(nodata),
            Int64Case::Unsigned { nodata, .. } => json!(nodata),
        }
    }

    fn write_zarr_fixture(dir: &Path, case: Int64Case, v3: bool, chunked_missing: bool) -> Vec<(String, Vec<u8>)> {
        let dtype_v2 = match case.data_type() {
            DataType::I64 => "<i8",
            DataType::U64 => "<u8",
            _ => unreachable!(),
        };
        let dtype_v3 = case.data_type().as_str();
        let chunks = if chunked_missing { [1usize, 2usize] } else { [1, 4] };
        let fill = zarr_fill_json(case);

        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        if v3 {
            files.push(("zarr.json".into(), serde_json::to_vec(&json!({"zarr_format": 3, "node_type": "group"})).unwrap()));
            let arr_meta = json!({
                "zarr_format": 3,
                "node_type": "array",
                "shape": [1, 4],
                "data_type": dtype_v3,
                "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": chunks}},
                "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
                "fill_value": fill,
                "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
                "dimension_names": ["Y", "X"]
            });
            files.push(("band/zarr.json".into(), serde_json::to_vec(&arr_meta).unwrap()));
        } else {
            files.push((".zgroup".into(), serde_json::to_vec(&json!({"zarr_format": 2})).unwrap()));
            let zarray = json!({
                "zarr_format": 2,
                "shape": [1, 4],
                "chunks": chunks,
                "dtype": dtype_v2,
                "compressor": null,
                "fill_value": fill,
                "order": "C",
                "filters": null
            });
            files.push(("band/.zarray".into(), serde_json::to_vec(&zarray).unwrap()));
            files.push(("band/.zattrs".into(), serde_json::to_vec(&json!({"_ARRAY_DIMENSIONS": ["Y", "X"]})).unwrap()));
        }

        let pixels = if chunked_missing { case.chunked_four_pixels() } else { case.four_pixels() };
        let raw_bytes: Vec<u8> = match pixels {
            RasterData::I64(v) => v.into_iter().flat_map(i64::to_le_bytes).collect(),
            RasterData::U64(v) => v.into_iter().flat_map(u64::to_le_bytes).collect(),
            _ => unreachable!(),
        };
        let chunk0_len = chunks[1] * 8;
        let chunk_key = if v3 { "band/c/0/0" } else { "band/0.0" };
        files.push((chunk_key.into(), raw_bytes[..chunk0_len].to_vec()));
        // When `chunked_missing` is true, omit chunk (0, 1) so the reader synthesizes it from fill_value.

        for (rel, bytes) in &files {
            let p = dir.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, bytes).unwrap();
        }
        files
    }

    fn read_written_zarr_fill_value(store: &Path, v3: bool) -> Value {
        let name = store.file_stem().unwrap().to_str().unwrap();
        let meta_path = if v3 { store.join(name).join("zarr.json") } else { store.join(name).join(".zarray") };
        let v: Value = serde_json::from_slice(&std::fs::read(meta_path).unwrap()).unwrap();
        v["fill_value"].clone()
    }

    #[test]
    fn zarr_reader_preserves_present_chunk_pixels_but_corrupts_missing_chunk_and_masks() {
        let dir = tempfile::tempdir().unwrap();
        let mut mask_failures = Vec::new();
        let mut missing_chunk_failures = Vec::new();

        for v3 in [false, true] {
            let ver = if v3 { "v3" } else { "v2" };
            for case in ALL_CASES {
                // 1. Present chunk: materialized & lazy readers preserve exact pixel integers.
                let store = dir.path().join(format!("present_{ver}_{}.zarr", case.label()));
                let mem_files = write_zarr_fixture(&store, case, v3, false);
                let store_str = store.to_str().unwrap();

                let ds_open = terrio::open_raster(store_str).unwrap();
                let ds_mem = terrio::memory::open_zarr_store(mem_files).unwrap();
                let mut lazy = terrio::open_raster_lazy(store_str).unwrap();
                let mut lazy_win = terrio::open_raster_by_window(store_str).expect("Zarr supports lazy window open");
                let lazy_or_whole = terrio::open_raster_lazy_or_whole(store_str).unwrap().into_lazy();

                case.assert_four_pixels(&ds_open.raster.data, &format!("zarr {ver} open_raster"));
                case.assert_four_pixels(&ds_mem.raster.data, &format!("zarr {ver} open_zarr_store"));
                case.assert_four_pixels(&lazy.read().unwrap().raster.data, &format!("zarr {ver} lazy.read"));
                case.assert_four_pixels(
                    &lazy_win.read_window(Window::full(4, 1), &WindowOptions::default()).unwrap().raster.data,
                    &format!("zarr {ver} lazy_win.read_window"),
                );
                assert!(lazy_or_whole.reads_by_window());
                assert!(!lazy.has_mask(), "zarr {ver}: explicit mask is false");
                assert_eq!(lazy.read_mask(Window::full(4, 1), None).unwrap(), None);

                let mask = lazy.read_band_mask(1, Window::full(4, 1), None).unwrap();
                if mask != [0, 255, 0, 255] {
                    mask_failures.push(format!("{ver}({}): mask={mask:?}", case.label()));
                }

                // 2. Missing chunk: fill_bytes encodes from parsed f64!
                let miss_store = dir.path().join(format!("missing_{ver}_{}.zarr", case.label()));
                write_zarr_fixture(&miss_store, case, v3, true);
                let ds_miss = terrio::open_raster(miss_store.to_str().unwrap()).unwrap();
                if !raster_data_eq(&ds_miss.raster.data, &case.chunked_four_pixels()) {
                    missing_chunk_failures.push(format!("{ver}({}): {:?}", case.label(), ds_miss.raster.data));
                }
            }
        }

        // Baseline: ZarrSource lacks band_integer_nodata and parse_fill uses f64.
        assert_eq!(mask_failures.len(), ALL_CASES.len() * 2, "unexpected mask passes: {mask_failures:?}");
        assert_eq!(missing_chunk_failures.len(), ALL_CASES.len() * 2, "unexpected missing-chunk passes: {missing_chunk_failures:?}");
    }

    #[test]
    fn zarr_writers_baseline_round_trip_failures() {
        let dir = tempfile::tempdir().unwrap();
        let mut write_failures = Vec::new();

        for v3 in [false, true] {
            let (ver, fmt_opt) = if v3 { ("v3", "ZARR_V3") } else { ("v2", "ZARR_V2") };
            for case in ALL_CASES {
                let src_store = dir.path().join(format!("src_{ver}_{}.zarr", case.label()));
                write_zarr_fixture(&src_store, case, v3, false);
                let ds = terrio::open_raster(src_store.to_str().unwrap()).unwrap();
                let mut lazy = terrio::open_raster_lazy(src_store.to_str().unwrap()).unwrap();

                let opts = RasterWriteOptions {
                    driver: Some(RasterDriver::Zarr),
                    creation_options: vec![("FORMAT".into(), fmt_opt.into())],
                    ..Default::default()
                };

                // 1. write_raster_dataset
                let dst_ds = dir.path().join(format!("w_ds_{ver}_{}.zarr", case.label()));
                terrio::write_raster_dataset(&ds, dst_ds.to_str().unwrap(), &opts).unwrap();
                let fv_ds = read_written_zarr_fill_value(&dst_ds, v3);
                if fv_ds != zarr_fill_json(case) {
                    write_failures.push(format!("write_raster_dataset({ver}, {}): fill_value={fv_ds}", case.label()));
                }

                // 2. LazyRaster::write
                let dst_lazy = dir.path().join(format!("w_lazy_{ver}_{}.zarr", case.label()));
                lazy.write(dst_lazy.to_str().unwrap(), &opts).unwrap();
                let fv_lazy = read_written_zarr_fill_value(&dst_lazy, v3);
                if fv_lazy != zarr_fill_json(case) {
                    write_failures.push(format!("LazyRaster::write({ver}, {}): fill_value={fv_lazy}", case.label()));
                }

                // 3. ZarrWriter::create
                let dst_zw = dir.path().join(format!("w_zw_{ver}_{}.zarr", case.label()));
                let zw = ZarrWriter::create(dst_zw.to_str().unwrap(), &ds, &opts).unwrap();
                zw.write_block([0, 0, 0], [1, 1, 4], &ds.raster.data).unwrap();
                zw.finish().unwrap();
                let fv_zw = read_written_zarr_fill_value(&dst_zw, v3);
                if fv_zw != zarr_fill_json(case) {
                    write_failures.push(format!("ZarrWriter({ver}, {}): fill_value={fv_zw}", case.label()));
                }

                // 4. memory::write_raster_bytes (zipped Zarr)
                let mem_zip = terrio::memory::write_raster_bytes(&ds, "out.zarr", &opts).unwrap();
                assert!(!mem_zip.is_empty(), "memory::write_raster_bytes produces zipped Zarr");
            }
        }

        // Baseline: Zarr write_store / fill_json / fill_bytes encode from f64.
        assert_eq!(write_failures.len(), ALL_CASES.len() * 2 * 3, "unexpected Zarr write passes: {write_failures:?}");
    }

    #[test]
    #[ignore = "Zarr reader/mask/missing-chunk/writer pass fill_value through f64, corrupting -9223372036854775806i64, 18446744073709551614u64, and 2^53+1 — fails with: cargo test -p terrio --test exact_integer_nodata zarr_exact_roundtrip_target -- --ignored"]
    fn zarr_exact_roundtrip_target() {
        let dir = tempfile::tempdir().unwrap();
        for v3 in [false, true] {
            let (ver, fmt_opt) = if v3 { ("v3", "ZARR_V3") } else { ("v2", "ZARR_V2") };
            for case in ALL_CASES {
                let src = dir.path().join(format!("src_{ver}_{}.zarr", case.label()));
                write_zarr_fixture(&src, case, v3, false);
                let mut lazy = terrio::open_raster_lazy(src.to_str().unwrap()).unwrap();
                assert_lazy_read_and_masks(&mut lazy, case, &format!("zarr {ver}"));

                let miss_src = dir.path().join(format!("miss_{ver}_{}.zarr", case.label()));
                write_zarr_fixture(&miss_src, case, v3, true);
                let ds_miss = terrio::open_raster(miss_src.to_str().unwrap()).unwrap();
                assert!(raster_data_eq(&ds_miss.raster.data, &case.chunked_four_pixels()));

                let dst = dir.path().join(format!("dst_{ver}_{}.zarr", case.label()));
                let opts = RasterWriteOptions {
                    driver: Some(RasterDriver::Zarr),
                    creation_options: vec![("FORMAT".into(), fmt_opt.into())],
                    ..Default::default()
                };
                lazy.write(dst.to_str().unwrap(), &opts).unwrap();
                assert_eq!(read_written_zarr_fill_value(&dst, v3), zarr_fill_json(case));
                let mut reopened = terrio::open_raster_lazy(dst.to_str().unwrap()).unwrap();
                assert_lazy_read_and_masks(&mut reopened, case, &format!("zarr {ver} reopened"));
            }
        }
    }
}
