// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! A vector layer in a WKT 2 CRS without an EPSG code keeps that CRS in the files written from it,
//! or is refused by the formats that can only name one: never the CRS whose code is one of the
//! definition's parameters'. EPSG:8807 is "False northing", and NAD83 / Alaska zone 5 + NAVD88
//! height.
#![cfg(all(feature = "sqlite", feature = "flatgeobuf", feature = "parquet"))]

use terrio::vector::{Coord, Geometry, Layer};

/// WGS 84 / a transverse Mercator at 93.5°W, as pyproj 3.8.0 (PROJ 9.8.1) writes it.
const CUSTOM: &str = concat!(
    r#"PROJCRS["custom TM",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563,"#,
    r#"LENGTHUNIT["metre",1]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]]],"#,
    r#"CONVERSION["unnamed",METHOD["Transverse Mercator",ID["EPSG",9807]],"#,
    r#"PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],"#,
    r#"PARAMETER["Longitude of natural origin",-93.5,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],"#,
    r#"PARAMETER["Scale factor at natural origin",1,SCALEUNIT["unity",1],ID["EPSG",8805]],"#,
    r#"PARAMETER["False easting",0,LENGTHUNIT["metre",1],ID["EPSG",8806]],"#,
    r#"PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],"#,
    r#"AXIS["easting",east,ORDER[1],LENGTHUNIT["metre",1]],AXIS["northing",north,ORDER[2],LENGTHUNIT["metre",1]]]"#
);

#[test]
fn a_custom_crs_is_not_written_as_the_crs_of_a_parameter_code() {
    let dir = tempfile::tempdir().unwrap();
    let mut layer = Layer::new("points");
    layer.add_feature(Some(Geometry::Point(Coord { x: 12000.0, y: 34000.0, z: None, m: None })), &[]).unwrap();
    layer.set_crs_wkt(Some(CUSTOM.into()));
    let write = |ext: &str| {
        let path = dir.path().join(format!("points.{ext}")).to_str().unwrap().to_string();
        terrio::write_vector(std::slice::from_ref(&layer), &path, &Default::default()).map(|_| path)
    };
    for ext in ["gpkg", "fgb", "parquet", "shp"] {
        let path = write(ext).unwrap_or_else(|e| panic!("{ext}: {e}"));
        let back = terrio::open_vector(&path, &Default::default()).unwrap().layers.remove(0);
        assert_eq!(back.crs_epsg(), None, "{ext}");
        let wkt = back.crs_wkt().unwrap_or_else(|| panic!("{ext} lost the CRS"));
        assert!(wkt.contains("custom") && wkt.contains("-93.5"), "{ext}: {wkt}");
    }
    // GDAL reads no CRS from a WKT 2 `.prj`.
    let prj = std::fs::read_to_string(dir.path().join("points.prj")).unwrap();
    assert!(prj.starts_with(r#"PROJCS["custom TM""#) && prj.contains(r#"PARAMETER["central_meridian",-93.5]"#), "{prj}");
    for ext in ["geojson", "gml", "topojson"] {
        if let Ok(path) = write(ext) {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("8807"), "{ext}: {text}");
        }
    }
    assert!(write("geojson").unwrap_err().to_string().contains("GeoJSON cannot name"));
}
