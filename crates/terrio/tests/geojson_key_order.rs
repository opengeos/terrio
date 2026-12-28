// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! GeoJSON read and written with and without the `json-order` feature: a target of its own, as CI
//! runs it by name in a build without the default features.

use serde_json::json;
use terrio::memory::{open_vector_bytes, write_vector_bytes};

/// The fields are in the order of the file with `json-order` and sorted without it, and the file
/// written is valid, one feature to a line, either way.
#[test]
fn geojson_is_valid_whatever_the_order_of_its_keys() {
    let point = json!({"type": "Point", "coordinates": [1.5, 2.5]});
    let text = br#"{"type":"FeatureCollection","name":"a","features":[
        {"type":"Feature","properties":{"z":1,"a":"x"},"geometry":{"type":"Point","coordinates":[1.5,2.5]}},
        {"type":"Feature","properties":{"z":2,"a":"y"},"geometry":null}]}"#;
    let mut layers = open_vector_bytes(text.to_vec(), "a.geojson", &Default::default()).unwrap().layers;
    let names: Vec<_> = layers[0].schema.fields().iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, if cfg!(feature = "json-order") { ["z", "a"] } else { ["a", "z"] });
    for count in [2, 0] {
        layers[0].features.truncate(count);
        let written = String::from_utf8(write_vector_bytes(&layers, "a.geojson", &Default::default()).unwrap()).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&written).unwrap_or_else(|e| panic!("{e}: {written}"));
        assert_eq!((&doc["type"], &doc["name"]), (&json!("FeatureCollection"), &json!("a")));
        let features = doc["features"].as_array().unwrap();
        assert_eq!((features.len(), written.trim_end().lines().count()), (count, count + 1), "{written}");
        if let [first, second] = &features[..] {
            assert_eq!((&first["properties"], &first["geometry"]), (&json!({"z": 1, "a": "x"}), &point));
            assert_eq!((&second["properties"], &second["geometry"]), (&json!({"z": 2, "a": "y"}), &json!(null)));
        }
    }
}
