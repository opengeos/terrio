// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Datum shifts to the CRS of a geoid model are sorted as PROJ does, with few grids installed. Its
//! own test binary: the registered grids are process-wide.

use std::io::Cursor;
use terrio_crs::{SpatialRef, TransformOptions, Transformer};
use tiff::encoder::colortype::{Gray32Float, RGB32Float};

/// A grid of 2 × 2 nodes over the whole world, read as pixel-is-point, of one value in every band:
/// one for a geoid model, three for a datum shift.
fn constant_grid<C: tiff::encoder::colortype::ColorType<Inner = f32>>(bands: usize, value: f32) -> Vec<u8> {
    use tiff::{encoder::TiffEncoder, tags::Tag};
    let mut bytes = Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
        let mut image = encoder.new_image::<C>(2, 2).unwrap();
        image.encoder().write_tag(Tag::ModelPixelScaleTag, &[360.0_f64, 180.0, 0.0][..]).unwrap();
        image.encoder().write_tag(Tag::ModelTiepointTag, &[0.0_f64, 0.0, 0.0, -180.0, 90.0, 0.0][..]).unwrap();
        image.write_data(&vec![value; 4 * bands]).unwrap();
    }
    bytes.into_inner()
}

fn register_grids() {
    terrio_crs::set_grid_search_paths(Some(Vec::new()));
    terrio_crs::set_network_enabled(Some(false));
    for (name, height) in
        [("at_bev_GEOID_GRS80_Oesterreich.tif", 32.0), ("au_ga_AUSGeoid09_V1.01.tif", 33.0), ("au_ga_AUSGeoid2020_20180201.tif", 34.0)]
    {
        terrio_crs::register_grid(name, constant_grid::<Gray32Float>(1, height));
    }
    for name in ["ch_swisstopo_CHENyx06_ETRS.tif", "au_icsm_A66_National_13_09_01.tif"] {
        terrio_crs::register_grid(name, constant_grid::<RGB32Float>(3, 3.6));
    }
}

/// Every operation here needs the grid of Austria's geoid model: PROJ 9.9.1 then takes the more
/// accurate CH1903 to WGS 84 (3), though it needs a grid too, where sorting the datum shifts by
/// their own grids puts (2), which needs none, first.
#[test]
fn a_datum_shift_by_a_grid_goes_first_beside_a_geoid_model() {
    register_grids();
    for (src, dst, (tx, ty, tz)) in [
        ("EPSG:4149+9274", "EPSG:4937", (9.986899999996423, 47.148299999996425, 232.0)),
        ("EPSG:4937", "EPSG:4149+9274", (9.98490000000359, 47.146300000003585, 168.0)),
    ] {
        let t = Transformer::new(&SpatialRef::parse(src).unwrap(), &SpatialRef::parse(dst).unwrap()).unwrap();
        let (x, y, z) = t.transform_3d(9.9859, 47.1473, 200.0).unwrap();
        assert!((x - tx).abs() < 1e-8 && (y - ty).abs() < 1e-8 && (z - tz).abs() < 1e-4, "{src} to {dst}: {x}, {y}, {z}");
    }
}

/// From AGD66 + AHD height, PROJ 9.9.1 goes through the geoid model of GDA94, also without
/// ballparks. The only transformation left to the CRS of the other, AGD66 to GDA2020 (1), is of the
/// Australian Capital Territory: out of it, its accuracy does not rank that model.
#[test]
fn without_ballparks_a_datum_shift_out_of_its_area_does_not_rank_a_geoid_model() {
    register_grids();
    for (src, dst, (tx, ty, tz)) in [
        ("EPSG:4202+5711", "EPSG:4979", (132.90099999999643, -23.19900000000358, 233.0)),
        ("EPSG:4979", "EPSG:4202+5711", (132.89900000000355, -23.20099999999643, 167.0)),
    ] {
        let options = TransformOptions { allow_ballpark: Some(false), ..Default::default() };
        let t = Transformer::with_options(&SpatialRef::parse(src).unwrap(), &SpatialRef::parse(dst).unwrap(), &options).unwrap();
        let (x, y, z) = t.transform_3d(132.9, -23.2, 200.0).unwrap();
        assert!((x - tx).abs() < 1e-8 && (y - ty).abs() < 1e-8 && (z - tz).abs() < 1e-4, "{src} to {dst}: {x}, {y}, {z}");
    }
}
