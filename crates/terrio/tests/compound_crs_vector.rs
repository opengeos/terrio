// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Vector layers read from a file in a compound CRS keep it in the files written from them, as
//! GDAL 3.13.3 does, whatever the dimension of their geometries.
#![cfg(all(feature = "sqlite", feature = "flatgeobuf", feature = "parquet"))]

use terrio::vector::{Coord, Geometry, Layer};

fn write(layer: &Layer, path: &str) {
    terrio::write_vector(std::slice::from_ref(layer), path, &Default::default()).unwrap_or_else(|e| panic!("{path}: {e}"));
}

fn read(path: &str) -> Layer {
    terrio::open_vector(path, &Default::default()).unwrap_or_else(|e| panic!("{path}: {e}")).layers.remove(0)
}

#[test]
fn a_converted_layer_keeps_its_compound_crs() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    // RD + NAP height, British National Grid + ODN height, NAD83 + NAVD88 height, WGS 84 + EGM2008.
    for (code, horizontal) in [(7415, 28992), (7405, 27700), (5498, 4269), (9518, 4326)] {
        for z in [None, Some(7.0)] {
            let point = Geometry::Point(Coord { x: 5.0, y: 52.0, z, m: None });
            let mut layer = Layer::new("points");
            layer.add_feature(Some(point.clone()), &[]).unwrap();
            layer.set_crs_epsg(Some(code));
            let source = path(&format!("{code}_{}.gpkg", z.is_some()));
            write(&layer, &source);
            let source = read(&source);
            for ext in ["gpkg", "fgb", "geojson", "gml", "parquet", "shp"] {
                let out = path(&format!("{code}_{}_out.{ext}", z.is_some()));
                write(&source, &out);
                let back = read(&out);
                // A `.prj` holds the horizontal CRS.
                assert_eq!(back.crs_epsg(), Some(if ext == "shp" { horizontal } else { code }), "{out}");
                assert_eq!(back.features[0].geometry.as_ref(), Some(&point), "{out}");
            }
        }
    }
}
