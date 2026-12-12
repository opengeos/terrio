// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! When a vertical transformation's grid counts as available (network on) but fails to download,
//! `Transformer::transform_3d` stops with an error rather than falling through to a secondary
//! transformation or silently returning the unchanged ballpark height, matching PROJ 9.9.0's
//! `proj_trans` behavior on a network error. Its own test binary: the grid transport and network
//! setting are process-wide.
#![cfg(all(feature = "grid-transport", not(target_family = "wasm")))]

use std::{
    io::Cursor,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use terrio_crs::{
    Error, SpatialRef, Transformer,
    network::{self, GridStream, GridTransport},
};

struct Unreachable(Arc<AtomicUsize>);
impl GridTransport for Unreachable {
    fn open(&self, _: &str) -> std::io::Result<Box<dyn GridStream>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(std::io::ErrorKind::NotFound.into())
    }
}

/// Minimal 2x2 GeoTIFF height shift grid covering [-105, -95] x [35, 45] with a +1.5 m shift.
fn constant_shift_tif(shift_m: f32) -> Vec<u8> {
    use tiff::{
        encoder::{TiffEncoder, colortype::Gray32Float},
        tags::Tag,
    };
    let mut bytes = Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
        image.encoder().write_tag(Tag::ModelPixelScaleTag, &[10.0_f64, 10.0, 0.0][..]).unwrap();
        image.encoder().write_tag(Tag::ModelTiepointTag, &[0.0_f64, 0.0, 0.0, -105.0, 45.0, 0.0][..]).unwrap();
        image.write_data(&[shift_m; 4]).unwrap();
    }
    bytes.into_inner()
}

#[test]
fn a_vertical_grid_that_fails_to_download_fails_the_point_as_proj_does() {
    terrio_crs::set_grid_search_paths(Some(Vec::new()));
    terrio_crs::set_network_enabled(Some(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    network::set_grid_transport(Arc::new(Unreachable(attempts.clone())));

    // NGVD29 height (m) to NAVD88 height (m) over central US: VERTCON central grid
    // (`us_noaa_vertconc.tif`). Same NAD83 horizontal CRS so only the vertical step runs.
    let src = SpatialRef::parse("EPSG:4269+7968").unwrap();
    let dst = SpatialRef::parse("EPSG:4269+5703").unwrap();
    let t = Transformer::new(&src, &dst).unwrap();

    // Must fail rather than silently returning unchanged z=100.0 via ballpark fallback.
    let err = t.transform_3d(-100.0, 40.0, 100.0).unwrap_err();
    assert!(matches!(err, Error::Crs(_)), "unexpected error: {err:?}");
    assert!(attempts.load(Ordering::SeqCst) > 0);

    // Once the grid is registered in memory, the prior failed download no longer counts and
    // the vertical shift applies cleanly.
    terrio_crs::register_grid("us_noaa_vertconc.tif", constant_shift_tif(1.5));
    let (_, _, z) = t.transform_3d(-100.0, 40.0, 100.0).unwrap();
    assert!((z - 101.5).abs() < 1e-4, "expected 101.5, got {z}");
}
