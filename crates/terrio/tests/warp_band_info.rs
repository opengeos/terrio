// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Warps keep band descriptions and units, as `gdalwarp` does without `-nomd` (reference:
//! GDAL 3.13.3): from the first source when the band count is unchanged, cleared where later
//! sources disagree.

use terrio::crs::SpatialRef;
use terrio::ops::warp::{AlphaBand, WarpOptions, warp, warp_lazy};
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
