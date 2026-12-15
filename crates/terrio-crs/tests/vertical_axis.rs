//! `SpatialRef::vertical_axis` against PROJ 9.9.0 (pyproj 3.8.0, network off): the unit and the
//! direction of the axis of the CRS's vertical CRS (`CRS.sub_crs_list[1].axis_info[0]` of a
//! compound CRS, `CRS.axis_info[0]` of a vertical one) and the vertical CRS's EPSG code
//! (`to_epsg()`). The WKT texts are PROJ 9.9.0's (`CRS.to_wkt`) of the CRS they are named after.

use terrio_crs::{SpatialRef, VerticalAxis};

const FT_US: f64 = 0.30480060960121924;
const FT: f64 = 0.3048;

/// PROJ's vertical CRS code, metres per unit and direction (down), `None` without a vertical CRS.
type Want = Option<(u32, f64, bool)>;

/// The vertical axis of a CRS, as (EPSG code, metres per unit, down).
fn axis(crs: &SpatialRef) -> Option<(Option<u32>, f64, bool)> {
    crs.vertical_axis().map(|VerticalAxis { epsg, to_meter, down, .. }| (epsg, to_meter, down))
}

/// Asserts the axis, with the unit within 1e-12 relative (WKT writes 15 significant digits).
fn check(what: &str, crs: &SpatialRef, want: Want) {
    let got = axis(crs);
    match (got, want) {
        (None, None) => {}
        (Some((code, to_meter, down)), Some((want_code, want_to_meter, want_down))) => {
            assert_eq!(code, Some(want_code), "{what}: code");
            assert!((to_meter - want_to_meter).abs() <= 1e-12 * want_to_meter, "{what}: unit {to_meter}, PROJ {want_to_meter}");
            assert_eq!(down, want_down, "{what}: direction");
        }
        _ => panic!("{what}: {got:?}, PROJ {want:?}"),
    }
    // The same through PROJJSON (of CRSs with a vertical CRS: terrio reads no PROJJSON of a
    // geographic 3D CRS).
    if got.is_some()
        && let Ok(json) = crs.to_projjson()
    {
        let back = SpatialRef::from_projjson(&json).unwrap_or_else(|e| panic!("{what}: PROJJSON read back: {e}"));
        assert_eq!(axis(&back).map(|(c, _, d)| (c, d)), got.map(|(c, _, d)| (c, d)), "{what}: PROJJSON round trip");
        if let (Some((_, a, _)), Some((_, b, _))) = (axis(&back), got) {
            assert!((a - b).abs() <= 1e-12 * b, "{what}: PROJJSON round trip unit {a}, {b}");
        }
    }
}

#[test]
fn codes_give_their_vertical_crs_axis_as_proj() {
    // (CRS, PROJ 9.9.0: vertical CRS code, metres per unit, down)
    let rows: &[(&str, Want)] = &[
        ("EPSG:25832+5783", Some((5783, 1.0, false))), // DHHN92 height
        ("EPSG:7405", Some((5701, 1.0, false))),       // British National Grid + ODN height
        ("EPSG:4326+5701", Some((5701, 1.0, false))),  // ODN height
        ("EPSG:6360", Some((6360, FT_US, false))),     // NAVD88 height (ftUS)
        ("EPSG:4326+6360", Some((6360, FT_US, false))),
        ("EPSG:2263+6360", Some((6360, FT_US, false))),
        ("EPSG:8228", Some((8228, FT, false))), // NAVD88 height (ft)
        ("EPSG:6318+8228", Some((8228, FT, false))),
        ("EPSG:5715", Some((5715, 1.0, true))), // MSL depth
        ("EPSG:4326+5715", Some((5715, 1.0, true))),
        ("EPSG:5831", Some((5831, 1.0, true))),   // Instantaneous Water Level depth
        ("EPSG:6357", Some((6357, 1.0, true))),   // NAVD88 depth
        ("EPSG:6358", Some((6358, FT_US, true))), // NAVD88 depth (ftUS)
        ("EPSG:2263+6358", Some((6358, FT_US, true))),
        ("EPSG:5773", Some((5773, 1.0, false))), // EGM96 height
        ("EPSG:4326+3855", Some((3855, 1.0, false))),
        // No vertical CRS: geographic 3D and geocentric heights are ellipsoidal, on the geodetic
        // CRS's axes; 2D CRSs have none.
        ("EPSG:4979", None),
        ("EPSG:4978", None),
        ("EPSG:4326", None),
        ("EPSG:32631", None),
    ];
    for (code, want) in rows {
        let crs = SpatialRef::parse(code).unwrap_or_else(|e| panic!("{code}: {e}"));
        check(code, &crs, *want);
    }
}

#[test]
fn wkt_gives_its_vertical_crs_axis_as_proj() {
    // PROJ 9.9.0's WKT1_GDAL of EPSG:4326+6360.
    let wkt1 = r#"COMPD_CS["WGS 84 + NAVD88 height (ftUS)",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]],VERT_CS["NAVD88 height (ftUS)",VERT_DATUM["North American Vertical Datum 1988",2005,AUTHORITY["EPSG","5103"]],UNIT["US survey foot",0.304800609601219,AUTHORITY["EPSG","9003"]],AXIS["Gravity-related height",UP],AUTHORITY["EPSG","6360"]]]"#;
    check("WKT 1 EPSG:4326+6360", &SpatialRef::from_wkt(wkt1), Some((6360, FT_US, false)));
    // PROJ 9.9.0's WKT2_2019 of EPSG:2263+6358.
    let wkt2 = r#"COMPOUNDCRS["NAD83 / New York Long Island (ftUS) + NAVD88 depth (ftUS)",PROJCRS["NAD83 / New York Long Island (ftUS)",BASEGEOGCRS["NAD83",DATUM["North American Datum 1983",ELLIPSOID["GRS 1980",6378137,298.257222101,LENGTHUNIT["metre",1]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],ID["EPSG",4269]],CONVERSION["SPCS83 New York Long Island zone (US survey foot)",METHOD["Lambert Conic Conformal (2SP)",ID["EPSG",9802]],PARAMETER["Latitude of false origin",40.1666666666667,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8821]],PARAMETER["Longitude of false origin",-74,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8822]],PARAMETER["Latitude of 1st standard parallel",41.0333333333333,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8823]],PARAMETER["Latitude of 2nd standard parallel",40.6666666666667,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8824]],PARAMETER["Easting at false origin",984250,LENGTHUNIT["US survey foot",0.304800609601219],ID["EPSG",8826]],PARAMETER["Northing at false origin",0,LENGTHUNIT["US survey foot",0.304800609601219],ID["EPSG",8827]]],CS[Cartesian,2],AXIS["easting (X)",east,ORDER[1],LENGTHUNIT["US survey foot",0.304800609601219]],AXIS["northing (Y)",north,ORDER[2],LENGTHUNIT["US survey foot",0.304800609601219]],USAGE[SCOPE["Engineering survey, topographic mapping."],AREA["United States (USA) - New York - counties of Bronx; Kings; Nassau; New York; Queens; Richmond; Suffolk."],BBOX[40.47,-74.26,41.3,-71.8]],ID["EPSG",2263]],VERTCRS["NAVD88 depth (ftUS)",VDATUM["North American Vertical Datum 1988"],CS[vertical,1],AXIS["depth (D)",down,LENGTHUNIT["US survey foot",0.304800609601219]],USAGE[SCOPE["Geodesy, engineering survey."],AREA["United States (USA) - Alaska and conterminous (contiguous) lower 48 states (CONUS) - onshore."],BBOX[24.41,-168.26,71.4,-66.91]],ID["EPSG",6358]]]"#;
    check("WKT 2 EPSG:2263+6358", &SpatialRef::from_wkt(wkt2), Some((6358, FT_US, true)));
    // PROJ 9.9.0's WKT1_ESRI of EPSG:6360 and EPSG:5715; PROJ reads them back as those codes.
    let esri_ft = r#"VERTCS["NAVD88_height_(ftUS)",VDATUM["North_American_Vertical_Datum_1988"],PARAMETER["Vertical_Shift",0.0],PARAMETER["Direction",1.0],UNIT["US survey foot",0.304800609601219]]"#;
    check("ESRI EPSG:6360", &SpatialRef::from_wkt(esri_ft), Some((6360, FT_US, false)));
    let esri_depth =
        r#"VERTCS["MSL_Depth",VDATUM["Mean_Sea_Level"],PARAMETER["Vertical_Shift",0.0],PARAMETER["Direction",-1.0],UNIT["Meter",1.0]]"#;
    check("ESRI EPSG:5715", &SpatialRef::from_wkt(esri_depth), Some((5715, 1.0, true)));
    // ESRI's compound CRS: a horizontal CRS followed by its VERTCS, as in a .prj.
    let esri_compound = format!(
        r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],{esri_ft}"#
    );
    check("ESRI WGS 84 + EPSG:6360", &SpatialRef::from_wkt(&esri_compound), Some((6360, FT_US, false)));
}

#[test]
fn geoid_grid_proj_strings_give_their_vertical_unit_as_proj() {
    // PROJ 9.9.0 reads `+geoidgrids` as a compound CRS whose vertical CRS (with no code) is in
    // `+vunits`, metres without it.
    let rows: &[(&str, f64)] = &[
        ("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=us-ft +type=crs", FT_US),
        ("+proj=utm +zone=32 +ellps=GRS80 +geoidgrids=egm96_15.gtx +vunits=ft +type=crs", FT),
        ("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +type=crs", 1.0),
    ];
    for (proj, want) in rows {
        let crs = SpatialRef::from_proj4(proj).unwrap_or_else(|e| panic!("{proj}: {e}"));
        let (code, to_meter, down) = axis(&crs).unwrap_or_else(|| panic!("{proj}: no vertical axis"));
        assert_eq!(code, None, "{proj}: code");
        assert!((to_meter - want).abs() <= 1e-12 * want, "{proj}: unit {to_meter}, PROJ {want}");
        assert!(!down, "{proj}: direction");
    }
}

#[test]
fn a_proj_string_beside_a_vertical_wkt_gives_its_axis() {
    // A SpatialRef with both is read by its PROJ string, as for transformations: PROJ 9.9.0 reads
    // this one as a compound CRS with heights in metres, up (as above), not the WKT's feet down.
    let crs = SpatialRef {
        epsg: None,
        wkt: Some(r#"VERT_CS["custom depth",VERT_DATUM["d",2005],UNIT["foot",0.3048],AXIS["Depth",DOWN]]"#.into()),
        proj4: Some("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +type=crs".into()),
        esri: None,
    };
    assert_eq!(axis(&crs), Some((None, 1.0, false)));
}
