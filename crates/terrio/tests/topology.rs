//! Planar topology contracts, measured on known shapes independently of the algorithm.
use terrio::ops::topology::{self, BufferOptions, CleanOptions, OverlayOperation as Op};
use terrio::vector::Coord;
use terrio::{Feature, FieldDef, FieldType, FieldValue as V, Geometry, Layer};

fn rect(x: f64, y: f64, w: f64, h: f64) -> Geometry {
    Geometry::polygon(vec![Coord::xy(x, y), Coord::xy(x + w, y), Coord::xy(x + w, y + h), Coord::xy(x, y + h), Coord::xy(x, y)], vec![])
}
fn bowtie() -> Geometry {
    Geometry::polygon(vec![Coord::xy(0., 0.), Coord::xy(2., 2.), Coord::xy(0., 2.), Coord::xy(2., 0.), Coord::xy(0., 0.)], vec![])
}
fn layer(shapes: Vec<Option<Geometry>>) -> Layer {
    let mut l = Layer::new("shapes").with_crs_epsg(3857);
    l.schema.add_field(FieldDef::new("kind", FieldType::Text));
    for (i, g) in shapes.into_iter().enumerate() {
        l.features.push(Feature { fid: u64::MAX - i as u64, geometry: g, attributes: vec![V::Text("a".into())] });
    }
    l
}
fn area(g: &Geometry) -> f64 {
    let ring = |r: &terrio::vector::Ring| {
        r.0.iter().zip(r.0.iter().cycle().skip(1)).take(r.0.len()).map(|(a, b)| a.x * b.y - b.x * a.y).sum::<f64>().abs() / 2.
    };
    match g {
        Geometry::Polygon { exterior, interiors } => ring(exterior) - interiors.iter().map(ring).sum::<f64>(),
        Geometry::MultiPolygon(ps) => ps.iter().map(|(e, i)| ring(e) - i.iter().map(ring).sum::<f64>()).sum(),
        Geometry::GeometryCollection(gs) => gs.iter().map(area).sum(),
        _ => 0.,
    }
}
fn total(l: &Layer) -> f64 {
    l.features.iter().filter_map(|f| f.geometry.as_ref()).map(area).sum()
}
fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-6, "{a} != {b}");
}

#[test]
fn buffers_points_lines_polygons_and_nulls_in_crs_units() {
    let input = layer(vec![Some(Geometry::point(5., 5.)), None]);
    let out = topology::buffer(&input, &BufferOptions { distance: 10., ..Default::default() }).unwrap();
    assert!((total(&out) - 100. * std::f64::consts::PI).abs() < 0.2);
    assert_eq!(out.features[0].fid, u64::MAX);
    assert_eq!(out.features[0].attributes, input.features[0].attributes);
    assert!(out.features[1].geometry.is_none());
    assert!(terrio::crs::SpatialRef::from_layer(&out).same_as(&terrio::crs::SpatialRef::from_layer(&input)));
    let out = topology::buffer(&layer(vec![Some(rect(0., 0., 10., 10.))]), &BufferOptions { distance: -1., ..Default::default() }).unwrap();
    close(total(&out), 64.);
    let out = topology::buffer(&input, &BufferOptions { distance: -1., ..Default::default() }).unwrap();
    close(total(&out), 0.);
    let lines = layer(vec![Some(Geometry::line_string(vec![Coord::xy(0., 0.), Coord::xy(10., 0.)]))]);
    let out = topology::buffer(&lines, &BufferOptions { distance: 1., ..Default::default() }).unwrap();
    assert!((total(&out) - (20. + std::f64::consts::PI)).abs() < 0.01);
    let geographic = Layer { crs: Layer::new("x").with_crs_epsg(4326).crs, ..input };
    let out = topology::buffer(&geographic, &BufferOptions { distance: 1., ..Default::default() }).unwrap();
    let coords = out.features[0].geometry.as_ref().unwrap().all_coords();
    close(coords.iter().map(|c| c.x).fold(f64::NEG_INFINITY, f64::max), 6.);
}

/// A layer of many features is buffered in chunks: each feature gives what it gives alone, in the
/// layer's order, and the error is that of the first invalid one.
#[test]
fn buffers_of_a_layer_are_those_of_its_features_in_order() {
    let shape = |i: usize| {
        let at = i as f64 * 7.;
        match i % 6 {
            0 => Some(Geometry::point(at, 1.)),
            1 => Some(Geometry::line_string(vec![Coord::xy(at, 0.), Coord::xy(at + 10., 3.), Coord::xy(at, 9.)])),
            2 => Some(rect(at, 0., 5., 1. + i as f64)),
            3 => None,
            4 => Some(Geometry::MultiPolygon(vec![])),
            _ => Some(Geometry::multi_point(vec![Coord::xy(at, 0.), Coord::xy(at + 1., 0.), Coord::xy(at + 90., 0.)])),
        }
    };
    for distance in [2., -0.4] {
        let options = BufferOptions { distance, quadrant_segments: 4 };
        for n in [0, 1, 17, 300] {
            let input = layer((0..n).map(shape).collect());
            let out = topology::buffer(&input, &options).unwrap();
            assert_eq!(out.features.len(), n);
            for (f, got) in input.features.iter().zip(&out.features) {
                let mut alone = layer(vec![]);
                alone.features.push(f.clone());
                let want = topology::buffer(&alone, &options).unwrap().features.remove(0);
                assert_eq!((got.fid, &got.geometry, &got.attributes), (want.fid, &want.geometry, &want.attributes));
            }
        }
    }
    let mut input = layer((0..300).map(shape).collect());
    for i in [290, 120] {
        input.features[i].geometry = Some(bowtie());
    }
    let error = topology::buffer(&input, &Default::default()).unwrap_err().to_string();
    assert!(error.contains(&format!("feature {} is invalid", u64::MAX - 120)), "{error}");
}

#[test]
fn overlay_areas_attributes_ids_and_empty_results() {
    let a = layer(vec![Some(rect(0., 0., 2., 2.))]);
    let b = layer(vec![Some(rect(1., 0., 2., 2.))]);
    for (op, expected, n) in [(Op::Intersection, 2., 1), (Op::Union, 6., 3), (Op::Difference, 2., 1), (Op::SymmetricDifference, 4., 2)] {
        let out = topology::overlay(&a, &b, op).unwrap();
        close(total(&out), expected);
        assert_eq!(out.features.len(), n);
        assert_eq!(out.schema.fields()[0].name, "a_kind");
        assert_eq!(out.schema.fields()[1].name, "b_kind");
        for (i, f) in out.features.iter().enumerate() {
            assert_eq!(f.fid, i as u64 + 1);
            assert_eq!(f.attributes.len(), 4);
        }
        if op == Op::Intersection {
            assert_eq!(out.features[0].attributes[2], V::Text(u64::MAX.to_string()));
        }
        if op == Op::Difference {
            assert_eq!(out.features[0].attributes[1], V::Null);
            assert_eq!(out.features[0].attributes[3], V::Null);
        }
    }
    let touching = layer(vec![Some(rect(2., 0., 2., 2.))]);
    assert!(topology::overlay(&a, &touching, Op::Intersection).unwrap().features.is_empty());
    let empty = layer(vec![None, Some(Geometry::MultiPolygon(vec![]))]);
    close(total(&topology::overlay(&a, &empty, Op::Union).unwrap()), 4.);
    assert!(topology::overlay(&empty, &empty, Op::Intersection).unwrap().features.is_empty());
    let mut wrong = b.clone();
    wrong.crs = Layer::new("wrong").with_crs_epsg(4326).crs;
    assert!(topology::overlay(&a, &wrong, Op::Union).is_err());
    assert!(topology::overlay(&a, &layer(vec![Some(bowtie())]), Op::Union).is_err());
    assert!(topology::overlay(&a, &layer(vec![Some(Geometry::point(0., 0.))]), Op::Union).is_err());
}

#[test]
fn disjoint_overlay_keeps_both_sides_and_their_attributes() {
    let mut a =
        layer(vec![Some(rect(-10., -10., 2., 2.)), None, Some(Geometry::MultiPolygon(vec![])), Some(Geometry::polygon(vec![], vec![]))]);
    let mut b =
        layer(vec![Some(rect(10., 10., 3., 3.)), None, Some(Geometry::MultiPolygon(vec![])), Some(Geometry::polygon(vec![], vec![]))]);
    a.features[0].attributes[0] = V::Text("left".into());
    b.features[0].attributes[0] = V::Text("right".into());
    for (op, expected_area, count) in [(Op::Difference, 4., 1), (Op::Union, 13., 2), (Op::SymmetricDifference, 13., 2)] {
        let out = topology::overlay(&a, &b, op).unwrap();
        close(total(&out), expected_area);
        assert_eq!(out.len(), count);
        assert_eq!(out.features[0].attributes, vec![V::Text("left".into()), V::Null, V::Text(u64::MAX.to_string()), V::Null]);
        if count == 2 {
            assert_eq!(out.features[1].attributes, vec![V::Null, V::Text("right".into()), V::Null, V::Text(u64::MAX.to_string())]);
        }
        assert!(topology::validity(&out).features.iter().all(|f| f.attributes[4] == V::Boolean(true)));
    }
    assert!(topology::overlay(&a, &b, Op::Intersection).unwrap().is_empty());
}

#[test]
fn indexed_overlay_preserves_pair_order_and_unions_candidate_coverage() {
    let a = layer(vec![Some(rect(0., 0., 2., 2.)), Some(rect(20., 0., 2., 2.))]);
    let b = layer(vec![Some(rect(21., 0., 2., 2.)), Some(rect(1., 0., 2., 2.)), Some(rect(-100., 0., 1., 1.))]);
    for (op, expected, count) in [(Op::Intersection, 4., 2), (Op::Union, 13., 7), (Op::Difference, 4., 2), (Op::SymmetricDifference, 9., 5)]
    {
        let out = topology::overlay(&a, &b, op).unwrap();
        close(total(&out), expected);
        assert_eq!(out.len(), count);
        if matches!(op, Op::Intersection | Op::Union) {
            assert_eq!(out.features[0].attributes[2..], [V::Text(u64::MAX.to_string()), V::Text((u64::MAX - 1).to_string())]);
            assert_eq!(out.features[1].attributes[2..], [V::Text((u64::MAX - 1).to_string()), V::Text(u64::MAX.to_string())]);
        }
    }
    let a = layer(vec![Some(rect(0., 0., 10., 1.))]);
    let b = layer(vec![Some(rect(2., 0., 4., 1.)), Some(rect(4., 0., 4., 1.)), Some(rect(100., 0., 1., 1.))]);
    close(total(&topology::overlay(&a, &b, Op::Difference).unwrap()), 4.);
}

#[test]
fn dissolve_groups_and_nulls_preserve_only_group_attributes() {
    let mut l = layer(vec![Some(rect(0., 0., 2., 2.)), Some(rect(1., 0., 2., 2.)), None]);
    l.features[2].attributes[0] = V::Null;
    let out = topology::dissolve(&l, &["kind".into()]).unwrap();
    assert_eq!(out.features.len(), 2);
    close(total(&out), 6.);
    assert_eq!(out.features[0].attributes, vec![V::Text("a".into()), V::Integer(2)]);
    assert_eq!(out.features[1].attributes, vec![V::Null, V::Integer(1)]);
    assert!(out.features[1].geometry.is_none());
    let all = topology::dissolve(&l, &[]).unwrap();
    assert_eq!(all.schema.len(), 1);
    assert_eq!(all.features[0].attributes, vec![V::Integer(3)]);
    assert!(topology::dissolve(&l, &["missing".into()]).is_err());
    assert!(topology::dissolve(&l, &["kind".into(), "kind".into()]).is_err());
    assert!(topology::dissolve(&layer(vec![]), &[]).unwrap().features.is_empty());
    assert!(topology::dissolve(&layer(vec![Some(Geometry::point(0., 0.))]), &[]).is_err());
}

#[test]
fn validity_reports_and_repairs_type_changes_without_losing_features() {
    let mut l = layer(vec![Some(bowtie()), Some(rect(4., 0., 2., 2.)), None, Some(Geometry::LineString(vec![]))]);
    l.schema = Default::default();
    l.schema.add_field(FieldDef::new("is_valid", FieldType::Text));
    let report = topology::validity(&l);
    assert_eq!(report.schema.fields()[1].name, "is_valid_2");
    assert_eq!(report.features[0].attributes[1], V::Boolean(false));
    assert_eq!(report.features[1].attributes[1], V::Boolean(true));
    assert_eq!(report.features[2].attributes[1], V::Null);
    assert_eq!(report.features[3].attributes[1], V::Boolean(true));
    assert!(report.features[0].attributes[2].as_str().is_some_and(|s| !s.is_empty()));
    let fixed = topology::make_valid(&l).unwrap();
    close(total(&fixed), 6.);
    assert!(matches!(fixed.features[0].geometry, Some(Geometry::MultiPolygon(_))));
    for (a, b) in l.features.iter().zip(&fixed.features) {
        assert_eq!(a.fid, b.fid);
        assert_eq!(a.attributes, b.attributes);
    }
    assert_eq!(topology::validity(&fixed).features[0].attributes[1], V::Boolean(true));
    let mut c = Coord::xyz(0., 0., 3.);
    c.m = Some(4.);
    let point = layer(vec![Some(Geometry::Point(c))]);
    assert_eq!(topology::make_valid(&point).unwrap().features[0].geometry, point.features[0].geometry);
    let collapsed = Geometry::polygon(vec![Coord::xy(0., 0.), Coord::xy(1., 0.), Coord::xy(2., 0.), Coord::xy(0., 0.)], vec![]);
    let fixed = topology::make_valid(&layer(vec![Some(collapsed)])).unwrap();
    close(total(&fixed), 0.);
    assert!(topology::make_valid(&layer(vec![Some(Geometry::point(f64::NAN, 0.))])).is_err());
}

#[test]
fn cleaning_snaps_deduplicates_closes_and_drops_collapsed_parts() {
    let mut a = Coord::xyz(0.1, 0.1, 3.);
    a.m = Some(7.);
    let l =
        layer(vec![Some(Geometry::LineString(vec![a, Coord::xyz(0.2, 0.2, 9.), Coord::xy(0.9, 0.1)])), Some(rect(0., 0., 0.1, 0.1)), None]);
    let out = topology::clean(&l, &CleanOptions { snap_grid: 0.5 }).unwrap();
    let Some(Geometry::LineString(cs)) = &out.features[0].geometry else { panic!("line") };
    assert_eq!(cs.len(), 2);
    assert_eq!((cs[0].x, cs[0].y, cs[0].z, cs[0].m), (0., 0., Some(3.), Some(7.)));
    assert!(out.features[1].geometry.is_none());
    assert!(out.features[2].geometry.is_none());
    let mut point = Coord::xyz(0.25, -0.25, 6.);
    point.m = Some(8.);
    let snapped = topology::clean(&layer(vec![Some(Geometry::Point(point))]), &CleanOptions { snap_grid: 0.5 }).unwrap();
    let Some(Geometry::Point(c)) = &snapped.features[0].geometry else { panic!("point") };
    assert_eq!((c.x, c.y, c.z, c.m), (0.5, -0.5, Some(6.), Some(8.)));
    // The empty exterior drops its holes during cleanup, so check all coordinates first.
    let bad_hole =
        Geometry::Polygon { exterior: terrio::vector::Ring(vec![]), interiors: vec![terrio::vector::Ring(vec![Coord::xy(f64::NAN, 0.)])] };
    let error = topology::clean(&layer(vec![Some(bad_hole)]), &Default::default()).unwrap_err();
    assert!(matches!(error, terrio::Error::InvalidArgument(_)));
    let unclosed = Geometry::polygon(vec![Coord::xy(0., 0.), Coord::xy(1., 0.), Coord::xy(1., 1.), Coord::xy(0., 1.)], vec![]);
    let out = topology::clean(&layer(vec![Some(unclosed)]), &Default::default()).unwrap();
    let Some(Geometry::Polygon { exterior, .. }) = &out.features[0].geometry else { panic!("polygon") };
    assert_eq!(exterior.0.first(), exterior.0.last());
    for grid in [-1., f64::NAN, f64::INFINITY] {
        assert!(topology::clean(&l, &CleanOptions { snap_grid: grid }).is_err());
    }
    for distance in [f64::NAN, f64::INFINITY] {
        assert!(topology::buffer(&l, &BufferOptions { distance, ..Default::default() }).is_err());
    }
    assert!(topology::buffer(&l, &BufferOptions { distance: 1., quadrant_segments: 0 }).is_err());
}

#[test]
fn polygon_holes_collections_and_typed_groups() {
    let mut donut = rect(0., 0., 10., 10.);
    let Geometry::Polygon { interiors, .. } = &mut donut else { unreachable!() };
    let Geometry::Polygon { exterior, .. } = rect(3., 3., 4., 4.) else { unreachable!() };
    interiors.push(exterior);
    let l = layer(vec![Some(donut.clone())]);
    close(total(&topology::buffer(&l, &Default::default()).unwrap()), 84.);
    assert!(topology::overlay(&l, &layer(vec![Some(rect(4., 4., 2., 2.))]), Op::Intersection).unwrap().is_empty());
    close(total(&topology::dissolve(&layer(vec![Some(donut), Some(rect(3., 3., 4., 4.))]), &[]).unwrap()), 100.);
    let collapsed = Geometry::polygon(vec![Coord::xy(0., 0.), Coord::xy(1., 0.), Coord::xy(2., 0.), Coord::xy(0., 0.)], vec![]);
    let collection = layer(vec![Some(Geometry::GeometryCollection(vec![collapsed, Geometry::point(3., 4.)]))]);
    let fixed = topology::clean(&collection, &Default::default()).unwrap();
    let Some(Geometry::GeometryCollection(gs)) = &fixed.features[0].geometry else { panic!("collection") };
    assert_eq!(gs.len(), 1);
    let mut groups = layer(vec![Some(rect(0., 0., 1., 1.)), Some(rect(1., 0., 1., 1.))]);
    groups.schema = Default::default();
    groups.schema.add_field(FieldDef::new("number", FieldType::Float));
    groups.features[0].attributes = vec![V::Float(-0.)];
    groups.features[1].attributes = vec![V::Float(0.)];
    assert_eq!(topology::dissolve(&groups, &["number".into()]).unwrap().len(), 1);
    groups.features[0].attributes[0] = V::Float(f64::NAN);
    assert!(topology::dissolve(&groups, &["number".into()]).is_err());
    let invalid = topology::validity(&layer(vec![Some(Geometry::point(f64::INFINITY, 0.))]));
    assert_eq!(invalid.features[0].attributes[1], V::Boolean(false));
}

#[test]
fn make_valid_repairs_invalid_curved_geometries_and_keeps_valid_curves() {
    let valid_cp = Geometry::from_wkt("CURVEPOLYGON (CIRCULARSTRING (0 0, 2 0, 2 2, 0 2, 0 0))").unwrap();
    let bowtie_cp =
        Geometry::from_wkt("CURVEPOLYGON (COMPOUNDCURVE ((0 0, 10 10, 10 0, 0 10), CIRCULARSTRING (0 10, -2 5, 0 0)))").unwrap();
    let invalid_ms =
        Geometry::from_wkt("MULTISURFACE (CURVEPOLYGON (COMPOUNDCURVE ((0 0, 10 10, 10 0, 0 10), CIRCULARSTRING (0 10, -2 5, 0 0))))")
            .unwrap();
    let degenerate_arc = Geometry::from_wkt("CIRCULARSTRING (1 1, 1 1, 1 1)").unwrap();
    let collapsed_cp = Geometry::from_wkt("CURVEPOLYGON ((0 0, 1 0, 2 0, 0 0))").unwrap();
    let mixed_gc = Geometry::GeometryCollection(vec![valid_cp.clone(), bowtie_cp.clone()]);

    let input = layer(vec![
        Some(valid_cp.clone()),
        Some(bowtie_cp.clone()),
        Some(invalid_ms),
        Some(degenerate_arc),
        Some(collapsed_cp),
        Some(mixed_gc),
    ]);
    let report = topology::validity(&input);
    assert_eq!(report.features[0].attributes[1], V::Boolean(true));
    assert_eq!(report.features[1].attributes[1], V::Boolean(false));
    assert_eq!(report.features[2].attributes[1], V::Boolean(false));
    assert_eq!(report.features[3].attributes[1], V::Boolean(false));
    assert_eq!(report.features[4].attributes[1], V::Boolean(false));
    assert_eq!(report.features[5].attributes[1], V::Boolean(false));

    let fixed = topology::make_valid(&input).unwrap();
    let fixed_report = topology::validity(&fixed);
    for (i, f) in fixed_report.features.iter().enumerate() {
        assert_eq!(f.attributes[1], V::Boolean(true), "feature {i} remained invalid: {:?}", f.attributes[2]);
    }

    // Valid CurvePolygon keeps its arcs unchanged.
    assert_eq!(fixed.features[0].geometry.as_ref(), Some(&valid_cp));
    // Invalid CurvePolygon repairs to the same MultiPolygon as its stroked copy.
    let stroked_fixed = topology::make_valid(&layer(vec![Some(bowtie_cp.to_linear())])).unwrap();
    assert_eq!(fixed.features[1].geometry, stroked_fixed.features[0].geometry);
    assert!(matches!(fixed.features[1].geometry, Some(Geometry::MultiPolygon(_))));
    let area = total(&layer(vec![fixed.features[1].geometry.clone()]));
    assert!((area - 63.75).abs() < 0.1, "expected ~63.75 (GDAL 3.13.3: 63.7501), got {area}");
    // Invalid MultiSurface repairs identically to the single bowtie CurvePolygon.
    assert_eq!(fixed.features[2].geometry, stroked_fixed.features[0].geometry);
    // Degenerate CircularString repairs to an empty LineString.
    assert_eq!(fixed.features[3].geometry, Some(Geometry::LineString(vec![])));
    // Collapsed CurvePolygon repairs to an empty MultiPolygon.
    assert_eq!(fixed.features[4].geometry, Some(Geometry::MultiPolygon(vec![])));
    // Mixed GeometryCollection keeps the valid curved member and repairs the invalid one.
    let Some(Geometry::GeometryCollection(parts)) = &fixed.features[5].geometry else {
        panic!("expected GeometryCollection, got {:?}", fixed.features[5].geometry);
    };
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0], valid_cp);
    assert_eq!(Some(&parts[1]), stroked_fixed.features[0].geometry.as_ref());
}

#[test]
fn make_valid_repairs_curves_with_a_degenerate_member() {
    let multicurve = Geometry::from_wkt("MULTICURVE (CIRCULARSTRING (1 1, 1 1, 1 1), LINESTRING (0 0, 1 1))").unwrap();
    let compound = Geometry::from_wkt("COMPOUNDCURVE (CIRCULARSTRING (1 1, 1 1, 1 1))").unwrap();
    let input = layer(vec![Some(multicurve), Some(compound)]);
    let fixed = topology::make_valid(&input).unwrap();
    for (i, f) in topology::validity(&fixed).features.iter().enumerate() {
        assert_eq!(f.attributes[1], V::Boolean(true), "feature {i} remained invalid: {:?}", f.attributes[2]);
    }
}
