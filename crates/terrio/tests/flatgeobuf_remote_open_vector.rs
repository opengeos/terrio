// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! `open_vector` of a remote FlatGeobuf whose features are all wanted (without a spatial filter, or
//! with one that contains the file's extent) decodes the layer from the features as they arrive:
//! the file is neither downloaded to a temporary copy nor held in memory beside the layer. Shown by
//! pointing the temporary directory at a path that does not exist (a copy cannot be made there), in
//! a test binary of its own because it sets that variable. The layer, its declared Z and M, and the
//! feature range and layer selection it honours are the local file's. Its layer is listed from its
//! header.

#![cfg(all(not(target_family = "wasm"), feature = "remote", feature = "flatgeobuf"))]

#[path = "common/serve.rs"]
mod serve;
use serve::serve;
use std::sync::atomic::Ordering;
use terrio::vector::Coord;
use terrio::{Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, VectorDataset, VectorOpenOptions};

const COUNT: usize = 5000;

/// Points with Z and/or M: all with a geometry, which the writer needs to build a spatial index.
fn zones(z: bool, m: bool) -> Layer {
    let mut layer = Layer::new("zones").with_epsg(4326);
    layer.add_field(FieldDef::new("name", FieldType::Text));
    layer.add_field(FieldDef::new("i", FieldType::Integer));
    for k in 0..COUNT {
        let x = -100.0 + k as f64 * 0.01;
        let coord = Coord { x, y: 40.0 + (k % 7) as f64, z: z.then_some(k as f64 / 4.0), m: m.then_some(k as f64 * 2.0) };
        layer.push(Feature {
            fid: k as u64,
            geometry: Some(Geometry::Point(coord)),
            attributes: vec![FieldValue::Text(format!("zone {k}")), FieldValue::Integer(k as i64 * 3 - 20)],
        });
    }
    layer
}

fn same_layer(got: &VectorDataset, want: &VectorDataset, what: &str) {
    assert_eq!(got.driver, want.driver, "{what}");
    assert_eq!((got.layers.len(), want.layers.len()), (1, 1), "{what}");
    let (got, want) = (&got.layers[0], &want.layers[0]);
    assert_eq!((got.name.as_str(), got.crs_epsg(), got.geom_type), (want.name.as_str(), want.crs_epsg(), want.geom_type), "{what}");
    assert_eq!(got.extent, want.extent, "{what}");
    assert_eq!(got.schema.fields().len(), want.schema.fields().len(), "{what}");
    assert_eq!(got.features.len(), want.features.len(), "{what}");
    for (g, w) in got.features.iter().zip(&want.features) {
        assert_eq!((g.fid, &g.attributes, &g.geometry), (w.fid, &w.attributes, &w.geometry), "{what}");
    }
}

/// The size of a packed R-tree index over `count` features (nodes of 40 bytes, 16 to a parent).
fn index_bytes(mut count: u64) -> u64 {
    let mut nodes = count;
    while count > 1 {
        count = count.div_ceil(16);
        nodes += count;
    }
    nodes * 40
}

/// The geometry type the schema of the file at `path` declares.
fn declared_type(path: &str) -> String {
    terrio::ops::vector_schema::export_schema_path(path, &[]).unwrap().layers[0].geometry_fields[0].geometry_type.clone()
}

#[test]
fn a_remote_flatgeobuf_opens_from_its_features_as_they_arrive() {
    let dir = tempfile::tempdir().unwrap();
    let kinds =
        [("plain", false, false, "Point"), ("z", true, false, "PointZ"), ("m", false, true, "PointM"), ("zm", true, true, "PointZM")];
    for (name, z, m, _) in kinds {
        let path = dir.path().join(format!("{name}.fgb"));
        terrio::write_vector(&[zones(z, m)], path.to_str().unwrap(), &Default::default()).unwrap();
    }
    // No temporary directory to hold a copy in: set before the server starts a thread.
    let absent = dir.path().join("no-such-directory");
    // SAFETY: nothing else runs yet in this test binary's one test.
    unsafe { std::env::set_var("TMPDIR", &absent) };
    let (base, requests, sent) = serve(dir.path().to_path_buf());

    for (name, _, _, geometry_type) in kinds {
        let local = dir.path().join(format!("{name}.fgb")).to_string_lossy().into_owned();
        let url = format!("{base}/{name}.fgb");
        let file_len = std::fs::metadata(&local).unwrap().len();

        // Every feature: the local file's layer and declared dimensions, from a request for the
        // header and one for the features.
        requests.store(0, Ordering::SeqCst);
        sent.store(0, Ordering::SeqCst);
        let got = terrio::open_vector(&url, &Default::default()).unwrap();
        let want = terrio::open_vector(&local, &Default::default()).unwrap();
        same_layer(&got, &want, name);
        assert_eq!(got.layers[0].features.len(), COUNT);
        let (gets, bytes) = (requests.load(Ordering::SeqCst), sent.load(Ordering::SeqCst));
        // The first 16 KiB, which hold the header, and the features: not the index.
        assert_eq!(gets, 2, "{name}");
        assert!(bytes <= file_len - index_bytes(COUNT as u64) + 16_384 && bytes < file_len, "{name}: {bytes} bytes of {file_len}");
        assert_eq!(declared_type(&url), geometry_type);
        assert_eq!(declared_type(&local), geometry_type);

        // Its layer is listed from its header alone: the first bytes, not a copy of the file. (A
        // query string the server ignores: the reads above left the header in the cache.)
        requests.store(0, Ordering::SeqCst);
        sent.store(0, Ordering::SeqCst);
        assert_eq!(terrio::list_layers(&format!("{url}?listed")).unwrap(), terrio::list_layers(&local).unwrap(), "{name}");
        let (gets, bytes) = (requests.load(Ordering::SeqCst), sent.load(Ordering::SeqCst));
        assert!(gets == 1 && bytes <= 16_384, "{name}: listing took {gets} requests and {bytes} bytes of {file_len}");

        // A bbox that contains the extent keeps every feature with a geometry, read without the index.
        let covering = VectorOpenOptions { spatial_filter: Some((-101.0, 39.0, -49.0, 47.0)), ..Default::default() };
        requests.store(0, Ordering::SeqCst);
        let got = terrio::open_vector(&url, &covering).unwrap();
        same_layer(&got, &terrio::open_vector(&local, &covering).unwrap(), name);
        assert!(requests.load(Ordering::SeqCst) <= 2, "{name}: a bbox containing the extent");

        // A feature range, and a layer that is not in the file.
        let ranged = VectorOpenOptions { skip_features: 10, max_features: Some(500), ..Default::default() };
        let got = terrio::open_vector(&url, &ranged).unwrap();
        same_layer(&got, &terrio::open_vector(&local, &ranged).unwrap(), name);
        assert_eq!(got.layers[0].features.len(), 500);
        assert_eq!(got.layers[0].features[0].fid, 10);
        let wrong = VectorOpenOptions { layers: vec!["nope".into()], ..Default::default() };
        for path in [&url, &local] {
            let err = terrio::open_vector(path, &wrong).err().unwrap().to_string();
            assert!(err.contains("no layer named nope"), "{name}: {err}");
        }
    }

    // An unindexed file (containing features without geometry so the writer omits the spatial
    // index) also opens without a bbox from the stream in two requests and no temporary copy.
    let mut unindexed = Layer::new("unindexed").with_epsg(4326);
    unindexed.add_field(FieldDef::new("i", FieldType::Integer));
    for k in 0..500usize {
        unindexed.push(Feature {
            fid: k as u64,
            geometry: (k % 9 != 0).then(|| Geometry::point(-100.0 + k as f64 * 0.01, 40.0)),
            attributes: vec![FieldValue::Integer(k as i64)],
        });
    }
    let unindexed_local = dir.path().join("unindexed.fgb");
    terrio::write_vector(&[unindexed], unindexed_local.to_str().unwrap(), &Default::default()).unwrap();
    let unindexed_len = std::fs::metadata(&unindexed_local).unwrap().len();
    let unindexed_url = format!("{base}/unindexed.fgb");
    requests.store(0, Ordering::SeqCst);
    sent.store(0, Ordering::SeqCst);
    let got = terrio::open_vector(&unindexed_url, &Default::default()).unwrap();
    let want = terrio::open_vector(unindexed_local.to_str().unwrap(), &Default::default()).unwrap();
    same_layer(&got, &want, "unindexed");
    assert_eq!(requests.load(Ordering::SeqCst), 2, "unindexed");
    assert!(sent.load(Ordering::SeqCst) <= unindexed_len, "unindexed bytes");

    // A URL whose file name is normalized on download (e.g., Windows-reserved `CON.fgb` ->
    // `download-CON.fgb`) retains the normalized filename-stem alias alongside the declared
    // header name and the raw URL stem.
    #[cfg(not(windows))]
    {
        let mut reserved = Layer::new("layer").with_epsg(4326);
        reserved.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: Vec::new() });
        let reserved_local = dir.path().join("CON.fgb");
        terrio::write_vector(&[reserved], reserved_local.to_str().unwrap(), &Default::default()).unwrap();
        let reserved_url = format!("{base}/CON.fgb");
        let default_got = terrio::open_vector(&reserved_url, &Default::default()).unwrap();
        assert_eq!(default_got.layers[0].name, "download-CON");
        for alias in ["download-CON", "CON", "layer"] {
            let opts = VectorOpenOptions { layers: vec![alias.into()], ..Default::default() };
            let got = terrio::open_vector(&reserved_url, &opts).unwrap();
            assert_eq!(got.layers[0].name, "download-CON", "alias {alias}");
            assert_eq!(got.layers[0].features.len(), 1, "alias {alias}");
        }
        for bad_layers in [vec!["nope".into()], vec!["download-CON".into(), "nope".into()]] {
            let err = terrio::open_vector(&reserved_url, &VectorOpenOptions { layers: bad_layers, ..Default::default() })
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("no layer named nope"), "{err}");
        }
    }
}
