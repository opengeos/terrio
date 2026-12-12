// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! When a vertical transformation's grid counts as available (network on) but fails to download,
//! `Transformer::transform_3d` stops with an error rather than falling through to a secondary
//! transformation or silently returning the unchanged ballpark height, matching PROJ 9.9.0's
//! `proj_trans` behavior on a network error. Its own test binary: the grid transport and network
//! setting are process-wide.
#![cfg(all(feature = "grid-transport", not(target_family = "wasm")))]

use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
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
    fn open(&self, _: &str) -> io::Result<Box<dyn GridStream>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(io::ErrorKind::NotFound.into())
    }
}

/// Stream that serves TIFF headers/IFD metadata cleanly but returns an I/O error whenever the
/// caller reads the pixel strip bytes, exercising lazy remote pixel-block failure handling.
struct FailOnPixelStream {
    inner: Cursor<Vec<u8>>,
    strip_start: u64,
    strip_end: u64,
    pixel_errors: Arc<AtomicUsize>,
}

impl Read for FailOnPixelStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pos = self.inner.position();
        let end = pos.saturating_add(buf.len() as u64);
        if pos < self.strip_end && end > self.strip_start {
            self.pixel_errors.fetch_add(1, Ordering::SeqCst);
            return Err(io::Error::new(io::ErrorKind::ConnectionReset, "simulated remote pixel block failure"));
        }
        self.inner.read(buf)
    }
}

impl Seek for FailOnPixelStream {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

struct FailOnPixelTransport {
    bytes: Vec<u8>,
    strip_start: u64,
    strip_end: u64,
    pixel_errors: Arc<AtomicUsize>,
}

impl GridTransport for FailOnPixelTransport {
    fn open(&self, _: &str) -> io::Result<Box<dyn GridStream>> {
        Ok(Box::new(FailOnPixelStream {
            inner: Cursor::new(self.bytes.clone()),
            strip_start: self.strip_start,
            strip_end: self.strip_end,
            pixel_errors: self.pixel_errors.clone(),
        }))
    }
}

/// Minimal 2x2 GeoTIFF height shift grid with 5-degree pixels from (-105, 45), covering
/// [-105, -95] x [35, 45] with a +1.5 m shift.
fn constant_shift_tif(shift_m: f32) -> Vec<u8> {
    use tiff::{
        encoder::{TiffEncoder, colortype::Gray32Float},
        tags::Tag,
    };
    let mut bytes = Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
        image.encoder().write_tag(Tag::ModelPixelScaleTag, &[5.0_f64, 5.0, 0.0][..]).unwrap();
        image.encoder().write_tag(Tag::ModelTiepointTag, &[0.0_f64, 0.0, 0.0, -105.0, 45.0, 0.0][..]).unwrap();
        image.write_data(&[shift_m; 4]).unwrap();
    }
    bytes.into_inner()
}

fn pixel_strip_range(bytes: &[u8]) -> (u64, u64) {
    use tiff::{decoder::Decoder, tags::Tag};
    let mut dec = Decoder::new(Cursor::new(bytes)).unwrap();
    let offset = dec.find_tag(Tag::StripOffsets).unwrap().unwrap().into_u64_vec().unwrap()[0];
    let count = dec.find_tag(Tag::StripByteCounts).unwrap().unwrap().into_u64_vec().unwrap()[0];
    (offset, offset + count)
}

#[test]
fn a_vertical_grid_that_fails_to_download_fails_the_point_as_proj_does() {
    terrio_crs::set_grid_search_paths(Some(Vec::new()));
    terrio_crs::set_network_enabled(Some(true));

    // NGVD29 height (m) to NAVD88 height (m) over central US: VERTCON central grid
    // (`us_noaa_vertconc.tif`). Same NAD83 horizontal CRS so only the vertical step runs.
    let src = SpatialRef::parse("EPSG:4269+7968").unwrap();
    let dst = SpatialRef::parse("EPSG:4269+5703").unwrap();

    // 1. Opening the grid fails outright (404 / unreachable): must fail the point rather than
    // falling back to unchanged ballpark height.
    let attempts = Arc::new(AtomicUsize::new(0));
    network::set_grid_transport(Arc::new(Unreachable(attempts.clone())));
    let t = Transformer::new(&src, &dst).unwrap();
    let err = t.transform_3d(-100.0, 40.0, 100.0).unwrap_err();
    assert!(matches!(err, Error::Crs(_)), "unexpected error on open failure: {err:?}");
    assert!(attempts.load(Ordering::SeqCst) > 0);

    // 2. Metadata loads over remote range requests, but lazy pixel-block read fails with an I/O
    // error: must also fail the point instead of falling back to unchanged ballpark height.
    terrio_crs::reset_grid_cache();
    let grid_bytes = constant_shift_tif(1.5);
    let (strip_start, strip_end) = pixel_strip_range(&grid_bytes);
    let pixel_errors = Arc::new(AtomicUsize::new(0));
    network::set_grid_transport(Arc::new(FailOnPixelTransport {
        bytes: grid_bytes.clone(),
        strip_start,
        strip_end,
        pixel_errors: pixel_errors.clone(),
    }));
    let t = Transformer::new(&src, &dst).unwrap();
    let err = t.transform_3d(-100.0, 40.0, 100.0).unwrap_err();
    assert!(matches!(err, Error::Crs(_)), "unexpected error on pixel block failure: {err:?}");
    assert!(pixel_errors.load(Ordering::SeqCst) > 0);

    // 2b. Because `fetch_failed` is tracked per grid name until cache reset or grid registration,
    // a subsequent point outside the synthetic [-105, -95] x [35, 45] grid extent (still inside
    // VERTCON central's area of use) also returns an error without triggering another remote
    // pixel read, rather than silently falling through to ballpark.
    let errors_before = pixel_errors.load(Ordering::SeqCst);
    let out_of_coverage = t.transform_3d(-92.0, 40.0, 100.0).unwrap_err();
    assert!(matches!(out_of_coverage, Error::Crs(_)), "expected sticky per-grid error on out-of-coverage point, got: {out_of_coverage:?}");
    assert_eq!(pixel_errors.load(Ordering::SeqCst), errors_before, "out-of-coverage point should not trigger a pixel read");

    // 3. Once the grid is registered in memory, the prior failed download no longer counts and
    // the vertical shift applies cleanly on the same `Transformer` (testing in-place epoch refresh).
    terrio_crs::register_grid("us_noaa_vertconc.tif", grid_bytes);
    let (_, _, z) = t.transform_3d(-100.0, 40.0, 100.0).unwrap();
    assert!((z - 101.5).abs() < 1e-4, "expected 101.5, got {z}");
}
