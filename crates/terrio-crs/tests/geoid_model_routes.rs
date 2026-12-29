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
use terrio_crs::{SpatialRef, Transformer};

/// As in the script.
const GRIDS: [(&str, f32); 17] = [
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

#[test]
fn heights_through_another_datum_s_geoid_model_are_proj_s() {
    terrio_crs::set_grid_search_paths(Some(Vec::new()));
    terrio_crs::set_network_enabled(Some(false));
    for (name, value) in GRIDS {
        terrio_crs::register_grid(name, constant_grid(value));
    }
    let (mut checked, mut wrong) = (0, Vec::new());
    for line in include_str!("data/geoid_model_routes.tsv").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let n = |i: usize| f[i].parse::<f64>().unwrap();
        let t = Transformer::new(&SpatialRef::parse(f[0]).unwrap(), &SpatialRef::parse(f[1]).unwrap()).unwrap();
        let (x, y, z) = t.transform_3d(n(2), n(3), n(4)).unwrap();
        let shift = ((x - n(5)) * n(6).to_radians().cos()).hypot(y - n(6)) * 111_195.0;
        if !shift.is_finite() || !z.is_finite() || shift > 1e-3 || (z - n(7)).abs() > 1e-4 {
            let name = t.operation_at(n(2), n(3), n(4)).unwrap().map(|o| o.name);
            wrong.push(format!("{} to {}: {shift:.4} m, height {z}, PROJ {}: {name:?}", f[0], f[1], f[7]));
        }
        checked += 1;
    }
    assert_eq!(checked, 36);
    assert!(wrong.is_empty(), "{} of {checked}:\n{}", wrong.len(), wrong.join("\n"));
}
