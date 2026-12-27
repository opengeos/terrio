// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Integration tests for exact 64-bit integer nodata round trips across GeoTIFF/COG,
//! netCDF, and Zarr for values whose `f64` projection collides with a valid adjacent integer:
//! `-9223372036854775806i64` (`NC_FILL_INT64`), `18446744073709551614u64` (`NC_FILL_UINT64`),
//! and `±(2^53 + 1)`.
//!
//! Verifies reader, mask (explicit vs synthesized), persisted metadata, and writer round trips
//! across materialized, lazy, in-memory, and cross-format routes.

use std::io::Cursor;
use terrio::formats::RasterDriver;
use terrio::ops::Resampling;
use terrio::ops::overview::OverviewSelection;
use terrio::raster::RasterData;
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
        // `open_whole` materializes the raster while preserving exact integer nodata and masks.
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
fn geotiff_materialized_paths_preserve_exact_masks() {
    let dir = tempfile::tempdir().unwrap();
    for case in ALL_CASES {
        let bytes = build_tiff_with_exact_nodata(case, false);
        let path = dir.path().join(format!("{}.tif", case.label()));
        std::fs::write(&path, &bytes).unwrap();
        let path_str = path.to_str().unwrap();

        let ds = terrio::open_raster(path_str).unwrap();
        let f64_vals = ds.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
        assert!(f64_vals[0].is_nan(), "{}: pixel 0 should be NaN", case.label());
        assert_eq!(f64_vals[1], case.adjacent_f64(), "{}: adjacent pixel 1", case.label());
        assert!(f64_vals[2].is_nan(), "{}: pixel 2 should be NaN", case.label());
        assert_eq!(f64_vals[3], 10.0, "{}: pixel 3", case.label());

        let mut whole = LazyRaster::open_whole(path_str).unwrap();
        assert_eq!(whole.read_band_mask(1, Window::full(4, 1), None).unwrap(), [0, 255, 0, 255]);
        assert_lazy_read_and_masks(&mut whole, case, "geotiff open_whole");

        let mut whole_fn = match terrio::open_whole(path_str).unwrap() {
            WholeDataset::Raster(r) => *r,
            _ => panic!("expected raster"),
        };
        assert_lazy_read_and_masks(&mut whole_fn, case, "geotiff terrio::open_whole");

        let mut mem_whole = terrio::memory::open_raster_whole_bytes(bytes, "whole.tif").unwrap();
        assert_lazy_read_and_masks(&mut mem_whole, case, "geotiff open_raster_whole_bytes");
    }
}

#[test]
fn geotiff_writers_preserve_exact_integer_nodata_round_trip() {
    let dir = tempfile::tempdir().unwrap();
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
            assert_eq!(read_tiff_gdal_nodata_tag(&written_bytes).as_deref(), Some(case.nodata_str().as_str()));
            assert!(!dir.path().join(format!("lazy_{}.{ext}.aux.xml", case.label())).exists());
            let mut reopened = terrio::open_raster_lazy(dst.to_str().unwrap()).unwrap();
            assert_lazy_read_and_masks(&mut reopened, case, &format!("geotiff LazyRaster::write({driver:?})"));
        }

        // 2. Materialized open_raster -> write_raster_dataset (GTiff & COG) / memory::write_raster_bytes / GeoTiffWriter
        let ds = terrio::open_raster(src_path.to_str().unwrap()).unwrap();
        for (ext, driver) in [("tif", RasterDriver::GTiff), ("cog.tif", RasterDriver::Cog)] {
            let dst_ds = dir.path().join(format!("ds_{}.{ext}", case.label()));
            let opts = RasterWriteOptions { driver: Some(driver), ..Default::default() };
            terrio::write_raster_dataset(&ds, dst_ds.to_str().unwrap(), &opts).unwrap();
            let written = std::fs::read(&dst_ds).unwrap();
            assert_eq!(read_tiff_gdal_nodata_tag(&written).as_deref(), Some(case.nodata_str().as_str()));
            assert!(!dir.path().join(format!("ds_{}.{ext}.aux.xml", case.label())).exists());
            let mut reopened_ds = terrio::open_raster_lazy(dst_ds.to_str().unwrap()).unwrap();
            assert_lazy_read_and_masks(&mut reopened_ds, case, &format!("geotiff write_raster_dataset({driver:?})"));
        }

        let mem_bytes = terrio::memory::write_raster_bytes(&ds, "out.tif", &RasterWriteOptions::default()).unwrap();
        assert_eq!(read_tiff_gdal_nodata_tag(&mem_bytes).as_deref(), Some(case.nodata_str().as_str()));
        let mut reopened_mem = LazyRaster::from_tiff_bytes(mem_bytes).unwrap().unwrap();
        assert_lazy_read_and_masks(&mut reopened_mem, case, "geotiff write_raster_bytes");

        for (ext, driver) in [("tif", RasterDriver::GTiff), ("cog.tif", RasterDriver::Cog)] {
            let dst_gw = dir.path().join(format!("gw_{}.{ext}", case.label()));
            let opts = RasterWriteOptions { driver: Some(driver), ..Default::default() };
            let mut gw = GeoTiffWriter::create(dst_gw.to_str().unwrap(), &ds, &opts).unwrap();
            gw.write_rows(&ds.raster.data, 1, None).unwrap();
            gw.finish().unwrap();
            assert_eq!(read_tiff_gdal_nodata_tag(&std::fs::read(&dst_gw).unwrap()).as_deref(), Some(case.nodata_str().as_str()));
            let mut reopened_gw = terrio::open_raster_lazy(dst_gw.to_str().unwrap()).unwrap();
            assert_lazy_read_and_masks(&mut reopened_gw, case, &format!("geotiff GeoTiffWriter({driver:?})"));
        }

        // `write_raster(&ds.raster, ...)` takes only `&Raster` (whose `nodata` is `f64`), so it
        // still formats from the projected `f64`.
        let dst_r = dir.path().join(format!("raster_{}.tif", case.label()));
        terrio::write_raster(&ds.raster, dst_r.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        let tag_r = read_tiff_gdal_nodata_tag(&std::fs::read(&dst_r).unwrap());
        assert_ne!(tag_r.as_deref(), Some(case.nodata_str().as_str()));
    }
}

#[test]
fn geotiff_pam_and_explicit_mask_precedence_with_exact_integer_nodata() {
    let dir = tempfile::tempdir().unwrap();
    let case = Int64Case::Unsigned { label: "pos_2p53_plus_1_u64", nodata: TWO_53_PLUS_1_U64, adjacent: TWO_53_U64 };
    let bytes = build_tiff_with_exact_nodata(case, false);
    let path = dir.path().join("override.tif");
    std::fs::write(&path, &bytes).unwrap();
    let path_str = path.to_str().unwrap();

    // PAM sidecar overrides band 1 to 2^53 (same f64 projection as 2^53 + 1!): both materialized
    // and lazy paths must mask pixel 1 (2^53) instead of pixel 0/2 (2^53 + 1).
    let pam = format!("<PAMDataset><PAMRasterBand band=\"1\"><NoDataValue>{TWO_53_U64}</NoDataValue></PAMRasterBand></PAMDataset>");
    std::fs::write(format!("{path_str}.aux.xml"), pam).unwrap();
    let ds = terrio::open_raster(path_str).unwrap();
    let f64_ds = ds.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
    assert!(!f64_ds[0].is_nan() && f64_ds[1].is_nan() && !f64_ds[2].is_nan() && f64_ds[3] == 10.0);
    let mut whole = LazyRaster::open_whole(path_str).unwrap();
    assert_eq!(whole.read_band_mask(1, Window::full(4, 1), None).unwrap(), [255, 0, 255, 255]);

    // Explicit per-dataset mask takes precedence over both TIFF nodata and PAM nodata.
    {
        use tiff::encoder::{TiffEncoder, colortype};
        use tiff::tags::Tag;
        let mut enc = TiffEncoder::new(std::fs::File::create(format!("{path_str}.msk")).unwrap()).unwrap();
        let mut mask = enc.new_image::<colortype::Gray8>(4, 1).unwrap();
        mask.encoder()
            .write_tag(Tag::Unknown(42112), "<GDALMetadata><Item name=\"INTERNAL_MASK_FLAGS_1\">2</Item></GDALMetadata>")
            .unwrap();
        mask.write_data(&[255u8, 255, 0, 255]).unwrap();
    }
    let mut whole_masked = LazyRaster::open_whole(path_str).unwrap();
    assert!(whole_masked.has_mask());
    assert_eq!(whole_masked.read_band_mask(1, Window::full(4, 1), None).unwrap(), [255, 255, 0, 255]);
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
    fn netcdf_synthesized_masks_and_writers_preserve_exact_values() {
        let dir = tempfile::tempdir().unwrap();

        for case in ALL_CASES {
            let path = dir.path().join(format!("src_{}.nc", case.label()));
            write_nc4_fixture(&path, case, NcFillAttr::FillValue);
            let mut lazy = terrio::open_raster_lazy(path.to_str().unwrap()).unwrap();
            assert_eq!(
                lazy.read_band_mask(1, Window::full(4, 1), None).unwrap(),
                [0, 255, 0, 255],
                "netCDF reader mask ({})",
                case.label()
            );

            // Write via write_raster_dataset, write_netcdf_groups, LazyRaster::write, and memory::write_raster_bytes.
            let ds = terrio::open_raster(path.to_str().unwrap()).unwrap();
            let opts = RasterWriteOptions {
                driver: Some(RasterDriver::NetCDF),
                creation_options: vec![("FORMAT".into(), "NC4".into())],
                ..Default::default()
            };
            let dst_ds = dir.path().join(format!("w_ds_{}.nc", case.label()));
            terrio::write_raster_dataset(&ds, dst_ds.to_str().unwrap(), &opts).unwrap();
            let (attr_val, attr_dt) = inspect_nc_fill_attr(&dst_ds, "_FillValue");
            assert_eq!(attr_dt, Some(case.data_type()));
            match case {
                Int64Case::Signed { nodata, .. } => assert_eq!(attr_val.as_ref().and_then(|v| v.as_i64()), Some(nodata)),
                Int64Case::Unsigned { nodata, .. } => assert_eq!(attr_val.as_ref().and_then(|v| v.as_u64()), Some(nodata)),
            }
            assert_lazy_read_and_masks(
                &mut terrio::open_raster_lazy(dst_ds.to_str().unwrap()).unwrap(),
                case,
                "netcdf write_raster_dataset",
            );

            let dst_grp = dir.path().join(format!("w_grp_{}.nc", case.label()));
            terrio::write_netcdf_groups(&[("/g", &ds)], dst_grp.to_str().unwrap(), &opts).unwrap();
            let md_grp = terrio::multidim::open(dst_grp.to_str().unwrap()).unwrap();
            let arr_grp = md_grp.root.arrays_recursive().into_iter().find(|a| a.info.name == "Band1").unwrap();
            let grp_val = arr_grp.info.attributes.get("_FillValue").cloned();
            match case {
                Int64Case::Signed { nodata, .. } => assert_eq!(grp_val.as_ref().and_then(|v| v.as_i64()), Some(nodata)),
                Int64Case::Unsigned { nodata, .. } => assert_eq!(grp_val.as_ref().and_then(|v| v.as_u64()), Some(nodata)),
            }

            let dst_lazy = dir.path().join(format!("w_lazy_{}.nc", case.label()));
            lazy.write(dst_lazy.to_str().unwrap(), &opts).unwrap();
            let (lazy_val, lazy_dt) = inspect_nc_fill_attr(&dst_lazy, "_FillValue");
            assert_eq!(lazy_dt, Some(case.data_type()));
            match case {
                Int64Case::Signed { nodata, .. } => assert_eq!(lazy_val.as_ref().and_then(|v| v.as_i64()), Some(nodata)),
                Int64Case::Unsigned { nodata, .. } => assert_eq!(lazy_val.as_ref().and_then(|v| v.as_u64()), Some(nodata)),
            }
            assert_lazy_read_and_masks(
                &mut terrio::open_raster_lazy(dst_lazy.to_str().unwrap()).unwrap(),
                case,
                "netcdf LazyRaster::write",
            );

            let mem_bytes = terrio::memory::write_raster_bytes(&ds, "mem.nc", &opts).unwrap();
            let mem_reopened = terrio::memory::open_raster_bytes(mem_bytes, "mem.nc").unwrap();
            case.assert_four_pixels(&mem_reopened.raster.data, "netcdf write_raster_bytes");
            assert_lazy_read_and_masks(&mut LazyRaster::from(mem_reopened), case, "netcdf write_raster_bytes");
        }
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
    fn netcdf_writers_preserve_exact_integer_fill_values_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        for case in ALL_CASES {
            for (fill_attr, fill_name) in
                [(NcFillAttr::FillValue, "fill"), (NcFillAttr::MissingValue, "missing"), (NcFillAttr::ImplicitDefault, "implicit")]
            {
                if matches!(fill_attr, NcFillAttr::ImplicitDefault) && !matches!(case.label(), "nc_fill_i64" | "nc_fill_u64") {
                    continue;
                }
                let src = dir.path().join(format!("src_{fill_name}_{}.nc", case.label()));
                write_nc4_fixture(&src, case, fill_attr);
                let mut lazy = terrio::open_raster_lazy(src.to_str().unwrap()).unwrap();
                assert_lazy_read_and_masks(&mut lazy, case, &format!("netcdf {fill_name}"));

                let dst = dir.path().join(format!("dst_{fill_name}_{}.nc", case.label()));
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
    fn zarr_reader_preserves_present_and_missing_chunks_and_exact_masks() {
        let dir = tempfile::tempdir().unwrap();

        for v3 in [false, true] {
            let ver = if v3 { "v3" } else { "v2" };
            for case in ALL_CASES {
                // 1. Present chunk: materialized & lazy readers preserve exact pixel integers and masks.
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
                assert_eq!(
                    lazy.read_band_mask(1, Window::full(4, 1), None).unwrap(),
                    [0, 255, 0, 255],
                    "zarr {ver} ({}) mask",
                    case.label()
                );

                // 2. Missing chunk: fill_bytes synthesizes exact 64-bit integer fill and mask.
                let miss_store = dir.path().join(format!("missing_{ver}_{}.zarr", case.label()));
                write_zarr_fixture(&miss_store, case, v3, true);
                let ds_miss = terrio::open_raster(miss_store.to_str().unwrap()).unwrap();
                assert!(
                    raster_data_eq(&ds_miss.raster.data, &case.chunked_four_pixels()),
                    "zarr {ver} ({}) missing chunk pixels: {:?}",
                    case.label(),
                    ds_miss.raster.data
                );
                let mut lazy_miss = terrio::open_raster_lazy(miss_store.to_str().unwrap()).unwrap();
                assert_eq!(
                    lazy_miss.read_band_mask(1, Window::full(4, 1), None).unwrap(),
                    [0, 255, 0, 0],
                    "zarr {ver} ({}) missing chunk mask",
                    case.label()
                );
            }
        }
    }

    #[test]
    fn zarr_writers_preserve_exact_fill_value_and_masks() {
        let dir = tempfile::tempdir().unwrap();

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
                assert_eq!(read_written_zarr_fill_value(&dst_ds, v3), zarr_fill_json(case));
                assert_lazy_read_and_masks(
                    &mut terrio::open_raster_lazy(dst_ds.to_str().unwrap()).unwrap(),
                    case,
                    "zarr write_raster_dataset",
                );

                // 2. LazyRaster::write
                let dst_lazy = dir.path().join(format!("w_lazy_{ver}_{}.zarr", case.label()));
                lazy.write(dst_lazy.to_str().unwrap(), &opts).unwrap();
                assert_eq!(read_written_zarr_fill_value(&dst_lazy, v3), zarr_fill_json(case));
                assert_lazy_read_and_masks(
                    &mut terrio::open_raster_lazy(dst_lazy.to_str().unwrap()).unwrap(),
                    case,
                    "zarr LazyRaster::write",
                );

                // 3. ZarrWriter::create
                let dst_zw = dir.path().join(format!("w_zw_{ver}_{}.zarr", case.label()));
                let zw = ZarrWriter::create(dst_zw.to_str().unwrap(), &ds, &opts).unwrap();
                zw.write_block([0, 0, 0], [1, 1, 4], &ds.raster.data).unwrap();
                zw.finish().unwrap();
                assert_eq!(read_written_zarr_fill_value(&dst_zw, v3), zarr_fill_json(case));
                assert_lazy_read_and_masks(&mut terrio::open_raster_lazy(dst_zw.to_str().unwrap()).unwrap(), case, "zarr ZarrWriter");

                // 4. memory::write_raster_bytes (zipped Zarr)
                let mem_zip = terrio::memory::write_raster_bytes(&ds, "out.zarr", &opts).unwrap();
                let mut zip = zip::ZipArchive::new(Cursor::new(mem_zip)).unwrap();
                let mut files = Vec::with_capacity(zip.len());
                for i in 0..zip.len() {
                    let mut entry = zip.by_index(i).unwrap();
                    let name = entry.name().unwrap().to_string();
                    let mut bytes = Vec::new();
                    std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
                    files.push((name, bytes));
                }
                let meta_key = if v3 { "out.zarr/out/zarr.json" } else { "out.zarr/out/.zarray" };
                let (_, meta_bytes) = files.iter().find(|(n, _)| n == meta_key).unwrap();
                let meta_json: Value = serde_json::from_slice(meta_bytes).unwrap();
                assert_eq!(meta_json["fill_value"], zarr_fill_json(case));
                let mem_ds = terrio::memory::open_zarr_store(files).unwrap();
                assert_lazy_read_and_masks(&mut LazyRaster::from(mem_ds), case, "zarr write_raster_bytes");
            }
        }
    }

    #[test]
    fn zarr_writers_preserve_exact_integer_fill_values_round_trip() {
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

// ============================================================================
// Cross-format integrated round trips (GeoTIFF -> netCDF -> Zarr v2/v3 -> COG)
// ============================================================================

#[cfg(all(feature = "netcdf-hdf5", feature = "zarr"))]
#[test]
fn cross_format_exact_integer_nodata_round_trips() {
    use serde_json::{Value, json};

    let dir = tempfile::tempdir().unwrap();
    for case in ALL_CASES {
        let label = case.label();
        let expected_json = match case {
            Int64Case::Signed { nodata, .. } => json!(nodata),
            Int64Case::Unsigned { nodata, .. } => json!(nodata),
        };

        let tif_src = dir.path().join(format!("{label}_src.tif"));
        std::fs::write(&tif_src, build_tiff_with_exact_nodata(case, false)).unwrap();

        // Lazy chain: GeoTIFF -> netCDF (NC4) -> Zarr v2 -> Zarr v3 -> COG
        let nc_path = dir.path().join(format!("{label}_lazy.nc"));
        let z2_path = dir.path().join(format!("{label}_lazy_v2.zarr"));
        let z3_path = dir.path().join(format!("{label}_lazy_v3.zarr"));
        let cog_path = dir.path().join(format!("{label}_lazy.cog.tif"));

        let mut lazy_tif = terrio::open_raster_lazy(tif_src.to_str().unwrap()).unwrap();
        lazy_tif
            .write(
                nc_path.to_str().unwrap(),
                &RasterWriteOptions {
                    driver: Some(RasterDriver::NetCDF),
                    creation_options: vec![("FORMAT".into(), "NC4".into())],
                    ..Default::default()
                },
            )
            .unwrap();
        let md = terrio::multidim::open(nc_path.to_str().unwrap()).unwrap();
        let nc_arr = md.root.arrays_recursive().into_iter().find(|a| a.info.name == "Band1").unwrap();
        assert_eq!(nc_arr.info.attributes.get("_FillValue"), Some(&expected_json));

        let mut lazy_nc = terrio::open_raster_lazy(nc_path.to_str().unwrap()).unwrap();
        assert_lazy_read_and_masks(&mut lazy_nc, case, "cross-format lazy netcdf");
        lazy_nc
            .write(
                z2_path.to_str().unwrap(),
                &RasterWriteOptions {
                    driver: Some(RasterDriver::Zarr),
                    creation_options: vec![("FORMAT".into(), "ZARR_V2".into())],
                    ..Default::default()
                },
            )
            .unwrap();
        let z2_meta: Value = serde_json::from_slice(&std::fs::read(z2_path.join(format!("{label}_lazy_v2/.zarray"))).unwrap()).unwrap();
        assert_eq!(z2_meta["fill_value"], expected_json);

        let mut lazy_z2 = terrio::open_raster_lazy(z2_path.to_str().unwrap()).unwrap();
        assert_lazy_read_and_masks(&mut lazy_z2, case, "cross-format lazy zarr v2");
        lazy_z2
            .write(
                z3_path.to_str().unwrap(),
                &RasterWriteOptions {
                    driver: Some(RasterDriver::Zarr),
                    creation_options: vec![("FORMAT".into(), "ZARR_V3".into())],
                    ..Default::default()
                },
            )
            .unwrap();
        let z3_meta: Value = serde_json::from_slice(&std::fs::read(z3_path.join(format!("{label}_lazy_v3/zarr.json"))).unwrap()).unwrap();
        assert_eq!(z3_meta["fill_value"], expected_json);

        let mut lazy_z3 = terrio::open_raster_lazy(z3_path.to_str().unwrap()).unwrap();
        assert_lazy_read_and_masks(&mut lazy_z3, case, "cross-format lazy zarr v3");
        lazy_z3.write(cog_path.to_str().unwrap(), &RasterWriteOptions { driver: Some(RasterDriver::Cog), ..Default::default() }).unwrap();
        assert_eq!(read_tiff_gdal_nodata_tag(&std::fs::read(&cog_path).unwrap()).as_deref(), Some(case.nodata_str().as_str()));
        assert_lazy_read_and_masks(&mut terrio::open_raster_lazy(cog_path.to_str().unwrap()).unwrap(), case, "cross-format lazy cog");

        // Materialized chain: GeoTIFF -> Zarr v3 -> netCDF (NC4) -> GeoTIFF
        let mat_z3 = dir.path().join(format!("{label}_mat_v3.zarr"));
        let mat_nc = dir.path().join(format!("{label}_mat.nc"));
        let mat_tif = dir.path().join(format!("{label}_mat.tif"));

        let ds_tif = terrio::open_raster(tif_src.to_str().unwrap()).unwrap();
        terrio::write_raster_dataset(
            &ds_tif,
            mat_z3.to_str().unwrap(),
            &RasterWriteOptions {
                driver: Some(RasterDriver::Zarr),
                creation_options: vec![("FORMAT".into(), "ZARR_V3".into())],
                ..Default::default()
            },
        )
        .unwrap();
        let ds_z3 = terrio::open_raster(mat_z3.to_str().unwrap()).unwrap();
        terrio::write_raster_dataset(
            &ds_z3,
            mat_nc.to_str().unwrap(),
            &RasterWriteOptions {
                driver: Some(RasterDriver::NetCDF),
                creation_options: vec![("FORMAT".into(), "NC4".into())],
                ..Default::default()
            },
        )
        .unwrap();
        let ds_nc = terrio::open_raster(mat_nc.to_str().unwrap()).unwrap();
        terrio::write_raster_dataset(&ds_nc, mat_tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        assert_eq!(read_tiff_gdal_nodata_tag(&std::fs::read(&mat_tif).unwrap()).as_deref(), Some(case.nodata_str().as_str()));
        assert_lazy_read_and_masks(
            &mut terrio::open_raster_lazy(mat_tif.to_str().unwrap()).unwrap(),
            case,
            "cross-format materialized tif",
        );
    }
}

#[test]
fn translate_assign_nodata_clears_stale_integer_nodata_and_default_preserves_it() {
    let dir = tempfile::tempdir().unwrap();
    let case = ALL_CASES[2]; // 2^53 + 1 (9007199254740993i64) beside 2^53 (9007199254740992i64)
    let src_path = dir.path().join("src.tif");
    std::fs::write(&src_path, build_tiff_with_exact_nodata(case, false)).unwrap();
    let ds = terrio::open_raster(src_path.to_str().unwrap()).unwrap();
    assert_eq!(ds.integer_nodata(), Some(9_007_199_254_740_993));

    // Default materialized translate preserves exact integer nodata, pixels, and synthesized masks.
    let kept = terrio::ops::translate::translate(&ds, &terrio::ops::translate::TranslateOptions::default()).unwrap();
    assert_eq!(kept.integer_nodata(), Some(9_007_199_254_740_993));
    case.assert_four_pixels(&kept.raster.data, "translate default pixels");
    let kept_f64 = kept.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
    assert!(kept_f64[0].is_nan() && kept_f64[1] == case.adjacent_f64() && kept_f64[2].is_nan() && kept_f64[3] == 10.0);
    let kept_path = dir.path().join("kept.tif");
    terrio::write_raster_dataset(&kept, kept_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    assert_eq!(read_tiff_gdal_nodata_tag(&std::fs::read(&kept_path).unwrap()).as_deref(), Some("9007199254740993"));
    assert_lazy_read_and_masks(&mut terrio::open_raster_lazy(kept_path.to_str().unwrap()).unwrap(), case, "translate default reopened");

    // Owned-path translate (via LazyRaster::from(ds) / translate_lazy) also preserves native pixels.
    let mut mem_lazy = LazyRaster::from(ds.clone());
    let kept_owned = terrio::ops::translate::translate_lazy(
        &mut mem_lazy,
        &terrio::ops::translate::TranslateOptions::default(),
        OverviewSelection::Auto,
    )
    .unwrap();
    assert_eq!(kept_owned.integer_nodata(), Some(9_007_199_254_740_993));
    case.assert_four_pixels(&kept_owned.raster.data, "translate_lazy memory pixels");

    // Assigning an adjacent f64-colliding nodata (2^53) must clear stale integer_nodata while
    // keeping native pixel values intact so 2^53 becomes masked and 2^53 + 1 becomes valid.
    let assigned = terrio::ops::translate::translate(
        &ds,
        &terrio::ops::translate::TranslateOptions { assign_nodata: Some(Some(9_007_199_254_740_992.0)), ..Default::default() },
    )
    .unwrap();
    assert_eq!(assigned.integer_nodata(), None);
    case.assert_four_pixels(&assigned.raster.data, "translate assign_nodata pixels");
    let assigned_f64 = assigned.read_window_f64(Window::full(4, 1), &FloatReadOptions::default()).unwrap();
    assert!(!assigned_f64[0].is_nan() && assigned_f64[1].is_nan() && !assigned_f64[2].is_nan() && assigned_f64[3] == 10.0);
    let assigned_path = dir.path().join("assigned.tif");
    terrio::write_raster_dataset(&assigned, assigned_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    assert_eq!(read_tiff_gdal_nodata_tag(&std::fs::read(&assigned_path).unwrap()).as_deref(), Some("9007199254740992"));
    let mut reopened_assigned = terrio::open_raster_lazy(assigned_path.to_str().unwrap()).unwrap();
    case.assert_four_pixels(&reopened_assigned.read().unwrap().raster.data, "translate assign_nodata reopened pixels");
    assert_eq!(reopened_assigned.read_band_mask(1, Window::full(4, 1), None).unwrap(), [255, 0, 255, 255]);
}

#[test]
fn resampled_kernels_preserve_exact_integer_nodata_on_invalid_pixels() {
    let dir = tempfile::tempdir().unwrap();
    let nd = TWO_53_PLUS_1_I64;

    // 1. All-nodata 4x4 Int64 TIFF: every resampling kernel must emit exact `nd` (not rounded 2^53).
    let all_cfg = RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::I64, nodata: nd as f64, ..Default::default() };
    let mut all_ds = RasterDataset::new(Raster::from_data_native(all_cfg, RasterData::I64(vec![nd; 16])).unwrap(), true);
    all_ds.set_integer_nodata(Some(i128::from(nd)));
    let all_path = dir.path().join("kernel_all_nodata.tif");
    terrio::write_raster_dataset(&all_ds, all_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let mut all_lazy = terrio::open_raster_lazy(all_path.to_str().unwrap()).unwrap();

    // 2. Mixed 24x2 Int64 TIFF: left 12 columns are exact `nd`, right 12 columns are valid 10
    //    (wide enough for Average, Bilinear, Cubic, and Mode to keep pixel 0 invalid and pixel 5 valid).
    let mut mix_pixels = Vec::with_capacity(48);
    for _ in 0..2 {
        mix_pixels.extend(std::iter::repeat_n(nd, 12));
        mix_pixels.extend(std::iter::repeat_n(10, 12));
    }
    let mix_cfg = RasterConfig { cols: 24, rows: 2, bands: 1, data_type: DataType::I64, nodata: nd as f64, ..Default::default() };
    let mut mix_ds = RasterDataset::new(Raster::from_data_native(mix_cfg, RasterData::I64(mix_pixels)).unwrap(), true);
    mix_ds.set_integer_nodata(Some(i128::from(nd)));
    let mix_path = dir.path().join("kernel_mixed_nodata.tif");
    terrio::write_raster_dataset(&mix_ds, mix_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let mut mix_lazy = terrio::open_raster_lazy(mix_path.to_str().unwrap()).unwrap();

    for resampling in [Resampling::Average, Resampling::Bilinear, Resampling::Cubic, Resampling::Mode] {
        let full_masked = ResampledReadOptions {
            window: Some((0.0, 0.0, 4.0, 4.0)),
            size: (2, 2),
            resampling,
            overview: OverviewSelection::None,
            ..Default::default()
        };
        let (out_all, mask_all) = all_lazy.read_resampled_with_masks(&full_masked).unwrap();
        assert_eq!(out_all.integer_nodata(), Some(i128::from(nd)), "{resampling:?}: all-nodata integer_nodata");
        assert!(
            matches!(&out_all.raster.data, RasterData::I64(v) if v == &[nd, nd, nd, nd]),
            "{resampling:?}: all-nodata pixels {:?}",
            out_all.raster.data
        );
        assert_eq!(mask_all, [0, 0, 0, 0], "{resampling:?}: all-nodata mask");
        let f64_all = out_all.read_window_f64(Window::full(2, 2), &FloatReadOptions::default()).unwrap();
        assert!(f64_all.iter().all(|v| v.is_nan()), "{resampling:?}: all-nodata read_window_f64 must be NaN");

        let mixed = ResampledReadOptions {
            window: Some((0.0, 0.0, 24.0, 2.0)),
            size: (6, 1),
            resampling,
            overview: OverviewSelection::None,
            ..Default::default()
        };
        let (out_mix, mask_mix) = mix_lazy.read_resampled_with_masks(&mixed).unwrap();
        assert!(
            matches!(&out_mix.raster.data, RasterData::I64(v) if v[0] == nd && v[5] == 10),
            "{resampling:?}: mixed pixels {:?}",
            out_mix.raster.data
        );
        assert_eq!((mask_mix[0], mask_mix[5]), (0, 255), "{resampling:?}: mixed mask {mask_mix:?}");
        let f64_mix = out_mix.read_window_f64(Window::full(6, 1), &FloatReadOptions::default()).unwrap();
        assert!(f64_mix[0].is_nan() && f64_mix[5] == 10.0, "{resampling:?}: mixed read_window_f64 {f64_mix:?}");
    }
}

#[test]
fn geotiff_pam_preserves_distinct_colliding_per_band_integer_nodata_and_orphan_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    // 2-band UInt64 dataset where band 1 nodata = 2^53 + 1 and band 2 nodata = 2^53 (same f64!).
    let nd1 = TWO_53_PLUS_1_U64;
    let nd2 = TWO_53_U64;
    let src_path = dir.path().join("two_band_src.tif");
    {
        let cfg = RasterConfig { cols: 2, rows: 1, bands: 2, data_type: DataType::U64, nodata: nd1 as f64, ..Default::default() };
        let data = RasterData::U64(vec![nd1, nd2, nd1, nd2]);
        let mut ds = RasterDataset::new(Raster::from_data_native(cfg, data).unwrap(), true);
        ds.set_integer_nodata(Some(i128::from(nd1)));
        terrio::write_raster_dataset(&ds, src_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    }
    let pam = format!(
        "<PAMDataset><PAMRasterBand band=\"1\"><NoDataValue>{nd1}</NoDataValue></PAMRasterBand>\
         <PAMRasterBand band=\"2\"><NoDataValue>{nd2}</NoDataValue></PAMRasterBand></PAMDataset>"
    );
    std::fs::write(format!("{}.aux.xml", src_path.display()), pam).unwrap();

    let opened = terrio::open_raster(src_path.to_str().unwrap()).unwrap();
    assert_eq!(opened.band_integer_nodata(1), Some(i128::from(nd1)));
    assert_eq!(opened.band_integer_nodata(2), Some(i128::from(nd2)));

    // Round-trip through write_raster_dataset: PAM must preserve both exact 64-bit integer nodata values.
    let dst_path = dir.path().join("two_band_rt.tif");
    terrio::write_raster_dataset(&opened, dst_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let rt_ds = terrio::open_raster(dst_path.to_str().unwrap()).unwrap();
    assert_eq!(rt_ds.band_integer_nodata(1), Some(i128::from(nd1)));
    assert_eq!(rt_ds.band_integer_nodata(2), Some(i128::from(nd2)));
    let mut rt_lazy = terrio::open_raster_lazy(dst_path.to_str().unwrap()).unwrap();
    assert_eq!(rt_lazy.read_band_mask(1, Window::full(2, 1), None).unwrap(), [0, 255]);
    assert_eq!(rt_lazy.read_band_mask(2, Window::full(2, 1), None).unwrap(), [255, 0]);

    // Writing a new GeoTIFF beside an orphan `.aux.xml` must also write exact integer nodata into the sidecar.
    let orphan_tif = dir.path().join("orphan_exact.tif");
    std::fs::write(format!("{}.aux.xml", orphan_tif.display()), "<PAMDataset/>").unwrap();
    let cfg1 = RasterConfig { cols: 2, rows: 1, bands: 1, data_type: DataType::U64, nodata: nd1 as f64, ..Default::default() };
    let mut ds1 = RasterDataset::new(Raster::from_data_native(cfg1, RasterData::U64(vec![nd1, nd2])).unwrap(), true);
    ds1.set_integer_nodata(Some(i128::from(nd1)));
    terrio::write_raster_dataset(&ds1, orphan_tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let mut orphan_lazy = terrio::open_raster_lazy(orphan_tif.to_str().unwrap()).unwrap();
    assert_eq!(orphan_lazy.read_band_mask(1, Window::full(2, 1), None).unwrap(), [0, 255]);
}
