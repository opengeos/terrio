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

/// The WKT 2 pyproj 3.8.0 gives a Transverse Mercator without an EPSG code. Its last identifier,
/// 8807, is the parameter "False northing", and also the code of a CRS in Alaska.
const CUSTOM_WKT2: &str = r#"PROJCRS["custom TM",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1,ID["EPSG",9001]]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]]],CONVERSION["unnamed",METHOD["Transverse Mercator",ID["EPSG",9807]],PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],PARAMETER["Longitude of natural origin",-93.5,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],PARAMETER["Scale factor at natural origin",1,SCALEUNIT["unity",1],ID["EPSG",8805]],PARAMETER["False easting",0,LENGTHUNIT["metre",1],ID["EPSG",8806]],PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1]]]"#;

#[test]
fn a_parameter_code_is_not_the_crs_of_a_written_layer() {
    let dir = tempfile::tempdir().unwrap();
    let mut layer = Layer::new("points");
    layer.add_feature(Some(Geometry::Point(Coord { x: 12_000.0, y: 34_000.0, z: None, m: None })), &[]).unwrap();
    // Without a code of its own, then with one.
    let named = [
        ("custom TM", "WGS 84 / UTM zone 31N"),
        ("-93.5", "3"),
        (r#"origin",1,"#, r#"origin",0.9996,"#),
        (r#"easting",0,"#, r#"easting",500000,"#),
        (r#"["metre",1]]]"#, r#"["metre",1]],ID["EPSG",32631]]"#),
    ]
    .iter()
    .fold(CUSTOM_WKT2.to_string(), |wkt, (from, to)| wkt.replace(from, to));
    for (wkt, code) in [(CUSTOM_WKT2, None), (named.as_str(), Some(32631))] {
        layer.set_crs_wkt(Some(wkt.to_string()));
        for ext in ["gpkg", "fgb", "parquet", "shp", "geojson", "gml"] {
            let out = dir.path().join(format!("{}.{ext}", code.unwrap_or(0))).to_str().unwrap().to_string();
            if code.is_none() && matches!(ext, "geojson" | "gml") {
                // These formats hold a name only: refused, not written as another CRS.
                let refused = terrio::write_vector(std::slice::from_ref(&layer), &out, &Default::default());
                assert!(matches!(refused, Err(terrio::Error::Unsupported(_))), "{ext}: {refused:?}");
                continue;
            }
            write(&layer, &out);
            let back = read(&out);
            assert_eq!(back.crs_epsg(), code, "{ext}");
            assert!(code.is_some() || back.crs_wkt().is_some_and(|w| w.contains("custom")), "{ext}: {:?}", back.crs_wkt());
        }
    }
}

/// ArcGIS's `.prj` names no code: the one terrio finds for it is written.
#[test]
fn a_shapefile_with_an_esri_prj_is_converted_with_its_code() {
    let prj = r#"PROJCS["WGS_1984_UTM_Zone_31N",GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["False_Easting",500000.0],PARAMETER["False_Northing",0.0],PARAMETER["Central_Meridian",3.0],PARAMETER["Scale_Factor",0.9996],PARAMETER["Latitude_Of_Origin",0.0],UNIT["Meter",1.0]]"#;
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let mut layer = Layer::new("points");
    layer.add_feature(Some(Geometry::Point(Coord { x: 5e5, y: 5e6, z: None, m: None })), &[]).unwrap();
    layer.set_crs_epsg(Some(32631));
    write(&layer, &path("source.shp"));
    std::fs::write(path("source.prj"), prj).unwrap();
    for ext in ["gpkg", "fgb", "parquet", "geojson", "gml"] {
        let out = path(&format!("out.{ext}"));
        write(&read(&path("source.shp")), &out);
        assert_eq!(read(&out).crs_epsg(), Some(32631), "{ext}");
    }
}
