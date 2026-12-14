// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! `open_vector` of a remote FlatGeobuf without a spatial filter decodes the layer from the file's
//! features as they arrive: the file is neither downloaded to a temporary copy nor held in memory
//! beside the layer. Shown by pointing the temporary directory at a path that does not exist (a
//! copy cannot be made there), in a test binary of its own because it sets that variable; the
//! layer is the one the local file gives, from a request for the header and one for the features.

#![cfg(all(not(target_family = "wasm"), feature = "remote", feature = "flatgeobuf"))]

#[path = "common/serve.rs"]
mod serve;
use serve::serve;
use std::sync::atomic::Ordering;
use terrio::{Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, VectorOpenOptions};

fn zones(n: usize) -> Layer {
    let mut layer = Layer::new("zones").with_epsg(4326);
    layer.add_field(FieldDef::new("name", FieldType::Text));
    layer.add_field(FieldDef::new("i", FieldType::Integer));
    for k in 0..n {
        let x = -100.0 + k as f64 * 0.01;
        let geometry = (k % 9 != 0).then(|| Geometry::point(x, 40.0 + (k % 7) as f64));
        layer.push(Feature {
            fid: k as u64,
            geometry,
            attributes: vec![FieldValue::Text(format!("zone {k}")), FieldValue::Integer(k as i64 * 3 - 20)],
        });
    }
    layer
}

#[test]
fn a_remote_flatgeobuf_opens_from_its_features_as_they_arrive() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("zones.fgb");
    terrio::write_vector(&[zones(5000)], local.to_str().unwrap(), &Default::default()).unwrap();
    let file_len = std::fs::metadata(&local).unwrap().len();
    let (base, requests, sent) = serve(dir.path().to_path_buf());
    let url = format!("{base}/zones.fgb");
    let options = VectorOpenOptions::default();
    let want = terrio::open_vector(local.to_str().unwrap(), &options).unwrap();

    // No temporary directory to hold a copy in.
    let absent = dir.path().join("no-such-directory");
    // SAFETY: the one test of this binary, so no other thread reads the environment.
    unsafe { std::env::set_var("TMPDIR", &absent) };
    let got = terrio::open_vector(&url, &options);
    unsafe { std::env::remove_var("TMPDIR") };
    let got = got.unwrap();
    assert!(!absent.exists());

    assert_eq!(got.driver, want.driver);
    let (got, want) = (&got.layers[0], &want.layers[0]);
    assert_eq!(got.features.len(), 5000);
    assert_eq!((got.name.as_str(), got.crs_epsg(), got.geom_type), (want.name.as_str(), want.crs_epsg(), want.geom_type));
    assert_eq!(got.schema.fields().len(), want.schema.fields().len());
    for (g, w) in got.features.iter().zip(&want.features) {
        assert_eq!((g.fid, &g.attributes, &g.geometry), (w.fid, &w.attributes, &w.geometry));
    }

    // The header and the features, in no more than the file's bytes.
    let (gets, bytes) = (requests.load(Ordering::SeqCst), sent.load(Ordering::SeqCst));
    assert!(gets <= 3, "{gets} requests");
    assert!(bytes <= file_len, "{bytes} bytes sent of a {file_len}-byte file");
}
