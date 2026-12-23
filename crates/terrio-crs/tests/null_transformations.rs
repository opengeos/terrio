//! EPSG's null transformations to WGS 84 are reported by their names, as PROJ 9.9.0 reports
//! them, not as ballparks: they are transformations, with an accuracy, that move no point.

use terrio_crs::{Error, SpatialRef, TransformOptions, Transformer};

/// PROJ 9.9.1 (pyproj 3.8.0, network off): `Transformer.from_crs(CRS, "EPSG:4326")` at a point of
/// each CRS uses EPSG's null transformation ("ETRS89 to WGS 84 (1)", "NZGD2000 to WGS 84 (1)",
/// "SIRGAS 2000 to WGS 84 (1)", "ETRS89-SWE [SWEREF 99] to WGS 84 (1)", so named since EPSG
/// v13.102, and "SIRGAS-REGVEN to WGS 84 (1)", so named since v13.108), and its inverse the other
/// way. RustGIS reads `ballpark` as "no transformation to WGS 84".
#[test]
fn null_transformations_are_named_not_ballparks() {
    offline();
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    for (code, x, y, name) in [
        (3006, 609_924.0, 6_877_630.0, "ETRS89-SWE [SWEREF 99] to WGS 84 (1)"),
        (4258, 10.0, 50.0, "ETRS89 to WGS 84 (1)"),
        (4167, 174.0, -41.0, "NZGD2000 to WGS 84 (1)"),
        (4189, -66.0, 8.0, "SIRGAS-REGVEN to WGS 84 (1)"),
        (4674, -52.4937196, -28.937041400000002, "SIRGAS 2000 to WGS 84 (1)"),
    ] {
        let crs = SpatialRef::from_epsg(code).unwrap();
        let forward = Transformer::new(&crs, &wgs84).unwrap().operation_at(x, y, 0.0).unwrap().unwrap();
        assert_eq!((forward.name.as_str(), forward.ballpark, forward.accuracy), (name, false, Some(1.0)), "EPSG:{code}");
        let (lon, lat) = Transformer::new(&crs, &wgs84).unwrap().transform(x, y).unwrap();
        let back = Transformer::new(&wgs84, &crs).unwrap().operation_at(lon, lat, 0.0).unwrap().unwrap();
        assert_eq!((back.name, back.ballpark), (format!("Inverse of {name}"), false), "EPSG:{code}");
    }
    // A concatenation of null transformations, which PROJ names by its steps: ETRF89 (EPSG:9059)
    // to WGS 84 at (10.955, 58.995).
    let etrf89 = SpatialRef::from_epsg(9059).unwrap();
    let op = Transformer::new(&etrf89, &wgs84).unwrap().operation_at(10.955, 58.995, 0.0).unwrap().unwrap();
    assert_eq!((op.name.as_str(), op.ballpark), ("Inverse of ETRS89 to ETRF89 + ETRS89 to WGS 84 (1)", false));
}

/// The same for a WKT 2 projected CRS without a root ID whose base CRS has one (SWEREF99 TM as
/// PROJ writes it, without its `ID["EPSG",3006]` and `USAGE`): PROJ gives "Inverse of SWEREF99 to
/// WGS 84 (1) + SWEREF99 TM" from WGS 84 (terrio leaves the projection unnamed). Reported by
/// RustGIS.
#[test]
fn a_wkt2_projected_crs_on_a_null_transformation_datum_is_not_a_ballpark() {
    offline();
    let wkt = r#"PROJCRS["SWEREF99 TM",BASEGEOGCRS["SWEREF99",DATUM["SWEREF99",ELLIPSOID["GRS 1980",6378137,298.257222101,LENGTHUNIT["metre",1]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],ID["EPSG",4619]],CONVERSION["SWEREF99 TM",METHOD["Transverse Mercator",ID["EPSG",9807]],PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],PARAMETER["Longitude of natural origin",15,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],PARAMETER["Scale factor at natural origin",0.9996,SCALEUNIT["unity",1],ID["EPSG",8805]],PARAMETER["False easting",500000,LENGTHUNIT["metre",1],ID["EPSG",8806]],PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],AXIS["northing (N)",north,ORDER[1],LENGTHUNIT["metre",1]],AXIS["easting (E)",east,ORDER[2],LENGTHUNIT["metre",1]]]"#;
    let (crs, wgs84) = (SpatialRef::from_wkt(wkt), SpatialRef::from_epsg(4326).unwrap());
    let t = Transformer::new(&crs, &wgs84).unwrap();
    let op = t.operation_at(609_924.0, 6_877_630.0, 0.0).unwrap().unwrap();
    assert_eq!((op.name.as_str(), op.ballpark), ("ETRS89-SWE [SWEREF 99] to WGS 84 (1)", false));
    // From WGS 84, the inverse; terrio leaves the projection unnamed.
    let (lon, lat) = t.transform(609_924.0, 6_877_630.0).unwrap();
    let back = Transformer::new(&wgs84, &crs).unwrap().operation_at(lon, lat, 0.0).unwrap().unwrap();
    assert_eq!((back.name.as_str(), back.ballpark), ("Inverse of ETRS89-SWE [SWEREF 99] to WGS 84 (1)", false));
}

fn offline() {
    terrio_crs::set_grid_search_paths(Some(vec![]));
    terrio_crs::set_network_enabled(Some(false));
}

fn bits((x, y): (f64, f64)) -> [u64; 2] {
    [x.to_bits(), y.to_bits()]
}

/// GDAL 3.13.3 / PROJ 9.9.0, traditional GIS axes: SIRGAS 2000 to WGS 84 (1)
/// and its inverse keep longitude and latitude bit for bit.
#[test]
fn geographic_null_operations_preserve_coordinate_bits() {
    offline();
    let sirgas = SpatialRef::from_epsg(4674).unwrap();
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    let points = [(-52.4937196, -28.937041400000002), (-52.4907294, -28.93534589999999), (-52.5, -0.0)];
    let options = TransformOptions { only_best: true, allow_ballpark: Some(false), ..Default::default() };
    for (src, dst) in [(&sirgas, &wgs84), (&wgs84, &sirgas)] {
        let transform = Transformer::new(src, dst).unwrap();
        let strict = Transformer::with_options(src, dst, &options).unwrap();
        let mut batch = points;
        transform.transform_slice(&mut batch).unwrap();
        assert_eq!(batch.map(bits), points.map(bits));
        let reverse_degrees = transform.with_reverse_degree_division();
        let inverse = reverse_degrees.inverse().unwrap();
        for t in [&strict, &reverse_degrees, &inverse] {
            for (x, y) in points {
                assert_eq!(bits(t.transform(x, y).unwrap()), bits((x, y)));
            }
        }
    }
}

/// GDAL 3.13.3 / PROJ 9.9.0, without grids: ED50 to WGS 84 (17) changes both ordinates.
#[test]
fn geographic_datum_shifts_still_change_coordinates() {
    offline();
    let ed50 = SpatialRef::from_epsg(4230).unwrap();
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    let (x, y) = Transformer::new(&ed50, &wgs84).unwrap().transform(10.0, 45.0).unwrap();
    assert!((x - 9.998973479032674).abs() < 1e-10 && (y - 44.999066928614624).abs() < 1e-10, "{x} {y}");
}

/// GDAL 3.13.3 / PROJ 9.9.0: SIRGAS 2000 keeps all ordinates into WGS 84 2D or 3D.
/// NAVD88 metres to US survey feet changes only the height.
#[test]
fn geographic_null_operations_preserve_horizontal_bits_in_3d() {
    offline();
    let sirgas = SpatialRef::from_epsg(4989).unwrap();
    let (x, y, z): (f64, f64, f64) = (-52.4937196, -28.937041400000002, 120.75);
    for code in [4326, 4979] {
        let wgs84 = SpatialRef::from_epsg(code).unwrap();
        let (lon, lat, height) = Transformer::new(&sirgas, &wgs84).unwrap().transform_3d(x, y, z).unwrap();
        assert_eq!(bits((lon, lat)), bits((x, y)), "EPSG:{code}");
        assert_eq!(height.to_bits(), z.to_bits(), "EPSG:{code}");
    }

    let src = SpatialRef::parse("EPSG:4269+5703").unwrap();
    let dst = SpatialRef::parse("EPSG:4269+6360").unwrap();
    let transform = Transformer::new(&src, &dst).unwrap();
    let (x, y) = (-97.1234567, 31.234567);
    let (lon, lat, height) = transform.transform_3d(x, y, 100.0).unwrap();
    assert_eq!(bits((lon, lat)), bits((x, y)));
    assert!((height - 328.08333333333337).abs() < 1e-10, "{height}");
}

/// PROJ 9.9.0 keeps the unit, prime-meridian and axis conversions around a null datum operation.
#[test]
fn geographic_null_operations_still_convert_units_meridians_and_axes() {
    offline();
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    let grads = SpatialRef::from_wkt(
        r#"GEOGCS["WGS 84 grads",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["grad",0.015707963267948967]]"#,
    );
    let paris = SpatialRef::from_proj4("+proj=longlat +datum=WGS84 +pm=paris").unwrap();
    let west = SpatialRef::from_proj4("+proj=longlat +datum=WGS84 +axis=wnu").unwrap();
    for (src, (expected_x, expected_y)) in [(grads, (18.0, 45.0)), (paris, (22.337229166666667, 50.0)), (west, (-20.0, 50.0))] {
        let (x, y) = Transformer::new(&src, &wgs84).unwrap().transform(20.0, 50.0).unwrap();
        assert!((x - expected_x).abs() < 1e-10 && (y - expected_y).abs() < 1e-10, "{src:?}: {x} {y}");
    }
}

#[test]
fn geographic_null_operations_validate_and_wrap_points() {
    offline();
    let sirgas = SpatialRef::from_epsg(4674).unwrap();
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    let transform = Transformer::new(&sirgas, &wgs84).unwrap();
    let (x, y) = (-52.4937196, -28.937041400000002);
    let mut batch = [(x, y), (x, f64::NAN), (x, y)];
    assert_eq!(transform.transform_slice_or_nan(&mut batch).unwrap(), 1);
    assert!(batch[1].0.is_nan() && batch[1].1.is_nan());
    assert_eq!(bits(batch[0]), bits((x, y)));
    assert_eq!(bits(batch[2]), bits((x, y)));
    // Terrio wraps noncanonical longitudes, including those outside the primary revolution.
    let (wrapped, _) = transform.transform(307.5, y).unwrap();
    assert!((wrapped + 52.5).abs() < 1e-10, "{wrapped}");

    let nad27 = SpatialRef::from_epsg(4267).unwrap();
    let options = TransformOptions { only_best: true, ..Default::default() };
    let strict = Transformer::with_options(&nad27, &wgs84, &options).unwrap();
    assert!(matches!(strict.transform(-97.0, 30.0), Err(Error::MissingGrid(_))));
}
