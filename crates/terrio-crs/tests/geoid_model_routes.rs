// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Heights through the geoid model of another datum's CRS are PROJ's. Its own test binary: the
//! registered grids are process-wide.
//!
//! PROJ runs the height through the datum shift to the model's CRS and through the one back. A
//! shift between geocentric CRSs moves it both times (by 1 m from NAD83(2011) to WGS 84 (G2296) in
//! the United States), so that it cancels out; one between geographic 2D CRSs keeps it.
//!
//! `data/geoid_model_routes.tsv` (`scripts/gen_geoid_model_routes.py`, PROJ 9.9.1), with the
//! constant grids made here.

use std::io::Cursor;
use terrio_crs::{SpatialRef, TransformOptions, Transformer};

/// As in the script.
const GRIDS: [(&str, f32); 28] = [
    ("us_nga_egm08_25.tif", 10.0),
    ("us_nga_egm96_15.tif", 11.0),
    ("us_noaa_g2018u0.tif", 12.0),
    ("ca_nrc_CGG2013an83.tif", 13.0),
    ("ca_nrc_CGG2013ai08.tif", 14.0),
    ("fr_ign_RAF18.tif", 15.0),
    ("fr_ign_RAF20.tif", 16.0),
    ("pl_gugik_geoid2021-PL-EVRF2007-NH.tif", 17.0),
    ("uk_os_OSGM15_Malin.tif", 18.0),
    ("cz_cuzk_CR-2005.tif", 19.0),
    ("co_igac_QGeoidCOL2023.tif", 20.0),
    ("us_noaa_g2012ba0.tif", 21.0),
    ("us_noaa_geoid06_ak.tif", 22.0),
    ("ca_nrc_CGG2013i08.tif", 23.0),
    ("ca_nrc_CGG2013n83.tif", 24.0),
    ("fr_ign_ggm00v2.tif", 25.0),
    ("fr_ign_RAMART2016.tif", 26.0),
    ("es_ign_egm08-rednap.tif", 27.0),
    ("es_cat_icgc_100800401.tif", 28.0),
    ("us_noaa_g2018p0.tif", 29.0),
    ("ch_swisstopo_chgeo2004_ETRS89_LN02.tif", 30.0),
    ("no_kv_href2008a.tif", 31.0),
    ("at_bev_GEOID_GRS80_Oesterreich.tif", 32.0),
    ("si_gurs_SLO-VRP2016-Koper.tif", 33.0),
    ("uk_os_OSGM15_GB.tif", 34.0),
    ("at_bev_GEOID_BESSEL_Oesterreich.tif", 35.0),
    ("mx_inegi_ggm10.tif", 36.0),
    ("us_noaa_geoid09_conus.tif", 37.0),
];

/// A grid of 2 × 2 nodes over the whole world, read as pixel-is-point, of one value.
fn constant_grid(value: f32) -> Vec<u8> {
    use tiff::{
        encoder::{TiffEncoder, colortype::Gray32Float},
        tags::Tag,
    };
    let mut bytes = Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
        image.encoder().write_tag(Tag::ModelPixelScaleTag, &[360.0_f64, 180.0, 0.0][..]).unwrap();
        image.encoder().write_tag(Tag::ModelTiepointTag, &[0.0_f64, 0.0, 0.0, -180.0, 90.0, 0.0][..]).unwrap();
        image.write_data(&[value; 4]).unwrap();
    }
    bytes.into_inner()
}

fn register_grids() {
    terrio_crs::set_grid_search_paths(Some(Vec::new()));
    terrio_crs::set_network_enabled(Some(false));
    for (name, value) in GRIDS {
        terrio_crs::register_grid(name, constant_grid(value));
    }
}

#[test]
fn heights_through_another_datum_s_geoid_model_are_proj_s() {
    register_grids();
    let (mut checked, mut wrong) = (0, Vec::new());
    for line in include_str!("data/geoid_model_routes.tsv").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let n = |i: usize| f[i].parse::<f64>().unwrap();
        let options = TransformOptions { promote_to_3d: f[8] == "3D", ..Default::default() };
        let t = Transformer::with_options(&SpatialRef::parse(f[0]).unwrap(), &SpatialRef::parse(f[1]).unwrap(), &options).unwrap();
        let (x, y, z) = t.transform_3d(n(2), n(3), n(4)).unwrap();
        let shift = ((x - n(5)) * n(6).to_radians().cos()).hypot(y - n(6)) * 111_195.0;
        if !shift.is_finite() || !z.is_finite() || shift > 1e-3 || (z - n(7)).abs() > 1e-4 {
            let name = t.operation_at(n(2), n(3), n(4)).unwrap().map(|o| o.name);
            wrong.push(format!("{} to {}: {shift:.4} m, height {z}, PROJ {}: {name:?}", f[0], f[1], f[7]));
        }
        checked += 1;
    }
    assert_eq!(checked, 68);
    assert!(wrong.is_empty(), "{} of {checked}:\n{}", wrong.len(), wrong.join("\n"));
}

/// A transformation out of the area of the heights does not stand for a datum shift: Catalonia's,
/// the only one straight from ED50 to the CRS of Ibiza's geoid model. PROJ 9.9.1 goes through
/// ETRS89, and so moves the height to the ellipsoid of ED50.
#[test]
fn heights_out_of_the_area_of_the_direct_transformation_go_through_other_datums() {
    register_grids();
    let options = TransformOptions { allow_ballpark: Some(false), promote_to_3d: true, ..Default::default() };
    let (ibiza, ed50) = (SpatialRef::parse("EPSG:4230+9394").unwrap(), SpatialRef::parse("EPSG:4230").unwrap());
    for (from, to, proj) in [(&ibiza, &ed50, 1762.281205), (&ed50, &ibiza, 1845.93919)] {
        let (_, _, height) = Transformer::with_options(from, to, &options).unwrap().transform_3d(1.2435, 38.8213, 1804.11).unwrap();
        assert!((height - proj).abs() < 1e-4, "{height}, PROJ {proj}");
    }
}

/// From Qoornoq 1927 + CGVD2013 height, whose geoid model PROJ 9.9.1 reaches by its ballpark alone,
/// it prefers Qoornoq 1927 to WGS 84 (2), of a smaller area, and keeps the height: also as the best
/// operation, for which no grid is missing.
#[test]
fn a_shift_of_a_smaller_area_goes_before_a_geoid_model_beyond_a_ballpark() {
    register_grids();
    let (heights, wgs84) = (SpatialRef::parse("EPSG:4194+6647").unwrap(), SpatialRef::parse("EPSG:4979").unwrap());
    for only_best in [false, true] {
        let options = TransformOptions { only_best, ..Default::default() };
        let t = Transformer::with_options(&heights, &wgs84, &options).unwrap();
        let (x, y, z) = t.transform_3d(-58.8281, 69.9478, 200.0).unwrap();
        assert!((x + 58.82249537621103).abs() < 1e-8 && (y - 69.94698614739973).abs() < 1e-8 && z == 200.0, "{x}, {y}, {z}");
        assert!(t.best_operation_grids_3d_at(-58.8281, 69.9478, 200.0).unwrap().is_empty());
        let back = Transformer::with_options(&wgs84, &heights, &options).unwrap();
        let (x, y, z) = back.transform_3d(-58.8281, 69.9478, 200.0).unwrap();
        assert!((x + 58.83370477715119).abs() < 1e-8 && (y - 69.94861364568872).abs() < 1e-8 && z == 200.0, "{x}, {y}, {z}");
    }
    // Without ballparks, neither is left: keeping the height is PROJ's ballpark vertical transformation.
    let options = TransformOptions { allow_ballpark: Some(false), ..Default::default() };
    for (from, to) in [(&heights, &wgs84), (&wgs84, &heights)] {
        let result = Transformer::with_options(from, to, &options).and_then(|t| t.transform_3d(-58.8281, 69.9478, 200.0));
        assert!(matches!(result, Err(terrio_crs::Error::NoOperation(_))), "{result:?}");
    }
}

/// Without a geoid model, the only transformations between two CRSs are used for every point, also
/// outside their area, as PROJ 9.9.1 does, and not its ballpark.
#[test]
fn a_shift_without_heights_holds_outside_its_area() {
    register_grids();
    let t = Transformer::new(&SpatialRef::parse("EPSG:4322").unwrap(), &SpatialRef::parse("EPSG:4937").unwrap()).unwrap();
    assert_eq!(t.operation_at(0.0, 0.0, 200.0).unwrap().unwrap().name, "WGS 72 to WGS 84 (2) + Inverse of ETRS89 to WGS 84 (1)");
}

/// Without ballparks, the conversions of the file are the same: PROJ made all of them so but those
/// by a longitude rotation, which it takes for a ballpark then, and those from PZ-90.11, which its
/// ballpark alone links to the CRS of Mexico's geoid model.
#[test]
fn heights_through_another_datum_s_geoid_model_need_no_ballpark() {
    register_grids();
    for line in include_str!("data/geoid_model_routes.tsv").lines().filter(|l| !l.contains("EPSG:4801") && !l.contains("EPSG:9475")) {
        let f: Vec<&str> = line.split('\t').collect();
        let n = |i: usize| f[i].parse::<f64>().unwrap();
        let options = TransformOptions { promote_to_3d: f[8] == "3D", allow_ballpark: Some(false), ..Default::default() };
        let t = Transformer::with_options(&SpatialRef::parse(f[0]).unwrap(), &SpatialRef::parse(f[1]).unwrap(), &options).unwrap();
        let (x, y, z) = t.transform_3d(n(2), n(3), n(4)).unwrap_or_else(|e| panic!("{} to {}: {e}", f[0], f[1]));
        let shift = ((x - n(5)) * n(6).to_radians().cos()).hypot(y - n(6)) * 111_195.0;
        assert!(shift < 1e-3 && (z - n(7)).abs() < 1e-4, "{} to {}: {shift} m, height {z}, PROJ {}", f[0], f[1], f[7]);
    }
}

/// From ED50 + Alicante height in Madrid, only PROJ's ballpark reaches the CRS of the geoid model
/// when the grid of ED50 to ETRS89 is missing: without ballparks there is no operation, and the
/// point is refused rather than placed by the ballpark.
#[test]
fn a_geoid_model_beyond_a_ballpark_is_refused_without_ballparks() {
    register_grids();
    for target in ["EPSG:4230", "EPSG:4937", "EPSG:4979"] {
        let (src, dst) = (SpatialRef::parse("EPSG:4230+5782").unwrap(), SpatialRef::parse(target).unwrap());
        let options = TransformOptions { promote_to_3d: true, allow_ballpark: Some(false), ..Default::default() };
        let refused = Transformer::with_options(&src, &dst, &options).and_then(|t| t.transform_3d(-3.7, 40.4, 100.0));
        assert!(matches!(refused, Err(terrio_crs::Error::NoOperation(_))), "{target}: {refused:?}");
    }
}

/// From ETRS89 to Monte Mario (Rome) + NGF-IGN69 height without ballparks, no transformation reaches
/// the national realizations of ETRS89 from Monte Mario: PROJ 9.9.1 uses ETRS89's own geoid model.
#[test]
fn etrs89_s_own_geoid_model_is_used_when_only_ballparks_reach_the_national_ones() {
    register_grids();
    let (src, dst) = (SpatialRef::parse("EPSG:4937").unwrap(), SpatialRef::parse("EPSG:4806+5720").unwrap());
    let options = TransformOptions { allow_ballpark: Some(false), ..Default::default() };
    let (x, y, z) = Transformer::with_options(&src, &dst, &options).unwrap().transform_3d(7.011, 44.8581, 200.0).unwrap();
    assert!((x + 5.440909063094041).abs() < 1e-8 && (y - 44.85745201700012).abs() < 1e-8 && (z - 185.0).abs() < 1e-4, "{x}, {y}, {z}");
}

/// Off the coast of Italy, outside the area of Monte Mario (Rome) to WGS 84 (1), PROJ 9.9.1 still
/// goes through the geoid model of WGS 84 without ballparks, as it then has no heights to keep.
#[test]
fn without_ballparks_no_shift_with_kept_heights_goes_before_a_geoid_model() {
    register_grids();
    let (etrs89, heights) = (SpatialRef::parse("EPSG:4937").unwrap(), SpatialRef::parse("EPSG:4806+5773").unwrap());
    let options = TransformOptions { allow_ballpark: Some(false), ..Default::default() };
    let t = Transformer::with_options(&etrs89, &heights, &options).unwrap();
    let (x, y, z) = t.transform_3d(12.0682, 41.3002, 200.0).unwrap();
    assert!((x + 0.38393608374837557).abs() < 1e-8 && (y - 41.29956630144872).abs() < 1e-8 && (z - 189.0).abs() < 1e-4, "{x}, {y}, {z}");
}
