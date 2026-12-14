// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Integration tests for single-geometry public APIs: JSON-FG / GeoJSON, PostGIS EWKB,
//! arc-preserving single <-> multi / force_to, and coordinate reprojection.

use terrio::crs::{SpatialRef, TransformOptions, Transformer};
use terrio::vector::{Coord, Curve, CurveSegment, Ring, Surface};
use terrio::{Error, GeoJsonGeometryOptions, Geometry, GeometryType};

#[test]
fn jsonfg_and_geojson_round_trip_all_twelve_geometry_types() {
    let cases = vec![
        Geometry::point(12.24, 43.56),
        Geometry::point_z(12.24, 43.56, 100.5),
        Geometry::MultiPoint(vec![Coord::xy(1.0, 2.0), Coord::xy(3.0, 4.0)]),
        Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)]),
        Geometry::LineString(Vec::new()),
        Geometry::MultiLineString(vec![vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)], vec![Coord::xy(2.0, 2.0), Coord::xy(3.0, 3.0)]]),
        Geometry::Polygon {
            exterior: Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(4.0, 0.0), Coord::xy(4.0, 4.0), Coord::xy(0.0, 4.0)]),
            interiors: vec![Ring::new(vec![Coord::xy(1.0, 1.0), Coord::xy(2.0, 1.0), Coord::xy(2.0, 2.0), Coord::xy(1.0, 2.0)])],
        },
        Geometry::Polygon { exterior: Ring::new(Vec::new()), interiors: Vec::new() },
        Geometry::MultiPolygon(vec![(
            Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(2.0, 2.0), Coord::xy(0.0, 2.0)]),
            Vec::new(),
        )]),
        Geometry::GeometryCollection(vec![
            Geometry::point(1.0, 2.0),
            Geometry::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(2.0, 0.0)]),
        ]),
        Geometry::CircularString(vec![Coord::xyz(0.0, 0.0, 10.0), Coord::xyz(1.0, 1.0, 15.0), Coord::xyz(2.0, 0.0, 20.0)]),
        Geometry::CircularString(Vec::new()),
        Geometry::CompoundCurve(vec![
            CurveSegment::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0)]),
            CurveSegment::CircularString(vec![Coord::xy(1.0, 0.0), Coord::xy(2.0, 1.0), Coord::xy(3.0, 0.0)]),
        ]),
        Geometry::CompoundCurve(Vec::new()),
        Geometry::CurvePolygon {
            exterior: Curve::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(0.0, 0.0)]),
            interiors: Vec::new(),
        },
        Geometry::CurvePolygon {
            exterior: Curve::CompoundCurve(vec![
                CurveSegment::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(4.0, 0.0)]),
                CurveSegment::CircularString(vec![Coord::xy(4.0, 0.0), Coord::xy(5.0, 1.0), Coord::xy(4.0, 2.0)]),
                CurveSegment::LineString(vec![Coord::xy(4.0, 2.0), Coord::xy(0.0, 2.0), Coord::xy(0.0, 0.0)]),
            ]),
            interiors: vec![Curve::LineString(vec![
                Coord::xy(1.0, 0.5),
                Coord::xy(2.0, 0.5),
                Coord::xy(2.0, 1.5),
                Coord::xy(1.0, 1.5),
                Coord::xy(1.0, 0.5),
            ])],
        },
        Geometry::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() },
        Geometry::MultiCurve(vec![
            Curve::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)]),
            Curve::CircularString(vec![Coord::xy(1.0, 1.0), Coord::xy(2.0, 2.0), Coord::xy(3.0, 1.0)]),
        ]),
        Geometry::MultiCurve(Vec::new()),
        Geometry::MultiSurface(vec![
            Surface::Polygon {
                exterior: Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(2.0, 2.0), Coord::xy(0.0, 2.0)]),
                interiors: Vec::new(),
            },
            Surface::CurvePolygon {
                exterior: Curve::CircularString(vec![Coord::xy(10.0, 0.0), Coord::xy(12.0, 0.0), Coord::xy(10.0, 0.0)]),
                interiors: Vec::new(),
            },
        ]),
        Geometry::MultiSurface(Vec::new()),
    ];

    for geom in &cases {
        let fg = geom.to_jsonfg().unwrap();
        let back = Geometry::from_geojson(&fg).unwrap();
        assert_eq!(&back, geom, "JSON-FG round-trip failed for {fg}");

        // Plain GeoJSON mode linearizes curves and produces RFC 7946 types only.
        let gj = geom.to_geojson(&GeoJsonGeometryOptions::default()).unwrap();
        let lin_back = Geometry::from_geojson(&gj).unwrap();
        assert!(!lin_back.is_curved(), "default to_geojson should linearize curves: {gj}");
    }

    // Empty Polygon writes `"coordinates":[]` matching GDAL.
    let empty_poly = Geometry::Polygon { exterior: Ring::new(Vec::new()), interiors: Vec::new() };
    assert_eq!(empty_poly.to_geojson(&GeoJsonGeometryOptions::default()).unwrap(), r#"{"type":"Polygon","coordinates":[]}"#);

    // RFC 7946 winding enforces CCW exterior and CW hole.
    let cw_poly = Geometry::Polygon {
        exterior: Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(0.0, 4.0), Coord::xy(4.0, 4.0), Coord::xy(4.0, 0.0)]),
        interiors: vec![Ring::new(vec![Coord::xy(1.0, 1.0), Coord::xy(2.0, 1.0), Coord::xy(2.0, 2.0), Coord::xy(1.0, 2.0)])],
    };
    let rfc = cw_poly.to_geojson(&GeoJsonGeometryOptions { rfc7946: true, ..Default::default() }).unwrap();
    let Geometry::Polygon { exterior, interiors } = Geometry::from_geojson(&rfc).unwrap() else {
        panic!("expected Polygon");
    };
    assert!(exterior.signed_area() > 0.0, "RFC 7946 exterior should be CCW");
    assert!(interiors[0].signed_area() < 0.0, "RFC 7946 hole should be CW");
}

#[test]
fn jsonfg_parse_and_format_return_descriptive_errors() {
    let invalid_inputs = [
        "not json",
        "[]",
        r#"{"coordinates":[1,2]}"#,
        r#"{"type":"UnknownType","coordinates":[]}"#,
        r#"{"type":"Point","coordinates":[]}"#,
        r#"{"type":"Point","coordinates":[1]}"#,
        r#"{"type":"Point","coordinates":["x",1]}"#,
        r#"{"type":"LineString"}"#,
        r#"{"type":"CircularString","coordinates":[[0,0],[1,1]]}"#,
        r#"{"type":"CircularString","coordinates":[[0,0],[1,1],[2,0],[3,1]]}"#,
        r#"{"type":"CompoundCurve"}"#,
        r#"{"type":"CompoundCurve","geometries":[{"type":"Point","coordinates":[0,0]}]}"#,
        r#"{"type":"CompoundCurve","geometries":[{"type":"LineString","coordinates":[[0,0],[1,0]]},{"type":"CircularString","coordinates":[[5,0],[6,1],[7,0]]}]}"#,
        r#"{"type":"CurvePolygon","geometries":[{"type":"Point","coordinates":[0,0]}]}"#,
        r#"{"type":"CurvePolygon","geometries":[{"type":"LineString","coordinates":[[0,0],[1,0],[1,1]]}]}"#,
        r#"{"type":"MultiCurve","geometries":[{"type":"Polygon","coordinates":[]}]}"#,
        r#"{"type":"MultiSurface","geometries":[{"type":"LineString","coordinates":[[0,0],[1,1]]}]}"#,
    ];
    for input in invalid_inputs {
        let err = Geometry::from_geojson(input).unwrap_err();
        assert!(matches!(err, Error::InvalidData(_)), "expected InvalidData for {input}, got {err:?}");
        assert!(!err.to_string().is_empty());
    }

    // Excessive nesting depth fails cleanly.
    let mut nested = r#"{"type":"Point","coordinates":[0,0]}"#.to_string();
    for _ in 0..70 {
        nested = format!(r#"{{"type":"GeometryCollection","geometries":[{nested}]}}"#);
    }
    assert!(matches!(Geometry::from_geojson(&nested), Err(Error::InvalidData(_))));

    // Non-finite coordinates and invalid max_angle_step_deg fail on write.
    let nan_pt = Geometry::point(f64::NAN, 1.0);
    assert!(matches!(nan_pt.to_geojson(&GeoJsonGeometryOptions::default()), Err(Error::InvalidData(_))));
    let arc = Geometry::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(2.0, 0.0)]);
    assert!(matches!(
        arc.to_geojson(&GeoJsonGeometryOptions { max_angle_step_deg: Some(0.0), ..Default::default() }),
        Err(Error::InvalidArgument(_))
    ));
}

#[test]
fn ewkb_round_trip_with_srid_dimensions_and_curves() {
    let pt_zm = Geometry::Point(Coord { x: 1.0, y: 2.0, z: Some(3.0), m: Some(4.0) });
    assert!(pt_zm.has_z());
    assert!(pt_zm.has_m());

    let ewkb = pt_zm.to_ewkb(Some(25832));
    // Verify PostGIS EWKB header: byte order 1, type 1 | Z | M | SRID = 0xE0000001, SRID 25832.
    assert_eq!(ewkb[0], 1);
    assert_eq!(u32::from_le_bytes(ewkb[1..5].try_into().unwrap()), 0xE000_0001);
    assert_eq!(i32::from_le_bytes(ewkb[5..9].try_into().unwrap()), 25832);
    let (decoded, srid) = Geometry::from_ewkb(&ewkb).unwrap();
    assert_eq!(decoded, pt_zm);
    assert_eq!(srid, Some(25832));
    // Geometry::from_wkb also reads EWKB.
    assert_eq!(Geometry::from_wkb(&ewkb).unwrap(), pt_zm);

    // Without SRID, SRID bit is clear and from_ewkb reports None.
    let no_srid = pt_zm.to_ewkb(None);
    assert_eq!(u32::from_le_bytes(no_srid[1..5].try_into().unwrap()), 0xC000_0001);
    assert_eq!(Geometry::from_ewkb(&no_srid).unwrap(), (pt_zm.clone(), None));

    // Curved MultiSurface with SRID only on outer header.
    let ms = Geometry::MultiSurface(vec![
        Surface::Polygon {
            exterior: Ring::new(vec![Coord::xyz(0.0, 0.0, 1.0), Coord::xyz(2.0, 0.0, 1.0), Coord::xyz(2.0, 2.0, 1.0)]),
            interiors: Vec::new(),
        },
        Surface::CurvePolygon {
            exterior: Curve::CircularString(vec![Coord::xyz(10.0, 0.0, 2.0), Coord::xyz(12.0, 0.0, 2.0), Coord::xyz(10.0, 0.0, 2.0)]),
            interiors: Vec::new(),
        },
    ]);
    let ms_ewkb = ms.to_ewkb(Some(25832));
    assert_eq!(u32::from_le_bytes(ms_ewkb[1..5].try_into().unwrap()), 0xA000_000C);
    // Child 0 starts at offset 1 + 4 + 4 + 4 = 13: Polygon Z without SRID flag (0x80000003).
    assert_eq!(u32::from_le_bytes(ms_ewkb[14..18].try_into().unwrap()), 0x8000_0003);
    let (ms_back, ms_srid) = Geometry::from_ewkb(&ms_ewkb).unwrap();
    assert_eq!(ms_back, ms);
    assert_eq!(ms_srid, Some(25832));

    // Trailing bytes and invalid byte order are rejected by from_ewkb.
    let mut with_trailing = ewkb.clone();
    with_trailing.push(0);
    assert!(Geometry::from_ewkb(&with_trailing).is_err());
    let mut bad_order = ewkb;
    bad_order[0] = 2;
    assert!(Geometry::from_ewkb(&bad_order).is_err());
}

#[test]
fn single_multi_and_force_to_preserve_arcs_and_dimensions() {
    let arc = Geometry::CircularString(vec![Coord::xyz(0.0, 0.0, 5.0), Coord::xyz(1.0, 1.0, 6.0), Coord::xyz(2.0, 0.0, 7.0)]);
    let mc = arc.to_multi();
    assert_eq!(mc.geom_type(), GeometryType::MultiCurve);
    assert!(mc.is_curved());
    assert!(mc.has_z());
    assert_eq!(mc.to_single(), arc);

    let cc = Geometry::CompoundCurve(vec![
        CurveSegment::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0)]),
        CurveSegment::CircularString(vec![Coord::xy(1.0, 0.0), Coord::xy(2.0, 1.0), Coord::xy(3.0, 0.0)]),
    ]);
    let mc_cc = cc.to_multi();
    assert_eq!(mc_cc.geom_type(), GeometryType::MultiCurve);
    assert_eq!(mc_cc.to_single(), cc);

    let cp = Geometry::CurvePolygon {
        exterior: Curve::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(0.0, 0.0)]),
        interiors: Vec::new(),
    };
    let ms = cp.to_multi();
    assert_eq!(ms.geom_type(), GeometryType::MultiSurface);
    assert_eq!(ms.to_single(), cp);

    // Multi-part with >1 member stays multi on to_single.
    let two_arcs = Geometry::MultiCurve(vec![
        Curve::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(2.0, 0.0)]),
        Curve::LineString(vec![Coord::xy(3.0, 0.0), Coord::xy(4.0, 0.0)]),
    ]);
    assert_eq!(two_arcs.to_single(), two_arcs);

    // Empty single <-> multi.
    assert_eq!(Geometry::CircularString(Vec::new()).to_multi(), Geometry::MultiCurve(Vec::new()));
    assert_eq!(Geometry::MultiCurve(Vec::new()).to_single(), Geometry::CompoundCurve(Vec::new()));
    assert_eq!(
        Geometry::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() }.to_multi(),
        Geometry::MultiSurface(Vec::new())
    );

    // force_to preserves Z and arcs.
    assert_eq!(arc.force_to(GeometryType::MultiCurve), mc);
    assert_eq!(mc.force_to(GeometryType::CircularString), arc);
    let forced_cc = arc.force_to(GeometryType::CompoundCurve);
    assert_eq!(forced_cc.geom_type(), GeometryType::CompoundCurve);
    assert!(forced_cc.has_z());
}

#[test]
fn geometry_reproject_and_transformer_preserve_arcs() {
    let utm = SpatialRef::from_epsg(25832).unwrap();
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    let arc = Geometry::CircularString(vec![
        Coord::xyz(500_000.0, 5_700_000.0, 42.0),
        Coord::xyz(500_010.0, 5_700_010.0, 43.0),
        Coord::xyz(500_020.0, 5_700_000.0, 44.0),
    ]);
    let opts = TransformOptions::default();
    let wgs_arc = arc.reproject(&utm, &wgs84, &opts).unwrap();
    assert_eq!(wgs_arc.geom_type(), GeometryType::CircularString);
    assert!(wgs_arc.has_z());
    let back = Transformer::new(&wgs84, &utm).unwrap().transform_geometry(&wgs_arc).unwrap();
    for (a, b) in arc.all_coords().iter().zip(back.all_coords()) {
        assert!((a.x - b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6, "round-trip drift: {a:?} vs {b:?}");
        assert_eq!(a.z, b.z);
    }

    // Same CRS returns identical geometry.
    assert_eq!(arc.reproject(&utm, &utm, &opts).unwrap(), arc);
}

#[test]
fn jsonfg_rejects_measures_and_non_finite_linearization_and_applies_rfc7946_to_curves() {
    // Unsupported `measures` member is rejected at top level and inside collections.
    let top = Geometry::from_geojson(r#"{"type":"Point","coordinates":[1,2],"measures":[7]}"#);
    assert!(matches!(top, Err(Error::InvalidData(_))), "expected InvalidData for top-level measures, got {top:?}");
    let nested =
        Geometry::from_geojson(r#"{"type":"GeometryCollection","geometries":[{"type":"Point","coordinates":[1,2],"measures":[7]}]}"#);
    assert!(matches!(nested, Err(Error::InvalidData(_))), "expected InvalidData for nested measures, got {nested:?}");

    // Finite curved inputs whose linearization produces non-finite Z must be rejected.
    let overflow_arc =
        Geometry::CircularString(vec![Coord::xyz(0.0, 0.0, 1e308), Coord::xyz(1.0, 1.0, -1e308), Coord::xyz(2.0, 0.0, 1e308)]);
    let err = overflow_arc.to_geojson(&GeoJsonGeometryOptions::default());
    assert!(matches!(err, Err(Error::InvalidData(_))), "expected InvalidData on non-finite linearized Z, got {err:?}");
    // Preserving the curve keeps finite control points valid.
    assert!(overflow_arc.to_jsonfg().is_ok());

    // RFC 7946 winding applies to preserved CurvePolygon and MultiSurface without linearizing.
    let cw_curve_poly = Geometry::CurvePolygon {
        exterior: Curve::LineString(vec![
            Coord::xy(0.0, 0.0),
            Coord::xy(0.0, 4.0),
            Coord::xy(4.0, 4.0),
            Coord::xy(4.0, 0.0),
            Coord::xy(0.0, 0.0),
        ]),
        interiors: vec![Curve::CircularString(vec![
            Coord::xy(1.0, 2.0),
            Coord::xy(2.0, 1.0),
            Coord::xy(3.0, 2.0),
            Coord::xy(2.0, 3.0),
            Coord::xy(1.0, 2.0),
        ])],
    };
    let opts = GeoJsonGeometryOptions { allow_curve: true, rfc7946: true, max_angle_step_deg: None };
    let encoded = cw_curve_poly.to_geojson(&opts).unwrap();
    let decoded = Geometry::from_geojson(&encoded).unwrap();
    let Geometry::CurvePolygon { exterior: _, interiors } = &decoded else {
        panic!("expected CurvePolygon, got {decoded:?}");
    };
    assert!(matches!(interiors[0], Curve::CircularString(_)), "hole should stay CircularString");
    let Geometry::Polygon { exterior: lin_ext, interiors: lin_int } = decoded.to_linear() else {
        panic!("expected linearized Polygon");
    };
    assert!(lin_ext.signed_area() > 0.0, "CurvePolygon exterior should be CCW");
    assert!(lin_int[0].signed_area() < 0.0, "CurvePolygon hole should be CW");

    let ms = Geometry::MultiSurface(vec![Surface::CurvePolygon {
        exterior: Curve::LineString(vec![
            Coord::xy(0.0, 0.0),
            Coord::xy(0.0, 4.0),
            Coord::xy(4.0, 4.0),
            Coord::xy(4.0, 0.0),
            Coord::xy(0.0, 0.0),
        ]),
        interiors: Vec::new(),
    }]);
    let ms_decoded = Geometry::from_geojson(&ms.to_geojson(&opts).unwrap()).unwrap();
    assert_eq!(ms_decoded.geom_type(), GeometryType::MultiSurface);
    let Geometry::MultiPolygon(polys) = ms_decoded.to_linear() else {
        panic!("expected linearized MultiPolygon");
    };
    assert!(polys[0].0.signed_area() > 0.0, "MultiSurface CurvePolygon exterior should be CCW");
}

#[test]
fn force_to_preserves_original_curve_on_failure_and_honours_explicit_spec_dims() {
    use terrio::ops::vector_geom::GeometryTypeSpec;

    let open_arc = Geometry::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(2.0, 0.0)]);
    assert_eq!(open_arc.force_to(GeometryType::Polygon), open_arc);
    assert_eq!(open_arc.force_to(GeometryType::MultiPolygon), open_arc);

    // Explicit Z/M dimension suffixes promote coordinates; unsuffixed preserves source dimensions.
    let pt2d = Geometry::point(1.0, 2.0);
    let mpz = pt2d.force_to_spec(GeometryTypeSpec::parse("MultiPointZ").unwrap());
    assert_eq!(mpz.geom_type(), GeometryType::MultiPoint);
    assert!(mpz.has_z());
    assert!(!mpz.has_m());

    let pt3d = Geometry::point_z(1.0, 2.0, 9.0);
    let mp_keep = pt3d.force_to_spec(GeometryTypeSpec::parse("MultiPoint").unwrap());
    assert_eq!(mp_keep, Geometry::MultiPoint(vec![Coord::xyz(1.0, 2.0, 9.0)]));
}

#[test]
fn map_opt_many_preserves_terminal_errors_and_worker_warnings() {
    use terrio::GmlGeometryReadOptions;
    use terrio::ops::geometry::map_opt_many;

    let err = map_opt_many(&[Some(1u8), Some(2u8)], |&v| if v == 2 { Err(Error::ResourceLimit("budget exceeded".into())) } else { Ok(v) })
        .unwrap_err();
    assert!(err.is_resource_refusal(), "ResourceLimit must remain a resource refusal: {err:?}");
    assert!(err.to_string().contains("feature 1"));

    let dec_err = map_opt_many(&[Some(1u8)], |_| Err::<u8, _>(Error::DecodedLimitExceeded { resource: "tile", limit: 16 })).unwrap_err();
    assert!(dec_err.is_resource_refusal(), "DecodedLimitExceeded must remain a resource refusal: {dec_err:?}");

    // Worker warnings from parallel GML parsing reach the caller thread on both success and failure.
    let warn_gml = r#"<gml:Point xmlns:gml="http://www.opengis.net/gml/3.2" srsName=""><gml:pos>1 2</gml:pos></gml:Point>"#;
    let _ = terrio::warnings::take();
    let batch_ok = map_opt_many(&[Some(warn_gml), Some(warn_gml), None, Some(warn_gml)], |s| {
        Geometry::from_gml_with_options(s, &GmlGeometryReadOptions::default())
    })
    .unwrap();
    assert_eq!(batch_ok.len(), 4);
    let ok_warns = terrio::warnings::take();
    assert_eq!(ok_warns.len(), 3, "expected one indexed warning per non-None item: {ok_warns:?}");
    assert!(ok_warns[0].starts_with("feature 0: "), "{ok_warns:?}");
    assert!(ok_warns[1].starts_with("feature 1: "), "{ok_warns:?}");
    assert!(ok_warns[2].starts_with("feature 3: "), "{ok_warns:?}");

    let _ = terrio::warnings::take();
    let batch_err = map_opt_many(&[Some(warn_gml), Some("<gml:NotAGeom/>")], |s| {
        Geometry::from_gml_with_options(s, &GmlGeometryReadOptions::default())
    });
    assert!(batch_err.is_err());
    let err_warns = terrio::warnings::take();
    assert_eq!(err_warns.len(), 1, "{err_warns:?}");
    assert!(err_warns[0].starts_with("feature 0: "), "{err_warns:?}");
}

#[test]
fn has_arcs_distinguishes_circular_arcs_from_linear_curve_containers() {
    let cases: &[(&str, bool, bool)] = &[
        ("POINT (0 0)", false, false),
        ("LINESTRING (0 0, 1 1)", false, false),
        ("POLYGON ((0 0, 1 0, 1 1, 0 0))", false, false),
        ("CIRCULARSTRING EMPTY", true, true),
        ("CIRCULARSTRING (0 0, 1 1, 2 0)", true, true),
        ("COMPOUNDCURVE EMPTY", true, false),
        ("COMPOUNDCURVE ((0 0, 1 0, 1 1))", true, false),
        ("COMPOUNDCURVE ((0 0, 1 0), CIRCULARSTRING (1 0, 2 1, 3 0))", true, true),
        ("CURVEPOLYGON EMPTY", true, false),
        ("CURVEPOLYGON ((0 0, 1 0, 1 1, 0 0))", true, false),
        ("CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 0)))", true, false),
        ("CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 0 0))", true, true),
        ("CURVEPOLYGON ((0 0, 10 0, 10 10, 0 10, 0 0), CIRCULARSTRING (2 2, 4 2, 2 2))", true, true),
        ("MULTICURVE EMPTY", true, false),
        ("MULTICURVE ((0 0, 1 1))", true, false),
        ("MULTICURVE (COMPOUNDCURVE ((0 0, 1 1)))", true, false),
        ("MULTICURVE (CIRCULARSTRING EMPTY)", true, true),
        ("MULTICURVE (CIRCULARSTRING (0 0, 1 1, 2 0))", true, true),
        ("MULTISURFACE EMPTY", true, false),
        ("MULTISURFACE (((0 0, 1 0, 1 1, 0 0)))", true, false),
        ("MULTISURFACE (CURVEPOLYGON ((0 0, 1 0, 1 1, 0 0)))", true, false),
        ("MULTISURFACE (CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 0 0)))", true, true),
        ("GEOMETRYCOLLECTION (CURVEPOLYGON ((0 0, 1 0, 1 1, 0 0)))", true, false),
        ("GEOMETRYCOLLECTION (CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 0 0)))", true, true),
    ];
    for &(wkt, expected_curved, expected_arcs) in cases {
        let g = Geometry::from_wkt(wkt).unwrap_or_else(|e| panic!("failed to parse {wkt}: {e}"));
        assert_eq!(g.is_curved(), expected_curved, "is_curved mismatch for {wkt}");
        assert_eq!(g.has_arcs(), expected_arcs, "has_arcs mismatch for {wkt}");
    }
}

#[test]
fn wkb_unclosed_rings_warn_and_force_to_refuses_unclosed_curve_polygon() {
    use terrio::ops::geometry::map_opt_many;

    // Craft little-endian ISO WKB for an unclosed Polygon: POLYGON ((0 0, 1 0, 1 1, 0 1)).
    let mut unclosed_poly_wkb = Vec::new();
    unclosed_poly_wkb.push(1);
    unclosed_poly_wkb.extend_from_slice(&3u32.to_le_bytes()); // Polygon
    unclosed_poly_wkb.extend_from_slice(&1u32.to_le_bytes()); // 1 ring
    unclosed_poly_wkb.extend_from_slice(&4u32.to_le_bytes()); // 4 points (unclosed)
    for (x, y) in [(0.0f64, 0.0f64), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
        unclosed_poly_wkb.extend_from_slice(&x.to_le_bytes());
        unclosed_poly_wkb.extend_from_slice(&y.to_le_bytes());
    }

    let _ = terrio::warnings::take();
    assert!(Geometry::from_wkb(&unclosed_poly_wkb).is_ok());
    let warns = terrio::warnings::take();
    assert_eq!(warns, vec!["WKB: non-closed ring detected"]);

    let _ = terrio::warnings::take();
    assert!(Geometry::from_ewkb(&unclosed_poly_wkb).is_ok());
    assert_eq!(terrio::warnings::take(), vec!["WKB: non-closed ring detected"]);

    // Trailing bytes rejected by from_ewkb must not emit a spurious warning.
    let mut bad_ewkb = unclosed_poly_wkb.clone();
    bad_ewkb.push(0);
    let _ = terrio::warnings::take();
    assert!(Geometry::from_ewkb(&bad_ewkb).is_err());
    assert!(terrio::warnings::take().is_empty());

    // Closed Polygon WKB emits no warning.
    let closed_poly = Geometry::from_wkt("POLYGON ((0 0, 1 0, 1 1, 0 1, 0 0))").unwrap();
    let closed_wkb = closed_poly.to_wkb();
    let _ = terrio::warnings::take();
    assert!(Geometry::from_wkb(&closed_wkb).is_ok());
    assert!(terrio::warnings::take().is_empty());

    // Unclosed CurvePolygon WKB warns on decode and force_to refuses conversion to Polygon / MultiPolygon.
    let unclosed_cp = Geometry::from_wkt("CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 1)))").unwrap();
    let unclosed_cp_wkb = unclosed_cp.to_wkb();
    let _ = terrio::warnings::take();
    let decoded_cp = Geometry::from_wkb(&unclosed_cp_wkb).unwrap();
    assert_eq!(terrio::warnings::take(), vec!["WKB: non-closed ring detected"]);
    assert_eq!(decoded_cp, unclosed_cp);
    assert_eq!(decoded_cp.force_to(GeometryType::Polygon), unclosed_cp);
    assert_eq!(decoded_cp.force_to(GeometryType::MultiPolygon), unclosed_cp);

    let unclosed_ms = unclosed_cp.to_multi();
    assert_eq!(unclosed_ms.force_to(GeometryType::Polygon), unclosed_ms);
    assert_eq!(unclosed_ms.force_to(GeometryType::MultiPolygon), unclosed_ms);

    // Closed CurvePolygon converts cleanly to Polygon.
    let closed_cp = Geometry::from_wkt("CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 1, 0 0)))").unwrap();
    let closed_cp_wkb = closed_cp.to_wkb();
    let _ = terrio::warnings::take();
    let decoded_closed_cp = Geometry::from_wkb(&closed_cp_wkb).unwrap();
    assert!(terrio::warnings::take().is_empty());
    assert_eq!(decoded_closed_cp.force_to(GeometryType::Polygon), closed_poly);

    // Large batch retains all per-feature warnings in order without losing early items.
    let batch: Vec<Option<Vec<u8>>> = (0..120).map(|_| Some(unclosed_poly_wkb.clone())).collect();
    let _ = terrio::warnings::take();
    map_opt_many(&batch, |b| Geometry::from_wkb(b).map_err(Error::from)).unwrap();
    let batch_warns = terrio::warnings::take();
    assert_eq!(batch_warns.len(), 120);
    assert_eq!(batch_warns[0], "feature 0: WKB: non-closed ring detected");
    assert_eq!(batch_warns[119], "feature 119: WKB: non-closed ring detected");
}

#[test]
fn reproject_same_crs_respects_coordinate_epoch_motion() {
    use terrio::ops::geometry::reproject_wkb_many;

    // EPSG:8252 (NAD83(CSRS)v6 geographic) has a point-motion operation (datum 1197).
    // With only_best=true and no velocity grid installed, differing epochs must not take the
    // identity shortcut and instead consult the transformer (matching Transformer::with_options).
    let crs = SpatialRef::from_epsg(8252).unwrap();
    let pt = Geometry::point(-75.0, 45.0);
    let equal_opts = TransformOptions {
        source_coordinate_epoch: Some(2010.0),
        target_coordinate_epoch: Some(2010.0),
        only_best: true,
        ..Default::default()
    };
    assert_eq!(pt.reproject(&crs, &crs, &equal_opts).unwrap(), pt);

    for (src_epoch, dst_epoch) in [(Some(2010.0), Some(2020.0)), (Some(2010.0), None), (None, Some(2010.0))] {
        let diff_opts = TransformOptions {
            source_coordinate_epoch: src_epoch,
            target_coordinate_epoch: dst_epoch,
            only_best: true,
            ..Default::default()
        };
        let direct = Transformer::with_options(&crs, &crs, &diff_opts).and_then(|t| t.transform_geometry(&pt));
        let single = pt.reproject(&crs, &crs, &diff_opts);
        let batch = reproject_wkb_many(&[Some(pt.to_wkb())], &crs, &crs, &diff_opts, None);
        assert_eq!(
            single.is_ok(),
            direct.is_ok(),
            "Geometry::reproject must match Transformer::with_options for epochs ({src_epoch:?} -> {dst_epoch:?})"
        );
        assert_eq!(
            batch.is_ok(),
            direct.is_ok(),
            "reproject_wkb_many must match Transformer::with_options for epochs ({src_epoch:?} -> {dst_epoch:?})"
        );
        if let (Ok(expected), Ok(got_single), Ok(got_batch)) = (direct, single, batch) {
            assert_eq!(got_single, expected);
            assert_eq!(Geometry::from_wkb(got_batch[0].as_deref().unwrap()).unwrap(), expected);
        }
    }
}

#[test]
fn gml_discontinuous_curves_unclosed_rings_error_reasons_and_full_circles() {
    use terrio::{GmlGeometryOptions, GmlGeometryReadOptions};

    // 1. Discontinuous segments in Curve / CompositeCurve are rejected with an explicit reason.
    let disc = r#"<gml:Curve xmlns:gml="http://www.opengis.net/gml/3.2"><gml:segments>
        <gml:LineStringSegment><gml:posList>0 0 1 0</gml:posList></gml:LineStringSegment>
        <gml:Arc><gml:posList>5 5 6 6 7 5</gml:posList></gml:Arc>
    </gml:segments></gml:Curve>"#;
    let err = Geometry::from_gml(disc).unwrap_err();
    assert!(matches!(err, Error::InvalidData(_)));
    assert!(err.to_string().contains("contiguous"), "{err}");

    // 2. Unclosed LinearRing warns by default and fails when accept_unclosed_ring=false.
    let unclosed = r#"<gml:Polygon xmlns:gml="http://www.opengis.net/gml/3.2">
        <gml:exterior><gml:LinearRing><gml:posList>0 0 1 0 1 1 0 1</gml:posList></gml:LinearRing></gml:exterior>
    </gml:Polygon>"#;
    let _ = terrio::warnings::take();
    assert!(Geometry::from_gml(unclosed).is_ok());
    let warns = terrio::warnings::take();
    assert!(warns.iter().any(|w| w.contains("non-closed ring")), "{warns:?}");
    let strict_err =
        Geometry::from_gml_with_options(unclosed, &GmlGeometryReadOptions { accept_unclosed_ring: false, ..Default::default() })
            .unwrap_err();
    assert!(matches!(strict_err, Error::InvalidData(_)));
    assert!(strict_err.to_string().contains("non-closed ring"), "{strict_err}");

    // 3. Invalid ArcString carries the specific reason in the returned error.
    let bad_arc = r#"<gml:Curve xmlns:gml="http://www.opengis.net/gml/3.2"><gml:segments>
        <gml:ArcString><gml:posList>0 0 1 1 2 0 3 1</gml:posList></gml:ArcString>
    </gml:segments></gml:Curve>"#;
    let arc_err = Geometry::from_gml(bad_arc).unwrap_err();
    assert!(matches!(arc_err, Error::InvalidData(_)));
    assert!(arc_err.to_string().contains("ArcString"), "{arc_err}");

    // Invalid members inside MultiCurve fail with the underlying reason rather than being dropped.
    let bad_multi = r#"<gml:MultiCurve xmlns:gml="http://www.opengis.net/gml/3.2">
        <gml:curveMember><gml:Curve><gml:segments>
            <gml:ArcString><gml:posList>0 0 1 1 2 0 3 1</gml:posList></gml:ArcString>
        </gml:segments></gml:Curve></gml:curveMember>
    </gml:MultiCurve>"#;
    let multi_err = Geometry::from_gml(bad_multi).unwrap_err();
    assert!(matches!(multi_err, Error::InvalidData(_)));
    assert!(multi_err.to_string().contains("ArcString"), "{multi_err}");

    // 4. Three-point SQL/MM full circle (A, B, A) writes as <gml:Circle> with 3 distinct points.
    let circle = Geometry::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(0.0, 0.0)]);
    let xml = circle.to_gml(&GmlGeometryOptions::default()).unwrap();
    assert_eq!(xml, "<gml:Curve><gml:segments><gml:Circle><gml:posList>0 0 1 1 2 0</gml:posList></gml:Circle></gml:segments></gml:Curve>");
    let back = Geometry::from_gml(&xml).unwrap();
    assert_eq!(back.bbox(), circle.bbox());
}
