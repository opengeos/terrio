// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Public Rust API integration tests for `terrio::hyperspectral`.

#![cfg(feature = "hyperspectral")]

use terrio::crs::SpatialRef;
use terrio::formats::RasterDriver;
use terrio::hyperspectral::{OpenOptions, Sensor, WavelengthMethod, build_emit_quality_mask, open, unpack_emit_band_mask};
use terrio::raster::RasterData;
use terrio::{DataType, RasterConfig, RasterDataset, RasterWriteOptions, raster_from_data};

fn write_test_geotiff(path: &std::path::Path, bands: usize, rows: usize, cols: usize, epsg: u32) {
    let mut vals = Vec::with_capacity(bands * rows * cols);
    for b in 0..bands {
        for r in 0..rows {
            for c in 0..cols {
                vals.push((b as f32 + 1.0) * 100.0 + (r * cols + c) as f32);
            }
        }
    }
    let crs = SpatialRef::from_epsg(epsg).unwrap().to_crs_info();
    let cfg = RasterConfig { cols, rows, bands, nodata: -9999.0, data_type: DataType::F32, crs, ..Default::default() };
    let mut raster = raster_from_data(cfg, RasterData::F32(vals)).unwrap();
    raster.x_min = 500_000.0;
    raster.y_min = 4_000_000.0;
    raster.cell_size_x = 30.0;
    raster.cell_size_y = 30.0;
    let ds = RasterDataset::new(raster, true);
    terrio::write_raster_dataset(&ds, path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
}

#[test]
fn enmap_selection_crop_and_exports_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("ENMAP01-____L2A-DT000001_20240101-SPECTRAL_IMAGE.TIF");
    let xml = dir.path().join("ENMAP01-____L2A-DT000001_20240101-METADATA.XML");
    write_test_geotiff(&tif, 4, 4, 4, 32610);
    std::fs::write(
        &xml,
        "<level_X><specific><bandCharacterisation>\
         <bandID number=\"1\"><wavelengthCenterOfBand>450.0</wavelengthCenterOfBand><fwhmOfBand>6.5</fwhmOfBand></bandID>\
         <bandID number=\"2\"><wavelengthCenterOfBand>550.0</wavelengthCenterOfBand><fwhmOfBand>6.8</fwhmOfBand></bandID>\
         <bandID number=\"3\"><wavelengthCenterOfBand>650.0</wavelengthCenterOfBand><fwhmOfBand>7.1</fwhmOfBand></bandID>\
         <bandID number=\"4\"><wavelengthCenterOfBand>850.0</wavelengthCenterOfBand><fwhmOfBand>8.0</fwhmOfBand></bandID>\
         </bandCharacterisation></specific></level_X>",
    )
    .unwrap();

    let cube = open(tif.to_str().unwrap(), &OpenOptions::default()).unwrap();
    assert_eq!(cube.sensor(), Sensor::Enmap);
    assert_eq!(cube.shape(), (4, 4, 4));
    assert_eq!(cube.wavelengths_nm(), &[450.0, 550.0, 650.0, 850.0]);
    assert_eq!(cube.fwhm_nm(), Some(&[6.5, 6.8, 7.1, 8.0][..]));

    // Lazy wavelength range + spatial crop.
    let sub = cube.select_wavelength_range(500.0, 700.0).unwrap().crop_bbox(500_030.0, 4_000_030.0, 500_090.0, 4_000_090.0).unwrap();
    assert_eq!(sub.shape(), (2, 2, 2));
    assert_eq!(sub.wavelengths_nm(), &[550.0, 650.0]);

    // Export to COG, NetCDF-4 and Zarr.
    let cog = dir.path().join("out_cog.tif");
    sub.write_raster(cog.to_str().unwrap(), &RasterWriteOptions { driver: Some(RasterDriver::Cog), ..Default::default() }).unwrap();
    let reopened_tif = terrio::open_raster(cog.to_str().unwrap()).unwrap();
    assert_eq!((reopened_tif.raster.bands, reopened_tif.raster.rows, reopened_tif.raster.cols), (2, 2, 2));

    let nc = dir.path().join("out.nc");
    sub.write_netcdf(nc.to_str().unwrap()).unwrap();
    let md = terrio::multidim::open(nc.to_str().unwrap()).unwrap();
    assert_eq!(md.array("/wavelength").unwrap().shape(), vec![2]);
    assert_eq!(md.array("/reflectance").unwrap().shape(), vec![2, 2, 2]);

    #[cfg(feature = "zarr")]
    {
        let zarr = dir.path().join("out.zarr");
        sub.write_zarr(zarr.to_str().unwrap()).unwrap();
        let md_z = terrio::multidim::open(zarr.to_str().unwrap()).unwrap();
        assert_eq!(md_z.array("/reflectance").unwrap().shape(), vec![2, 2, 2]);
    }
}

#[test]
fn wyvern_and_desis_embedded_wavelength_tables_and_exact_selection() {
    let dir = tempfile::tempdir().unwrap();
    let wyvern = dir.path().join("wyvern_dragonette-001_scene.tif");
    write_test_geotiff(&wyvern, 23, 2, 2, 32610);
    let wcube = open(wyvern.to_str().unwrap(), &OpenOptions::default()).unwrap();
    assert_eq!(wcube.sensor(), Sensor::Wyvern);
    assert_eq!(wcube.bands(), 23);
    let exact = wcube.select_wavelengths(&[wcube.wavelengths_nm()[0]], WavelengthMethod::Exact).unwrap();
    assert_eq!(exact.bands(), 1);
    assert!(wcube.select_wavelengths(&[9999.0], WavelengthMethod::Exact).is_err());

    let desis = dir.path().join("DESIS-HSI-L2A-DT0001_SPECTRAL_IMAGE.tif");
    write_test_geotiff(&desis, 235, 2, 2, 32610);
    let dcube = open(desis.to_str().unwrap(), &OpenOptions::default()).unwrap();
    assert_eq!(dcube.sensor(), Sensor::Desis);
    assert_eq!(dcube.bands(), 235);
    let prof = dcube.extract_pixel(0, 0).unwrap();
    assert_eq!(prof.values.len(), 235);
    assert!((prof.values[0] - 100.0).abs() < 1e-5);
}

#[test]
fn emit_mask_helpers_public_api() {
    let packed = vec![0b0000_0101u8, 0b1000_0000u8];
    let unpacked = unpack_emit_band_mask(&packed, 1, 1, 2, 10).unwrap();
    assert_eq!(unpacked, vec![0, 0, 0, 0, 0, 1, 0, 1, 1, 0]);
    let q = build_emit_quality_mask(&[0.0, 1.0, 0.0, 0.0], 1, 2, 2, &[0, 1]).unwrap();
    assert_eq!(q, vec![1u8, 0u8]);
}

#[test]
fn emit_quality_mask_handles_fill_and_multiple_flags() {
    // 1x8 cube with 8 bands; selected bands = [0, 1, 2] (cloud, cirrus, water).
    let mut mask = vec![0.0f32; 8 * 8];
    // Pixel 0: cloud=1
    mask[0] = 1.0;
    // Pixel 1: cloud=1, cirrus=-9999 (raw _FillValue)
    mask[8] = 1.0;
    mask[8 + 1] = -9999.0;
    // Pixel 2: cloud=1, water=NaN (decoded fill)
    mask[2 * 8] = 1.0;
    mask[2 * 8 + 2] = f32::NAN;
    // Pixel 3: cloud=1, cirrus=1 (two flags set)
    mask[3 * 8] = 1.0;
    mask[3 * 8 + 1] = 1.0;
    // Pixel 4: all selected bands 0 (unselected band 7 set should not affect result)
    mask[4 * 8 + 7] = 1.0;
    // Pixel 5: all selected bands raw fill -9999 (documented: unflagged)
    mask[5 * 8] = -9999.0;
    mask[5 * 8 + 1] = -9999.0;
    mask[5 * 8 + 2] = -9999.0;
    // Pixel 6: all selected bands NaN fill (documented: unflagged)
    mask[6 * 8] = f32::NAN;
    mask[6 * 8 + 1] = f32::NAN;
    mask[6 * 8 + 2] = f32::NAN;
    // Pixel 7: mix of raw fill and NaN fill, no set flag (documented: unflagged)
    mask[7 * 8] = -9999.0;
    mask[7 * 8 + 1] = f32::NAN;
    mask[7 * 8 + 2] = 0.0;

    let q = build_emit_quality_mask(&mask, 1, 8, 8, &[0, 1, 2]).unwrap();
    assert_eq!(q, vec![1u8, 1, 1, 1, 0, 0, 0, 0]);
}
