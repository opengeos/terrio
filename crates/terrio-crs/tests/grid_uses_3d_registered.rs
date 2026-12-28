// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! An application that registers the grids `Transformer::best_operation_grids_3d_at` lists, until
//! none is missing, gets PROJ's heights. Its own test binary: the only grids are those registered.
//! It needs the grids of `scripts/fetch_test_data.sh`, and is skipped without `TERRIO_TEST_DATA`.

use terrio_crs::{SpatialRef, TransformOptions, Transformer};

#[test]
fn heights_are_proj_s_once_the_grids_listed_are_registered() {
    let Some(dir) = std::env::var_os("TERRIO_TEST_DATA").map(|d| std::path::PathBuf::from(d).join("grids")) else { return };
    if !dir.join("us_noaa_g1999u06.tif").exists() {
        eprintln!("the grids are missing: run scripts/fetch_test_data.sh");
        return;
    }
    terrio_crs::set_grid_search_paths(Some(Vec::new()));
    terrio_crs::set_network_enabled(Some(false));
    // PROJ 9.9.1 with every grid present (`scripts/gen_grid_uses_3d.py`). NAVD88 height has
    // geoid models on several realizations of NAD83: GEOID18, registered for the second pair, is
    // there for the third, which PROJ places by GEOID99 all the same.
    for (source, target, (x, y), expected, tol) in [
        ("EPSG:4979", "EPSG:4326+5773", (10.0, 50.0), (10.0, 50.0, 51.97064971923828), 1e-8),
        ("EPSG:6319", "EPSG:4269+5703", (-100.0, 40.0), (-100.00000087469495, 40.000001134896976, 124.55540084840055), 1e-8),
        ("EPSG:4979", "EPSG:4269+5703", (-100.0, 40.0), (-99.99999202172819, 39.99999443905631, 125.47826193785866), 1e-8),
        ("EPSG:4979", "EPSG:7405", (-2.0, 54.0), (400097.95025919745, 455994.93531186134, 49.115898923039296), 1e-3),
    ] {
        let (src, dst) = (SpatialRef::parse(source).unwrap(), SpatialRef::parse(target).unwrap());
        let mut rounds = 0;
        loop {
            let uses = Transformer::new(&src, &dst).unwrap().best_operation_grids_3d_at(x, y, 100.0).unwrap();
            assert!(!uses.is_empty(), "{source} to {target}");
            let missing: Vec<_> = uses.into_iter().filter(|g| !g.available).collect();
            if missing.is_empty() {
                break;
            }
            for g in missing {
                terrio_crs::register_grid(&g.name, std::fs::read(dir.join(&g.name)).unwrap_or_else(|e| panic!("{}: {e}", g.name)));
            }
            rounds += 1;
            assert!(rounds < 5, "{source} to {target}: grids still missing");
        }
        let strict = TransformOptions { allow_ballpark: Some(false), ..Default::default() };
        let (px, py, pz) = Transformer::with_options(&src, &dst, &strict).unwrap().transform_3d(x, y, 100.0).unwrap();
        let close = (px - expected.0).abs() < tol && (py - expected.1).abs() < tol && (pz - expected.2).abs() < 1e-3;
        assert!(close, "{source} to {target}: {px} {py} {pz}, PROJ {expected:?}");
    }
}
