// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! A WKT 2 CRS without an EPSG code of its own, read from or written to a `.prj` file.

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
fn a_shapefile_prj_holds_a_custom_wkt2_crs_as_wkt1() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("points.shp").to_str().unwrap().to_string();
    // The CRS alone, and as the horizontal CRS of a compound one, which a `.prj` leaves out.
    let height =
        r#"VERTCRS["NAVD88 height",VDATUM["North American Vertical Datum 1988"],CS[vertical,1],AXIS["up",up,LENGTHUNIT["metre",1]]]"#;
    for wkt in [CUSTOM.to_string(), format!(r#"COMPOUNDCRS["custom TM + NAVD88 height",{CUSTOM},{height}]"#)] {
        let mut layer = Layer::new("points");
        layer.add_feature(Some(Geometry::Point(Coord { x: 12000.0, y: 34000.0, z: None, m: None })), &[]).unwrap();
        layer.set_crs_wkt(Some(wkt));
        terrio::write_vector(std::slice::from_ref(&layer), &path, &Default::default()).unwrap();
        // GDAL 3.13.4 reads no CRS from a WKT 2 `.prj`.
        let prj = std::fs::read_to_string(dir.path().join("points.prj")).unwrap();
        assert!(prj.starts_with(r#"PROJCS["custom TM","#) && prj.contains(r#"PARAMETER["central_meridian",-93.5]"#), "{prj}");
        let back = terrio::open_vector(&path, &Default::default()).unwrap().layers.remove(0);
        assert_eq!(back.crs_epsg(), None);
    }
}

#[test]
fn a_shapefile_prj_keeps_the_name_of_a_custom_geographic_crs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("points.shp").to_str().unwrap().to_string();
    let wkt = concat!(
        r#"GEOGCRS["Survey ""7"" grid",DATUM["Survey datum",ELLIPSOID["Survey ellipsoid",6378100,298.5,LENGTHUNIT["metre",1]]],"#,
        r#"PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],CS[ellipsoidal,2],"#,
        r#"AXIS["longitude",east,ORDER[1],ANGLEUNIT["degree",0.0174532925199433]],"#,
        r#"AXIS["latitude",north,ORDER[2],ANGLEUNIT["degree",0.0174532925199433]]]"#
    );
    let mut layer = Layer::new("points");
    layer.add_feature(Some(Geometry::Point(Coord { x: 5.0, y: 45.0, z: None, m: None })), &[]).unwrap();
    layer.set_crs_wkt(Some(wkt.into()));
    terrio::write_vector(&[layer], &path, &Default::default()).unwrap();
    let prj = std::fs::read_to_string(dir.path().join("points.prj")).unwrap();
    assert!(prj.starts_with(r#"GEOGCS["Survey ""7"" grid","#) && prj.contains("6378100,298.5"), "{prj}");
}

/// `source` bound to WGS 84 by a shift, as PROJ writes a CRS with `+towgs84`.
fn bound(source: &str) -> String {
    let target = concat!(
        r#"GEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1]]],"#,
        r#"PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],CS[ellipsoidal,2],"#,
        r#"AXIS["latitude",north,ORDER[1],ANGLEUNIT["degree",0.0174532925199433]],"#,
        r#"AXIS["longitude",east,ORDER[2],ANGLEUNIT["degree",0.0174532925199433]],ID["EPSG",4326]]"#
    );
    let shift = concat!(
        r#"ABRIDGEDTRANSFORMATION["shift",METHOD["Geocentric translations (geog2D domain)",ID["EPSG",9603]],"#,
        r#"PARAMETER["X-axis translation",598.1,ID["EPSG",8605]],PARAMETER["Y-axis translation",73.7,ID["EPSG",8606]],"#,
        r#"PARAMETER["Z-axis translation",418.2,ID["EPSG",8607]]]"#
    );
    format!("BOUNDCRS[SOURCECRS[{source}],TARGETCRS[{target}],{shift}]")
}

/// A bound CRS, as PROJ writes a CRS with a `+towgs84` shift: WKT 1 holds the shift in `TOWGS84`.
#[test]
fn a_shapefile_prj_holds_a_bound_crs_as_wkt1() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("points.shp").to_str().unwrap().to_string();
    let source = CUSTOM.replace("World Geodetic System 1984", "Survey datum").replace(r#"BASEGEOGCRS["WGS 84""#, r#"BASEGEOGCRS["Survey""#);
    let mut layer = Layer::new("points");
    layer.add_feature(Some(Geometry::Point(Coord { x: 12000.0, y: 34000.0, z: None, m: None })), &[]).unwrap();
    layer.set_crs_wkt(Some(bound(&source)));
    terrio::write_vector(&[layer], &path, &Default::default()).unwrap();
    let prj = std::fs::read_to_string(dir.path().join("points.prj")).unwrap();
    assert!(prj.starts_with(r#"PROJCS["custom TM","#) && prj.contains("TOWGS84[598.1,73.7,418.2"), "{prj}");
}

/// EPSG:8807 is the parameter "False northing", and NAD83 / Alaska zone 5 + NAVD88 height.
#[test]
fn a_raster_prj_does_not_give_the_crs_of_a_parameter_code() {
    let dir = tempfile::tempdir().unwrap();
    let grid = dir.path().join("grid.grd");
    std::fs::write(&grid, "DSAA\n2 2\n0 1\n0 1\n1 4\n1 2\n3 4\n").unwrap();
    std::fs::write(dir.path().join("grid.prj"), CUSTOM).unwrap();
    let raster = terrio::open_raster(grid.to_str().unwrap()).unwrap();
    assert_eq!(raster.raster.crs.epsg, None);
    assert_eq!(raster.raster.crs.wkt.as_deref(), Some(CUSTOM));
}

/// UTM zone 15N + Belfast height, which EPSG has no compound CRS of: the raster keeps both, and so
/// does the `.prj` written from it.
#[test]
fn a_raster_prj_keeps_the_height_of_an_unregistered_compound_crs() {
    let dir = tempfile::tempdir().unwrap();
    let grid = dir.path().join("grid.grd");
    let horizontal = CUSTOM
        .replace("natural origin\",1,", "natural origin\",0.9996,")
        .replace("easting\",0,", "easting\",500000,")
        .replace("-93.5", "-93")
        .replace("custom TM", "WGS 84 / UTM zone 15N");
    let horizontal = format!(r#"{},ID["EPSG",32615]]"#, horizontal.strip_suffix(']').unwrap());
    let vertical = concat!(
        r#"VERTCRS["Belfast height",VDATUM["Belfast Lough"],CS[vertical,1],"#,
        r#"AXIS["gravity-related height (H)",up,LENGTHUNIT["metre",1]],ID["EPSG",5732]]"#
    );
    std::fs::write(&grid, "DSAA\n2 2\n0 1\n0 1\n1 4\n1 2\n3 4\n").unwrap();
    std::fs::write(dir.path().join("grid.prj"), format!(r#"COMPOUNDCRS["mixed",{horizontal},{vertical}]"#)).unwrap();
    let raster = terrio::open_raster(grid.to_str().unwrap()).unwrap();
    assert_eq!(raster.raster.crs.epsg, None);
    let out = dir.path().join("out.asc");
    terrio::write_raster_dataset(&raster, out.to_str().unwrap(), &Default::default()).unwrap();
    let prj = std::fs::read_to_string(dir.path().join("out.prj")).unwrap();
    assert!(prj.starts_with("COMPD_CS[") && prj.contains(r#"VERT_CS["Belfast height""#) && prj.contains(r#""32615""#), "{prj}");

    // A shift to WGS 84 is no part of the two codes: the definition is kept whole.
    let shifted = format!(r#"COMPOUNDCRS["shifted",{},{vertical}]"#, bound(&horizontal));
    std::fs::write(dir.path().join("grid.prj"), &shifted).unwrap();
    let raster = terrio::open_raster(grid.to_str().unwrap()).unwrap();
    terrio::write_raster_dataset(&raster, out.to_str().unwrap(), &Default::default()).unwrap();
    assert_eq!(std::fs::read_to_string(dir.path().join("out.prj")).unwrap(), shifted);
}
