//! `SpatialRef::vertical_axis` against PROJ 9.9.0 (pyproj 3.8.0, network off): the unit and the
//! direction of the axis of the CRS's vertical CRS (`CRS.sub_crs_list[1].axis_info[0]` of a
//! compound CRS, `CRS.axis_info[0]` of a vertical one) and the vertical CRS's EPSG code
//! (`to_epsg()`). The WKT texts are PROJ 9.9.0's (`CRS.to_wkt`) of the CRS they are named after.

use terrio_crs::{AxisOrder, SpatialRef, VerticalAxis};

const FT_US: f64 = 0.30480060960121924;
const FT: f64 = 0.3048;

/// PROJ's vertical CRS code, metres per unit and direction (down), `None` without a vertical CRS.
type Want = Option<(u32, f64, bool)>;
/// Expected vertical axis tuple: optional EPSG code, metres per unit, and direction (down).
type AxisExpectation = Option<(Option<u32>, f64, bool)>;

/// The vertical axis of a CRS, as (EPSG code, metres per unit, down).
fn axis(crs: &SpatialRef) -> AxisExpectation {
    crs.vertical_axis().map(|VerticalAxis { epsg, to_meter, down, .. }| (epsg, to_meter, down))
}

/// Asserts a CRS's vertical axis (with unit within 1e-12 relative, since WKT writes 15 significant
/// digits).
fn assert_axis_eq(what: &str, crs: &SpatialRef, want: AxisExpectation) {
    let got = axis(crs);
    match (got, want) {
        (None, None) => {}
        (Some((code, to_meter, down)), Some((want_code, want_to_meter, want_down))) => {
            assert_eq!(code, want_code, "{what}: code");
            assert!((to_meter - want_to_meter).abs() <= 1e-12 * want_to_meter, "{what}: unit {to_meter}, expected {want_to_meter}");
            assert_eq!(down, want_down, "{what}: direction");
        }
        _ => panic!("{what}: {got:?}, expected {want:?}"),
    }
}

/// Asserts the axis, with the unit within 1e-12 relative (WKT writes 15 significant digits), and
/// verifies that CRSs with a coded vertical CRS serialize to PROJJSON and round-trip without
/// silently skipping writer failures.
fn check(what: &str, crs: &SpatialRef, want: Want) {
    assert_axis_eq(what, crs, want.map(|(code, to_meter, down)| (Some(code), to_meter, down)));
    let got = axis(crs);
    if got.is_some() {
        let json = crs.to_projjson().unwrap_or_else(|e| panic!("{what}: PROJJSON write failed: {e}"));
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
        ("EPSG:4937", None),
        ("EPSG:4978", None),
        ("EPSG:4326", None),
        ("EPSG:32631", None),
        ("EPSG:2056", None),
    ];
    for (code, want) in rows {
        let crs = SpatialRef::parse(code).unwrap_or_else(|e| panic!("{code}: {e}"));
        check(code, &crs, *want);
    }
    // Ellipsoidal 3D and geocentric CRSs have heights (`has_height`), but no vertical CRS axis.
    for code in [4979, 4937, 4978] {
        let crs = SpatialRef::from_epsg(code).unwrap();
        assert!(crs.has_height(), "EPSG:{code}: expected has_height");
        assert_eq!(crs.vertical_axis(), None, "EPSG:{code}: expected no vertical CRS axis");
    }
    for code in [4326, 32631, 2056] {
        let crs = SpatialRef::from_epsg(code).unwrap();
        assert!(!crs.has_height(), "EPSG:{code}: expected no height");
        assert_eq!(crs.vertical_axis(), None, "EPSG:{code}: expected no vertical CRS axis");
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
    // WKT 2 long keyword (`VERTICALCRS`) of EPSG:5715.
    let wkt2_long =
        r#"VERTICALCRS["MSL depth",VDATUM["Mean Sea Level"],CS[vertical,1],AXIS["depth (D)",down,LENGTHUNIT["metre",1]],ID["EPSG",5715]]"#;
    check("WKT 2 VERTICALCRS EPSG:5715", &SpatialRef::from_wkt(wkt2_long), Some((5715, 1.0, true)));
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
fn uncoded_vertical_and_compound_wkt_report_axis_and_refuse_projjson() {
    let cases: &[(&str, &str, AxisExpectation)] = &[
        (
            "custom WKT 1 depth in feet",
            r#"VERT_CS["local depth",VERT_DATUM["local",2005],UNIT["foot",0.3048],AXIS["Depth",DOWN]]"#,
            Some((None, FT, true)),
        ),
        (
            "custom WKT 2 height in US survey feet",
            r#"VERTCRS["local height",VDATUM["local"],CS[vertical,1],AXIS["gravity-related height (H)",up,LENGTHUNIT["US survey foot",0.30480060960121924]]]"#,
            Some((None, FT_US, false)),
        ),
        (
            "custom WKT 2 VERTICALCRS depth in half-metres",
            r#"VERTICALCRS["local depth",VDATUM["local"],CS[vertical,1],AXIS["depth (D)",down,LENGTHUNIT["half-metre",0.5]]]"#,
            Some((None, 0.5, true)),
        ),
        (
            "ESRI VERTCS Direction=-1 is down",
            r#"VERTCS["Custom_Depth",VDATUM["Custom"],PARAMETER["Direction",-1.0],UNIT["Foot",0.3048]]"#,
            Some((None, FT, true)),
        ),
        (
            "ESRI VERTCS Direction=0 stays up as PROJ reads only -1 as down",
            r#"VERTCS["Custom_Height",VDATUM["Custom"],PARAMETER["Direction",0.0],UNIT["Foot",0.3048]]"#,
            Some((None, FT, false)),
        ),
        (
            "AXIS direction takes precedence over ESRI Direction parameter",
            r#"VERTCS["Custom_Up",VDATUM["Custom"],PARAMETER["Direction",-1.0],UNIT["Meter",1.0],AXIS["Height",UP]]"#,
            Some((None, 1.0, false)),
        ),
        (
            "uncoded compound WKT 1",
            r#"COMPD_CS["WGS 84 + local depth",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AUTHORITY["EPSG","4326"]],VERT_CS["local depth",VERT_DATUM["local",2005],UNIT["foot",0.3048],AXIS["Depth",DOWN]]]"#,
            Some((None, FT, true)),
        ),
        (
            "standalone vertical WKT with zero unit gives no axis",
            r#"VERT_CS["bad",VERT_DATUM["local",2005],UNIT["metre",0],AXIS["Height",UP]]"#,
            None,
        ),
    ];
    for (what, wkt, want) in cases {
        let crs = SpatialRef::from_wkt(wkt);
        assert_axis_eq(what, &crs, *want);
        assert!(crs.to_projjson().is_err(), "{what}: uncoded vertical CRS should not claim PROJJSON export");
    }
}

#[test]
fn geoid_grid_proj_strings_give_their_vertical_unit_as_proj() {
    // PROJ 9.9.0 reads `+geoidgrids` as a compound CRS whose vertical CRS (with no code) is in
    // `+vunits` (or `+vto_meter`), metres without either.
    let rows: &[(&str, f64)] = &[
        ("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=us-ft +type=crs", FT_US),
        ("+proj=utm +zone=32 +ellps=GRS80 +geoidgrids=egm96_15.gtx +vunits=ft +type=crs", FT),
        ("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=m +type=crs", 1.0),
        ("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vto_meter=0.5 +type=crs", 0.5),
        ("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +type=crs", 1.0),
    ];
    for (proj, want) in rows {
        let crs = SpatialRef::from_proj4(proj).unwrap_or_else(|e| panic!("{proj}: {e}"));
        assert_axis_eq(proj, &crs, Some((None, *want, false)));
        // A PROJ string with `+geoidgrids` has no EPSG vertical CRS, so PROJJSON export refuses it.
        assert!(crs.to_projjson().is_err(), "{proj}: expected PROJJSON refusal for +geoidgrids");
    }
}

#[test]
fn a_proj_string_beside_a_vertical_wkt_defines_axis_order_body_and_axes() {
    // A SpatialRef with both is read by its PROJ string, as for transformations (`Def::build`):
    // `vertical_axis`, `axis_order`, `body`, `axes` and `is_same` all follow the PROJ string
    // rather than treating the vertical WKT as a single-axis standalone vertical CRS.
    let vertical_wkts = [
        r#"VERT_CS["custom depth",VERT_DATUM["d",2005],UNIT["foot",0.3048],AXIS["Depth",DOWN]]"#,
        r#"VERTCRS["custom depth",VDATUM["d"],CS[vertical,1],AXIS["depth (D)",down,LENGTHUNIT["foot",0.3048]]]"#,
        r#"VERTICALCRS["custom depth",VDATUM["d"],CS[vertical,1],AXIS["depth (D)",down,LENGTHUNIT["foot",0.3048]]]"#,
        r#"VERTCS["custom depth",VDATUM["d"],PARAMETER["Direction",-1.0],UNIT["Foot",0.3048]]"#,
    ];

    for wkt in vertical_wkts {
        // Control: without a PROJ string, the vertical WKT is a standalone single-axis CRS.
        let standalone = SpatialRef { epsg: None, wkt: Some(wkt.into()), proj4: None, esri: None };
        assert_axis_eq(wkt, &standalone, Some((None, FT, true)));
        assert_eq!(standalone.axis_order(), AxisOrder::Other, "{wkt}: standalone axis_order");
        assert_eq!(standalone.body(), None, "{wkt}: standalone body");
        assert_eq!(standalone.axes().len(), 1, "{wkt}: standalone axes");

        // Compound PROJ string (+geoidgrids) beside the vertical WKT: east-north geographic +
        // gravity-related height in metres up, on Earth.
        let geoid_proj = "+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +type=crs";
        let with_geoid = SpatialRef { epsg: None, wkt: Some(wkt.into()), proj4: Some(geoid_proj.into()), esri: None };
        assert_axis_eq(wkt, &with_geoid, Some((None, 1.0, false)));
        assert_eq!(with_geoid.axis_order(), AxisOrder::EastNorth, "{wkt}: geoid PROJ axis_order");
        assert_eq!(with_geoid.body(), Some("Earth"), "{wkt}: geoid PROJ body");
        let axes = with_geoid.axes();
        assert_eq!(axes.len(), 3, "{wkt}: geoid PROJ axes: {axes:?}");
        assert_eq!(
            (axes[0].direction.as_str(), axes[1].direction.as_str(), axes[2].direction.as_str(), axes[2].unit_name.as_str()),
            ("east", "north", "up", "metre"),
            "{wkt}: geoid PROJ axis details"
        );
        assert!(!with_geoid.is_same(&standalone, false), "{wkt}: PROJ override must not equal standalone vertical WKT");

        // 2D north-east PROJ string beside the vertical WKT: north-east order, no vertical axis.
        let neu_proj = "+proj=longlat +datum=WGS84 +axis=neu +type=crs";
        let with_neu = SpatialRef { epsg: None, wkt: Some(wkt.into()), proj4: Some(neu_proj.into()), esri: None };
        assert_eq!(with_neu.vertical_axis(), None, "{wkt}: 2D PROJ vertical_axis");
        assert_eq!(with_neu.axis_order(), AxisOrder::NorthEast, "{wkt}: +axis=neu axis_order");
        assert_eq!(with_neu.body(), Some("Earth"), "{wkt}: +axis=neu body");
        let neu_axes = with_neu.axes();
        assert_eq!(neu_axes.len(), 2, "{wkt}: +axis=neu axes: {neu_axes:?}");
        assert_eq!((neu_axes[0].direction.as_str(), neu_axes[1].direction.as_str()), ("north", "east"));
        assert!(with_neu.is_same(&SpatialRef::from_proj4(neu_proj).unwrap(), false), "{wkt}: matches PROJ string");

        // Projected +geoidgrids in US survey feet beside the vertical WKT.
        let utm_proj = "+proj=utm +zone=32 +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=us-ft +type=crs";
        let with_utm = SpatialRef { epsg: None, wkt: Some(wkt.into()), proj4: Some(utm_proj.into()), esri: None };
        assert_axis_eq(wkt, &with_utm, Some((None, FT_US, false)));
        assert_eq!(with_utm.axis_order(), AxisOrder::EastNorth, "{wkt}: UTM PROJ axis_order");
        assert_eq!(with_utm.body(), Some("Earth"), "{wkt}: UTM PROJ body");

        // Geocentric and polar PROJ strings keep AxisOrder::Other from their own definitions, on Earth.
        for other_proj in ["+proj=geocent +datum=WGS84", "+proj=stere +lat_0=90 +lon_0=0 +datum=WGS84"] {
            let crs = SpatialRef { epsg: None, wkt: Some(wkt.into()), proj4: Some(other_proj.into()), esri: None };
            assert_eq!(crs.vertical_axis(), None, "{wkt} + {other_proj}");
            assert_eq!(crs.axis_order(), AxisOrder::Other, "{wkt} + {other_proj}");
            assert_eq!(crs.body(), Some("Earth"), "{wkt} + {other_proj}");
        }

        // Geocentric PROJ string beside a foot-based vertical WKT keeps the PROJ string's own unit.
        for (geocent_proj, want_unit, want_factor) in
            [("+proj=geocent +datum=WGS84", "metre", 1.0), ("+proj=geocent +datum=WGS84 +units=us-ft", "US survey foot", FT_US)]
        {
            let crs = SpatialRef { epsg: None, wkt: Some(wkt.into()), proj4: Some(geocent_proj.into()), esri: None };
            let geocent_axes = crs.axes();
            assert_eq!(geocent_axes.len(), 3, "{wkt} + {geocent_proj}: {geocent_axes:?}");
            for ax in &geocent_axes {
                assert_eq!(ax.unit_name, want_unit, "{wkt} + {geocent_proj}: {ax:?}");
                assert!((ax.unit_conversion_factor - want_factor).abs() <= 1e-12 * want_factor);
            }
        }

        // An unreadable PROJ string beside a vertical WKT yields unknown/none, not the WKT's axis.
        let invalid = SpatialRef { epsg: None, wkt: Some(wkt.into()), proj4: Some("+proj=not_a_real_projection".into()), esri: None };
        assert_eq!(invalid.vertical_axis(), None, "{wkt}: invalid PROJ vertical_axis");
        assert_eq!(invalid.axis_order(), AxisOrder::Unknown, "{wkt}: invalid PROJ axis_order");
        assert_eq!(invalid.body(), None, "{wkt}: invalid PROJ body");
    }
}

#[test]
fn a_proj_string_beside_a_vertical_epsg_code_defines_the_crs() {
    let base = SpatialRef::from_epsg(5715).unwrap();
    assert_axis_eq("EPSG:5715", &base, Some((Some(5715), 1.0, true)));

    let mut overridden_2d = base.clone();
    overridden_2d.proj4 = Some("+proj=longlat +datum=WGS84".into());
    assert_eq!(overridden_2d.vertical_axis(), None);
    assert_eq!(overridden_2d.axis_order(), AxisOrder::EastNorth);
    assert_eq!(overridden_2d.body(), Some("Earth"));
    let axes = overridden_2d.axes();
    assert_eq!(axes.len(), 2, "{axes:?}");
    assert_eq!((axes[0].direction.as_str(), axes[1].direction.as_str()), ("east", "north"));
    assert!(!overridden_2d.is_same(&base, false));
    assert!(overridden_2d.is_same(&SpatialRef::from_proj4("+proj=longlat +datum=WGS84").unwrap(), false));

    let mut overridden_geoid = base;
    overridden_geoid.proj4 = Some("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=us-ft +type=crs".into());
    assert_axis_eq("EPSG:5715 + geoid PROJ", &overridden_geoid, Some((None, FT_US, false)));
    assert_eq!(overridden_geoid.axis_order(), AxisOrder::EastNorth);
    assert_eq!(overridden_geoid.body(), Some("Earth"));
    assert_eq!(overridden_geoid.axes().len(), 3);
}
