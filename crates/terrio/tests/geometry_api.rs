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
