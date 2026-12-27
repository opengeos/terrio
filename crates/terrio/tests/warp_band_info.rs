// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Warps keep band descriptions and units, as `gdalwarp` does without `-nomd` (reference:
//! GDAL 3.13.3): from the first source when the band count is unchanged, cleared where later
//! sources disagree.

use terrio::crs::SpatialRef;
use terrio::ops::warp::{AlphaBand, WarpOptions, warp, warp_lazy, warp_onto, warp_to_path};
use terrio::{BandMetadata, DataType, LazyRaster, RasterDataset};

fn band(description: &str, unit: &str) -> BandMetadata {
    BandMetadata { description: Some(description.into()), unit: Some(unit.into()), ..Default::default() }
}

/// A two-band UTM raster whose bands are named and have units.
fn source(x0: f64, bands: [BandMetadata; 2]) -> RasterDataset {
    let cfg = terrio::RasterConfig { cols: 32, rows: 32, bands: 2, data_type: DataType::F32, nodata: -9999.0, ..Default::default() };
    let values: Vec<f64> = (0..32 * 32 * 2).map(f64::from).collect();
    let mut ds = RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), true);
    ds.raster.crs.epsg = Some(32631);
    ds.set_geo_transform([x0, 10.0, 0.0, 4500000.0, 0.0, -10.0]);
    ds.band_metadata = bands.to_vec();
    ds
}

fn to_4326() -> WarpOptions {
    WarpOptions { dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()), ..Default::default() }
}

fn info(ds: &RasterDataset) -> Vec<(Option<&str>, Option<&str>)> {
    (0..ds.band_count()).map(|b| ds.band_metadata.get(b).map_or((None, None), |m| (m.description.as_deref(), m.unit.as_deref()))).collect()
}

#[test]
fn a_warp_keeps_band_descriptions_and_units() {
    let src = source(500000.0, [band("red", "m"), band("nir", "m")]);
    let expected = vec![(Some("red"), Some("m")), (Some("nir"), Some("m"))];
    assert_eq!(info(&warp(&[&src], &to_4326()).unwrap()), expected);
    let mut lazy = LazyRaster::from(src);
    assert_eq!(info(&warp_lazy(&mut lazy, &to_4326()).unwrap()), expected);
}

#[test]
fn an_added_alpha_band_drops_them() {
    let src = source(500000.0, [band("red", "m"), band("nir", "m")]);
    let o = WarpOptions { dst_alpha: AlphaBand::Last, ..to_4326() };
    let out = warp(&[&src], &o).unwrap();
    assert_eq!(out.band_count(), 3);
    assert!(info(&out).iter().all(|&i| i == (None, None)), "{:?}", info(&out));
}

#[test]
fn sources_that_disagree_clear_them() {
    let a = source(500000.0, [band("red", "m"), band("nir", "m")]);
    let b = source(500320.0, [band("RED", "m"), band("swir", "m")]);
    let out = warp(&[&a, &b], &to_4326()).unwrap();
    assert_eq!(info(&out), vec![(Some("red"), Some("m")), (None, Some("m"))]);
}

fn scales(ds: &RasterDataset) -> Vec<(Option<f64>, Option<f64>)> {
    (0..ds.band_count()).map(|b| ds.band_metadata.get(b).map_or((None, None), |m| (m.scale, m.offset))).collect()
}

/// Two bands stored with a scale and an offset, as packed satellite products are.
fn packed(x0: f64) -> RasterDataset {
    let scaled = |scale, offset| BandMetadata { scale: Some(scale), offset: Some(offset), ..band("", "m") };
    source(x0, [scaled(2.0, 3.0), scaled(4.0, 5.0)])
}

/// As GDAL 3.13.4 does: whatever becomes of the bands, and also with `-nomd`.
#[test]
fn one_source_keeps_its_scales_and_offsets() {
    let src = packed(500000.0);
    let (one, two) = ((Some(2.0), Some(3.0)), (Some(4.0), Some(5.0)));
    for (options, expected) in [
        (to_4326(), vec![one, two]),
        (WarpOptions { copy_metadata: false, ..to_4326() }, vec![one, two]),
        (WarpOptions { dst_alpha: AlphaBand::Last, ..to_4326() }, vec![one, two, (None, None)]),
    ] {
        assert_eq!(scales(&warp(&[&src], &options).unwrap()), expected);
        assert_eq!(scales(&warp_lazy(&mut LazyRaster::from(src.clone()), &options).unwrap()), expected);
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        terrio::write_raster_dataset(&src, &path("in.tif"), &Default::default()).unwrap();
        let mut lazy = LazyRaster::open(&path("in.tif")).unwrap();
        assert_eq!(scales(&warp_lazy(&mut lazy, &options).unwrap()), expected);
        if options.dst_alpha == AlphaBand::Auto {
            warp_to_path(&[path("in.tif")], &options, &path("out.vrt"), &Default::default()).unwrap();
            assert_eq!(scales(&terrio::open_raster(&path("out.vrt")).unwrap()), expected);
        }
    }
    // Warping onto caller-supplied destination values does not tag retained pixels with the
    // source's calibration.
    let warped = warp(&[&src], &to_4326()).unwrap();
    let onto = warp_onto(&[&src], &to_4326(), &warped.raster.data).unwrap();
    assert_eq!(scales(&onto), [(None, None); 2]);
    assert_eq!(scales(&warp(&[&src, &packed(500320.0)], &to_4326()).unwrap()), [(None, None); 2]);
    assert_eq!(scales(&warp(&[&source(500000.0, [band("a", ""), band("b", "")])], &to_4326()).unwrap()), [(None, None); 2]);
}

/// As `gdalbuildvrt` and `gdal raster mosaic` do. Sources that disagree, which those leave out or
/// refuse, are joined as they are stored.
#[test]
fn a_mosaic_keeps_the_scale_its_sources_share() {
    use terrio::ops::mosaic::{MosaicOptions, MosaicSource, build_vrt, mosaic, mosaic_to_path};
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let check = |right: &RasterDataset, options: &MosaicOptions, expected: Vec<(Option<f64>, Option<f64>)>| {
        let left = packed(500000.0);
        terrio::write_raster_dataset(&left, &path("a.tif"), &Default::default()).unwrap();
        terrio::write_raster_dataset(right, &path("b.tif"), &Default::default()).unwrap();
        let sources = [MosaicSource { path: path("a.tif"), ds: &left }, MosaicSource { path: path("b.tif"), ds: right }];
        assert_eq!(scales(&mosaic(&sources, options).unwrap()), expected);
        mosaic_to_path(&[path("a.tif"), path("b.tif")], options, &path("m.tif"), &Default::default()).unwrap();
        assert_eq!(scales(&terrio::open_raster(&path("m.tif")).unwrap()), expected);
        if options.dst_srs.is_none() {
            build_vrt(&sources, options, Some(dir.path())).unwrap().write(&path("m.vrt")).unwrap();
            assert_eq!(scales(&terrio::open_raster(&path("m.vrt")).unwrap()), expected);
        }
    };
    let (one, two) = ((Some(2.0), Some(3.0)), (Some(4.0), Some(5.0)));
    let right = packed(500320.0);
    check(&right, &Default::default(), vec![one, two]);
    check(&right, &MosaicOptions { bands: vec![2], ..Default::default() }, vec![two]);
    check(&right, &MosaicOptions { separate: true, ..Default::default() }, vec![one, one]);
    // Resampled, and reprojected.
    let mut coarse = right.clone();
    coarse.set_geo_transform([500320.0, 20.0, 0.0, 4500000.0, 0.0, -20.0]);
    check(&coarse, &Default::default(), vec![one, two]);
    check(&right, &MosaicOptions { dst_srs: to_4326().dst_srs, ..Default::default() }, vec![one, two]);
    // Reprojected with band selection: pixels and calibration both come from band 2.
    let reprojected_b2 = MosaicOptions { bands: vec![2], dst_srs: to_4326().dst_srs, ..Default::default() };
    check(&right, &reprojected_b2, vec![two]);
    let left = packed(500000.0);
    let out_b2 =
        mosaic(&[MosaicSource { path: path("a.tif"), ds: &left }, MosaicSource { path: path("b.tif"), ds: &right }], &reprojected_b2)
            .unwrap();
    assert_eq!(out_b2.band_count(), 1);
    let valid: Vec<f64> = out_b2.raster.data.to_f64_vec().into_iter().filter(|&v| v != -9999.0).collect();
    assert!(!valid.is_empty() && valid.iter().all(|&v| v >= 1024.0), "expected band 2 pixels (>= 1024), got {valid:?}");
    let mut other = right.clone();
    other.band_metadata[1].offset = None;
    check(&other, &Default::default(), vec![one, (None, None)]);
}
