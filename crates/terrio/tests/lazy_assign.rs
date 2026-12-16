// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! A CRS and band descriptions assigned to a lazily opened raster, as a VRT made with
//! `gdal_translate -of VRT -a_srs` assigns them (reference: GDAL 3.13.3): windows, overviews,
//! headers, shared handles and writes report them, and the source file keeps its own.

use terrio::crs::SpatialRef;
use terrio::formats::RasterDriver;
use terrio::ops::Resampling;
use terrio::ops::overview::{OverviewOptions, add_overviews};
use terrio::{DataType, LazyRaster, RasterDataset, RasterWriteOptions, Window, WindowOptions};

/// A two-band UTM GeoTIFF with one overview level.
fn source(dir: &std::path::Path) -> String {
    let cfg = terrio::RasterConfig { cols: 64, rows: 48, bands: 2, data_type: DataType::U16, nodata: 0.0, ..Default::default() };
    let values: Vec<f64> = (0..64 * 48 * 2).map(|i| (i % 1000 + 1) as f64).collect();
    let mut ds = RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), true);
    ds.raster.crs.epsg = Some(32631);
    ds.set_geo_transform([500000.0, 10.0, 0.0, 4500000.0, 0.0, -10.0]);
    let path = dir.join("src.tif").to_string_lossy().into_owned();
    let options = RasterWriteOptions { tile_size: Some(16), creation_options: vec![("TILED".into(), "YES".into())], ..Default::default() };
    terrio::write_raster_dataset(&ds, &path, &options).unwrap();
    add_overviews(&path, &OverviewOptions { levels: vec![2], resampling: Resampling::Average, ..Default::default() }).unwrap();
    path
}

fn names() -> Vec<String> {
    vec!["red".into(), "nir".into()]
}

fn assigned(path: &str) -> LazyRaster {
    let mut r = terrio::open_raster_lazy(path).unwrap();
    r.assign_crs(&SpatialRef::from_epsg(3857).unwrap());
    r.assign_band_descriptions(&names()).unwrap();
    r
}

fn descriptions(ds: &RasterDataset) -> Vec<Option<String>> {
    ds.band_metadata.iter().map(|b| b.description.clone()).collect()
}

fn expected() -> Vec<Option<String>> {
    names().into_iter().map(Some).collect()
}

#[test]
fn assigned_crs_and_descriptions_reach_windows_overviews_headers_and_shared_handles() {
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let mut r = assigned(&path);

    assert_eq!(r.crs().to_crs_info().epsg, Some(3857));
    let header = r.header();
    assert_eq!(header.raster.crs.epsg, Some(3857));
    assert_eq!(descriptions(&header), expected());

    let full = r.read_window(Window::new(8, 8, 16, 16), &WindowOptions::default()).unwrap();
    assert_eq!(full.raster.crs.epsg, Some(3857));
    assert_eq!(descriptions(&full), expected());

    let (w, h) = r.overviews()[0];
    let ovr = r.read_window(Window::full(w, h), &WindowOptions { bands: vec![2], overview: Some(0) }).unwrap();
    assert_eq!(ovr.raster.crs.epsg, Some(3857));
    assert_eq!(descriptions(&ovr), vec![Some("nir".to_string())]);

    let mut shared = r.shared();
    assert_eq!(shared.crs().to_crs_info().epsg, Some(3857));
    assert_eq!(descriptions(&shared.read_window(Window::new(0, 0, 4, 4), &WindowOptions::default()).unwrap()), expected());

    // The source file keeps its own CRS and has no descriptions.
    let original = terrio::open_raster_lazy(&path).unwrap();
    assert_eq!(original.crs().to_crs_info().epsg, Some(32631));
    assert!(original.band_metadata().iter().all(|b| b.description.is_none()));
}

#[test]
fn writes_record_the_assigned_crs_and_descriptions() {
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    for (name, driver) in [("out.tif", None), ("out_cog.tif", Some(RasterDriver::Cog))] {
        let out = dir.path().join(name).to_string_lossy().into_owned();
        assigned(&path).write(&out, &RasterWriteOptions { driver, ..Default::default() }).unwrap();
        let written = terrio::open_raster_lazy(&out).unwrap();
        assert_eq!(written.crs().to_crs_info().epsg, Some(3857), "{name}");
        assert_eq!(written.band_metadata().iter().map(|b| b.description.clone()).collect::<Vec<_>>(), expected(), "{name}");
    }
}

#[test]
fn in_memory_rasters_take_assignments_and_unknown_crs_or_empty_names_remove_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = LazyRaster::from(terrio::open_raster_lazy(&source(dir.path())).unwrap().read().unwrap());
    r.assign_crs(&SpatialRef::from_epsg(4326).unwrap());
    r.assign_band_descriptions(&names()).unwrap();
    let ds = r.read().unwrap();
    assert_eq!(ds.raster.crs.epsg, Some(4326));
    assert_eq!(descriptions(&ds), expected());

    r.assign_crs(&SpatialRef::default());
    r.assign_band_descriptions(&[String::new(), String::new()]).unwrap();
    assert!(r.crs().is_unknown());
    assert!(r.band_metadata().iter().all(|b| b.description.is_none()));
}

#[test]
fn band_descriptions_need_one_per_band() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = terrio::open_raster_lazy(&source(dir.path())).unwrap();
    assert!(matches!(r.assign_band_descriptions(&["only".into()]), Err(terrio::Error::InvalidArgument(_))));
}

#[test]
fn warps_read_the_assigned_crs() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = assigned(&source(dir.path()));
    let o = terrio::ops::warp::WarpOptions { dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()), ..Default::default() };
    let out = terrio::ops::warp::warp_lazy(&mut r, &o).unwrap();
    // x = 500000 m is 4.49 degrees east in EPSG:3857, but 3 degrees east in the file's UTM 31N.
    // Checked with the locally installed GDAL 3.11.4, whose warp grid computation matches 3.13.3 for
    // this case: `gdal_translate -of VRT -a_srs EPSG:3857`, then `gdalwarp -t_srs EPSG:4326`.
    let west = out.geo_transform()[0];
    assert!((west - 4.491576420597607).abs() < 1e-9, "{west}");
    assert_eq!((out.raster.cols, out.raster.rows), (69, 41));
}

#[test]
fn clearing_names_on_a_raster_without_band_metadata_adds_none() {
    let mut ds = RasterDataset::new(
        terrio::Raster::from_data(terrio::RasterConfig { cols: 2, rows: 2, bands: 2, ..Default::default() }, vec![0.0; 8]).unwrap(),
        true,
    );
    ds.band_metadata.clear();
    let mut r = LazyRaster::from(ds);
    r.assign_band_descriptions(&[String::new(), String::new()]).unwrap();
    assert!(r.header().band_metadata.is_empty());
}
