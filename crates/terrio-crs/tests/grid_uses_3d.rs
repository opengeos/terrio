// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! The grids a point needs with its height, geoid models' included, missing ones too
//! (`Transformer::best_operation_grids_3d_at`). Its own test binary: no grid is found (search paths
//! empty, network off), as in WebAssembly before an application registers grids.
//!
//! `data/grid_uses_3d.tsv` (`scripts/gen_grid_uses_3d.py`): the grids of the operation PROJ 9.9.1
//! uses for each point with every grid present (its network on).

use std::collections::{BTreeMap, BTreeSet};

use terrio_crs::{Error, SpatialRef, TransformOptions, Transformer};

fn offline() {
    terrio_crs::set_grid_search_paths(Some(Vec::new()));
    terrio_crs::set_network_enabled(Some(false));
}

fn listed(source: &str, target: &str, p: (f64, f64, f64)) -> Vec<String> {
    let t = Transformer::new(&SpatialRef::parse(source).unwrap(), &SpatialRef::parse(target).unwrap()).unwrap();
    t.best_operation_grids_3d_at(p.0, p.1, p.2).unwrap().into_iter().map(|g| g.name).collect()
}

/// The targets, all from EPSG:4979, whose grids are not PROJ's, by those terrio lists instead.
const OTHERWISE: &[(&str, &[u32])] = &[
    // PROJ goes to the vertical CRS through another one with a geoid model (DVR90(2023) height,
    // SVS2010 height); terrio does not, and keeps or refuses the height.
    ("-", &[4097, 4098, 4099, 4100, 7416, 7417, 7418, 7419, 7420, 10686, 10687]),
    // NTF to RGF93 v1 by the NTv2 grid, not by the geocentric grid it is made from.
    ("fr_ign_RAF18.tif,fr_ign_ntf_r93.tif", &[5707, 7400, 7421, 7422]),
    ("fr_ign_RAC23.tif,fr_ign_ntf_r93.tif", &[5708]),
    // Baltic 1957 height by the Czech geoid model near the border, not by the Slovak one.
    ("cz_cuzk_CR-2005.tif", &[8360]),
    // Another NAD83 to NAD83(HARN) grid where the areas of several states' hold the point.
    ("us_noaa_g1999u05.tif,us_noaa_nadcon5_nad83_1986_nad83_harn_conus.tif", &[8714]),
    ("us_noaa_g1999u05.tif,us_noaa_nvhpgn.tif", &[8758]),
    // BI height by OSGM15's grid of Great Britain, not its grid of Malin Head: 45 cm apart.
    ("uk_os_OSGM15_GB.tif", &[9922]),
];

#[test]
fn the_grids_of_heights_are_those_proj_uses() {
    offline();
    let otherwise: BTreeMap<String, &str> =
        OTHERWISE.iter().flat_map(|(g, codes)| codes.iter().map(move |c| (format!("EPSG:{c}"), *g))).collect();
    let (mut checked, mut wrong) = (0, Vec::new());
    for line in include_str!("data/grid_uses_3d.tsv").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let (source, target, names) = (f[0], f[1], f[7]);
        let expected = otherwise.get(target).filter(|_| source == "EPSG:4979").copied().unwrap_or(names);
        let got = listed(source, target, (f[2].parse().unwrap(), f[3].parse().unwrap(), 100.0));
        let set = |names: &str| names.split(',').filter(|n| *n != "-").map(String::from).collect::<BTreeSet<_>>();
        if got.iter().cloned().collect::<BTreeSet<_>>() != set(expected) {
            wrong.push(format!("{source} to {target} at ({}, {}): {}, PROJ {names}", f[2], f[3], got.join(",")));
        }
        checked += 1;
    }
    assert!(checked > 400, "{checked}");
    assert!(wrong.is_empty(), "{} of {checked}:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn heights_of_a_geoid_grid_definition_name_the_grid() {
    offline();
    let p = (10.0, 50.0, 100.0);
    assert_eq!(listed("EPSG:4979", "+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx", p), ["us_nga_egm96_15.tif"]);
    // Heights kept by both CRSs, or no height in one: as in 2D.
    assert!(listed("EPSG:4979", "EPSG:4937", p).is_empty());
    assert_eq!(listed("EPSG:4277", "EPSG:4326+5773", (-2.0, 52.6, 0.0)), ["uk_os_OSTN15_NTv2_OSGBtoETRS.tif"]);
    // From geocentric WGS 84 coordinates of (10°, 50°, 100 m), as from geographic ones.
    assert_eq!(listed("EPSG:4978", "EPSG:4326+5773", (4045477.0, 713327.0, 4862865.0)), ["us_nga_egm96_15.tif"]);
}

/// Without any grid of its geoid models, a pair of CRSs is refused with `ALLOW_BALLPARK=NO`, so
/// the grids are asked of a transformer without it.
#[test]
fn a_pair_without_geoid_grids_is_refused_without_the_ballpark() {
    offline();
    let strict = TransformOptions { allow_ballpark: Some(false), ..Default::default() };
    let (src, dst) = (SpatialRef::from_epsg(4979).unwrap(), SpatialRef::parse("EPSG:4326+5773").unwrap());
    let refused = Transformer::with_options(&src, &dst, &strict).and_then(|t| t.transform_3d(10.0, 50.0, 100.0));
    assert!(matches!(refused, Err(Error::NoOperation(_))), "{refused:?}");
}
