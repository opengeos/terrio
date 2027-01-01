// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Datum shifts beside heights no geoid model converts, as its grid is missing, are PROJ's. Its own
//! test binary: grid search paths are process-wide.

use terrio_crs::{SpatialRef, Transformer};

/// PROJ 9.9.1 sorts the chains by the areas of the CRSs without their heights, which puts PZ-90 to
/// WGS 84 (1) before (2), but looks up the transformations by the areas with them: none of ED50 to
/// ETRS89 reaches Belfast height's, so that it goes through WGS 84 there.
#[test]
fn datum_shifts_beside_kept_heights_are_proj_s() {
    terrio_crs::set_grid_search_paths(Some(Vec::new()));
    terrio_crs::set_network_enabled(Some(false));
    for (src, dst, (x, y), (tx, ty)) in [
        ("EPSG:4937", "EPSG:4740+7700", (24.3339, 56.9526), (24.333878888888893, 56.952592264164124)),
        ("EPSG:4740+7700", "EPSG:4937", (24.3339, 56.9526), (24.333921111111113, 56.95260773669208)),
        ("EPSG:4230+5732", "EPSG:4937", (-6.8452, 54.702), (-6.846837404646134, 54.70114425153422)),
    ] {
        let t = Transformer::new(&SpatialRef::parse(src).unwrap(), &SpatialRef::parse(dst).unwrap()).unwrap();
        let (px, py, pz) = t.transform_3d(x, y, 200.0).unwrap();
        assert!((px - tx).abs() < 1e-8 && (py - ty).abs() < 1e-8 && pz == 200.0, "{src} to {dst}: {px}, {py}, {pz}");
    }
}
