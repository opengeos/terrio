// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Integration tests for the hyperspectral CLI subcommands (`hsinfo`, `hsextract`, `hsexport`).

use serde_json::Value;
use std::process::{Command, Stdio};
use terrio::crs::SpatialRef;
use terrio::{DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions};

fn make_enmap_fixture(dir: &std::path::Path) -> std::path::PathBuf {
    let tif = dir.join("ENMAP01-____L2A-DT000001_20240101-SPECTRAL_IMAGE.TIF");
    let xml = dir.join("ENMAP01-____L2A-DT000001_20240101-METADATA.XML");
    let mut vals = Vec::new();
    for b in 0..3 {
        for r in 0..3 {
            for c in 0..3 {
                vals.push((b as f64 + 1.0) * 10.0 + (r * 3 + c) as f64);
            }
        }
    }
    let crs = SpatialRef::from_epsg(4326).unwrap().to_crs_info();
    let cfg = RasterConfig { cols: 3, rows: 3, bands: 3, nodata: -9999.0, data_type: DataType::F32, crs, ..Default::default() };
    let mut raster = Raster::from_data(cfg, vals).unwrap();
    raster.x_min = -118.3;
    raster.y_min = 34.0;
    raster.cell_size_x = 0.1;
    raster.cell_size_y = 0.1;
    let ds = RasterDataset::new(raster, true);
    terrio::write_raster_dataset(&ds, tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    std::fs::write(
        &xml,
        "<level_X><specific><bandCharacterisation>\
         <bandID number=\"1\"><wavelengthCenterOfBand>450.0</wavelengthCenterOfBand><fwhmOfBand>6.0</fwhmOfBand></bandID>\
         <bandID number=\"2\"><wavelengthCenterOfBand>550.0</wavelengthCenterOfBand><fwhmOfBand>6.5</fwhmOfBand></bandID>\
         <bandID number=\"3\"><wavelengthCenterOfBand>650.0</wavelengthCenterOfBand><fwhmOfBand>7.0</fwhmOfBand></bandID>\
         </bandCharacterisation></specific></level_X>",
    )
    .unwrap();
    tif
}

#[test]
fn hsinfo_hsextract_and_hsexport_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let tif = make_enmap_fixture(dir.path());
    let bin = env!("CARGO_BIN_EXE_terrio");

    // hsinfo --json
    let out = Command::new(bin).args(["hsinfo", tif.to_str().unwrap(), "--json"]).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let info: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(info["sensor"], "enmap");
    assert_eq!(info["bands"], 3);
    assert_eq!(info["wavelengths_nm"], serde_json::json!([450.0, 550.0, 650.0]));

    // hsextract --lat --lon --csv
    let out = Command::new(bin)
        .args(["hsextract", tif.to_str().unwrap(), "--lat", "34.25", "--lon", "-118.25", "--csv"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let csv = String::from_utf8(out.stdout).unwrap();
    assert!(csv.starts_with("wavelength_nm,value\n450,10\n550,20\n650,30"), "{csv}");

    // hsexport to COG and NetCDF-4 with wavelength selection and bbox crop
    let out_cog = dir.path().join("subset.tif");
    let out = Command::new(bin)
        .args([
            "hsexport",
            tif.to_str().unwrap(),
            out_cog.to_str().unwrap(),
            "--wavelengths",
            "648,452",
            "--bbox",
            "-118.3,34.1,-118.1,34.3",
            "--format",
            "COG",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let raster = terrio::open_raster(out_cog.to_str().unwrap()).unwrap();
    assert_eq!((raster.raster.bands, raster.raster.rows, raster.raster.cols), (2, 2, 2));

    let out_nc = dir.path().join("subset.nc");
    let out = Command::new(bin)
        .args(["hsexport", tif.to_str().unwrap(), out_nc.to_str().unwrap(), "--wavelength-range", "500,700"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let md = terrio::multidim::open(out_nc.to_str().unwrap()).unwrap();
    assert_eq!(md.array("/wavelength").unwrap().shape(), vec![2]);
}
