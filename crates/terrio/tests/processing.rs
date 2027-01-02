//! Geometry operations, exact raster footprints and multi-raster point sampling.

use terrio::ops::footprint::{FootprintOptions, footprint};
use terrio::ops::geometry::{centroids, singleparts, vertices};
use terrio::ops::sample::{SampleInput, SampleOptions, sample, sample_with_options};
use terrio::vector::{Coord, Ring};
use terrio::{DataType, Feature, FieldDef, FieldType, FieldValue as V, Geometry as G, Layer, Raster, RasterConfig, RasterDataset};

#[cfg(feature = "remote")]
#[path = "common/serve.rs"]
mod serve;

fn layer(geometries: Vec<Option<G>>) -> Layer {
    let mut l = Layer::new("input");
    l.set_crs_epsg(Some(4326));
    l.schema.add_field(FieldDef::new("label", FieldType::Text));
    for (i, geometry) in geometries.into_iter().enumerate() {
        l.features.push(Feature { fid: 100 + i as u64, geometry, attributes: vec![V::Text(format!("feature {i}"))] });
    }
    l
}

fn ring(points: &[(f64, f64)]) -> Ring {
    Ring(points.iter().map(|&(x, y)| Coord::xy(x, y)).collect())
}

fn xy(g: &Option<G>) -> (f64, f64) {
    let Some(G::Point(c)) = g else { panic!("expected point: {g:?}") };
    (c.x, c.y)
}

fn raster(cols: usize, rows: usize, bands: usize, values: &[f64], nd: Option<f64>) -> RasterDataset {
    let cfg = RasterConfig { cols, rows, bands, data_type: DataType::F64, nodata: nd.unwrap_or(0.0), ..Default::default() };
    let mut ds = RasterDataset::new(Raster::from_data(cfg, values.to_vec()).unwrap(), nd.is_some());
    ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);
    ds
}

#[test]
fn centroids_weight_dimensions_and_subtract_holes_regardless_of_winding() {
    let square = ring(&[(0.0, 0.0), (6.0, 0.0), (6.0, 6.0), (0.0, 6.0), (0.0, 0.0)]);
    let hole = ring(&[(1.0, 1.0), (3.0, 1.0), (3.0, 3.0), (1.0, 3.0), (1.0, 1.0)]);
    let polygon = G::Polygon { exterior: square, interiors: vec![hole] };
    let line = G::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(4.0, 0.0), Coord::xy(4.0, 2.0)]);
    let l = layer(vec![
        Some(polygon.clone()),
        Some(line.clone()),
        Some(G::GeometryCollection(vec![G::point(900.0, 900.0), line, polygon])),
        Some(G::MultiPoint(vec![Coord::xy(0.0, 0.0), Coord::xy(10.0, 4.0)])),
        Some(G::LineString(vec![Coord::xy(3.0, 7.0), Coord::xy(3.0, 7.0)])),
        Some(G::LineString(vec![])),
        None,
    ]);
    let out = centroids(&l).unwrap();
    assert_eq!(xy(&out.features[0].geometry), (3.125, 3.125));
    let (x, y) = xy(&out.features[1].geometry);
    assert!((x - 8.0 / 3.0).abs() < 1e-12 && (y - 1.0 / 3.0).abs() < 1e-12);
    assert_eq!(xy(&out.features[2].geometry), (3.125, 3.125));
    assert_eq!(xy(&out.features[3].geometry), (5.0, 2.0));
    assert_eq!(xy(&out.features[4].geometry), (3.0, 7.0));
    assert!(out.features[5].geometry.is_none() && out.features[6].geometry.is_none());
    assert_eq!(out.crs_epsg(), Some(4326));
    for (a, b) in out.features.iter().zip(&l.features) {
        assert_eq!(a.fid, b.fid);
        assert_eq!(a.attributes, b.attributes);
    }
    let bad = layer(vec![Some(G::point(f64::NAN, 1.0))]);
    assert!(centroids(&bad).unwrap_err().to_string().contains("feature 100"));
}

#[test]
fn centroid_of_small_polygon_at_large_projected_coordinates() {
    let offset = 1e9;
    let l = layer(vec![Some(G::Polygon {
        exterior: ring(&[(offset, offset), (offset + 2.0, offset), (offset + 2.0, offset + 2.0), (offset, offset + 2.0)]),
        interiors: vec![],
    })]);
    assert_eq!(xy(&centroids(&l).unwrap().features[0].geometry), (offset + 1.0, offset + 1.0));
}

#[test]
fn splitting_and_vertices_preserve_dimensions_attributes_and_provenance() {
    let c = Coord { x: 1.0, y: 2.0, z: Some(3.0), m: Some(4.0) };
    let mut l = layer(vec![
        Some(G::GeometryCollection(vec![
            G::MultiPoint(vec![c.clone(), Coord::xy(5.0, 6.0)]),
            G::Polygon { exterior: ring(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)]), interiors: vec![] },
        ])),
        None,
    ]);
    l.features[0].fid = u64::MAX;
    l.schema.add_field(FieldDef::new("SOURCE_FID", FieldType::Text));
    l.features[0].attributes.push(V::Text("original".into()));
    let out = singleparts(&l);
    assert_eq!(out.features.iter().map(|f| f.fid).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    assert_eq!(out.features[0].attributes, l.features[0].attributes);
    assert_eq!(out.features[3].geometry, None);
    let nodes = vertices(&l);
    assert_eq!(nodes.len(), 6);
    assert_eq!(nodes.schema.fields()[2].name, "source_fid_2");
    let G::Point(first) = nodes.features[0].geometry.as_ref().unwrap() else { panic!() };
    assert_eq!((first.z, first.m), (Some(3.0), Some(4.0)));
    assert_eq!(&nodes.features[0].attributes[2..], &[V::Text(u64::MAX.to_string()), V::Integer(0), V::Null, V::Integer(0)]);
    assert_eq!(&nodes.features[5].attributes[3..], &[V::Integer(2), V::Integer(0), V::Integer(3)]);
    assert_eq!(nodes.crs_epsg(), Some(4326));
    l.schema.add_field(FieldDef::new("missing", FieldType::Text));
    let padded = vertices(&l);
    assert_eq!(padded.len(), 6);
    for (a, b) in padded.features.iter().zip(&nodes.features) {
        assert_eq!(a.geometry, b.geometry);
        assert_eq!(a.attributes[2], V::Null);
        assert_eq!(&a.attributes[..2], &b.attributes[..2]);
        assert_eq!(&a.attributes[3..], &b.attributes[2..]);
    }
}

fn sample_inputs(ds: &RasterDataset) -> [SampleInput<'_>; 1] {
    [SampleInput { field_name: "value".into(), raster: ds, band: 1 }]
}

#[test]
fn sampling_multiple_bands_nulls_boundaries_and_colliding_names() {
    let r = raster(2, 2, 2, &[0.0, -1.0, 3.0, f64::NAN, 10.0, 20.0, 30.0, 40.0], Some(-1.0));
    let mut l = layer(vec![
        Some(G::point(0.5, 1.5)),
        Some(G::point(1.5, 1.5)),
        Some(G::point(1.5, 0.5)),
        Some(G::point(-0.001, 1.5)),
        Some(G::point(2.0, 1.5)),
        Some(G::point(0.0, 2.0)),
        None,
    ]);
    l.crs = None;
    let input =
        [SampleInput { field_name: "label".into(), raster: &r, band: 1 }, SampleInput { field_name: "label".into(), raster: &r, band: 2 }];
    let out = sample(&l, &input).unwrap();
    assert_eq!(out.schema.fields()[1].name, "label_2");
    assert_eq!(out.schema.fields()[2].name, "label_3");
    assert_eq!(out.features[0].attributes[1..], [V::Float(0.0), V::Float(10.0)]);
    assert_eq!(out.features[1].attributes[1..], [V::Null, V::Float(20.0)]);
    assert_eq!(out.features[2].attributes[1..], [V::Null, V::Float(40.0)]);
    for &i in &[3, 4, 6] {
        assert_eq!(out.features[i].attributes[1..], [V::Null, V::Null]);
    }
    assert_eq!(out.features[5].attributes[1..], [V::Float(0.0), V::Float(10.0)]);
    assert_eq!(out.features[0].geometry, l.features[0].geometry);
    let mut r = r;
    r.has_nodata = false;
    assert_eq!(sample(&l, &sample_inputs(&r)).unwrap().features[1].attributes[1], V::Float(-1.0));
}

#[test]
fn sampling_reprojects_and_inverts_rotated_grids() {
    let mut r = raster(2, 2, 1, &[1.0, 2.0, 3.0, 4.0], None);
    r.raster.crs.epsg = Some(3857);
    r.set_geo_transform([0.0, 100000.0, 25000.0, 200000.0, 5000.0, -100000.0]);
    let t = terrio::crs::Transformer::new(&r.crs(), &terrio::crs::SpatialRef::from_epsg(4326).unwrap()).unwrap();
    let (x, y) = t.transform(162500.0, 157500.0).unwrap(); // centre of col 1, row 0
    let l = layer(vec![Some(G::point(x, y))]);
    let out = sample(&l, &sample_inputs(&r)).unwrap();
    assert_eq!(out.features[0].attributes[1], V::Float(2.0));
    assert_eq!(out.features[0].geometry, l.features[0].geometry);
    let mut missing = r.clone();
    missing.raster.crs = Default::default();
    assert!(sample(&l, &sample_inputs(&missing)).is_err());
    for band in [0, 2] {
        assert!(sample(&l, &[SampleInput { field_name: "value".into(), raster: &r, band }]).is_err());
    }
    let bad = layer(vec![Some(G::MultiPoint(vec![Coord::xy(x, y)]))]);
    assert!(sample(&bad, &sample_inputs(&r)).is_err());
    // Rasters without an invertible geotransform, or without pixels, are named as rasters.
    let mut flat = r.clone();
    flat.set_geo_transform([0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    let e = sample(&l, &sample_inputs(&flat)).unwrap_err();
    assert_eq!(e.to_string(), "the raster geotransform must be finite and invertible");
    let mut empty = r.clone();
    empty.raster.cols = 0;
    let e = sample(&l, &sample_inputs(&empty)).unwrap_err();
    assert_eq!(e.to_string(), "the raster must have pixels and at least one band");
}

#[test]
fn sampling_projection_failures_are_null_for_only_the_affected_raster() {
    let _ = terrio::warnings::take();
    let mut projected = raster(1, 1, 1, &[42.0], None);
    let ortho = terrio::crs::SpatialRef::parse("+proj=ortho +lat_0=0 +lon_0=0 +datum=WGS84 +units=m").unwrap();
    projected.raster.crs = ortho.to_crs_info();
    projected.set_geo_transform([-1.0, 2.0, 0.0, 1.0, 0.0, -2.0]);
    let mut geographic = raster(1, 1, 1, &[7.0], None);
    geographic.raster.crs.epsg = Some(4326);
    geographic.set_geo_transform([179.0, 2.0, 0.0, 1.0, 0.0, -2.0]);
    let l = layer(vec![Some(G::point(0.0, 0.0)), Some(G::point(180.0, 0.0)), Some(G::point(0.0, 0.0))]);
    let t = terrio::crs::Transformer::new(&terrio::crs::SpatialRef::from_epsg(4326).unwrap(), &ortho).unwrap();
    assert!(t.transform(180.0, 0.0).is_err(), "the far hemisphere is outside this projection");
    let inputs = [
        SampleInput { field_name: "projected".into(), raster: &projected, band: 1 },
        SampleInput { field_name: "geographic".into(), raster: &geographic, band: 1 },
    ];
    let out = sample(&l, &inputs).unwrap();
    let warnings = terrio::warnings::take();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("field 'projected'") && warnings[0].contains("1 point into"));
    assert_eq!(out.features[0].attributes[1..], [V::Float(42.0), V::Null]);
    assert_eq!(out.features[1].attributes[1..], [V::Null, V::Float(7.0)]);
    assert_eq!(out.features[2].attributes[1..], [V::Float(42.0), V::Null]);
    for (a, b) in out.features.iter().zip(&l.features) {
        assert_eq!(a.fid, b.fid);
        assert_eq!(a.geometry, b.geometry);
        assert_eq!(a.attributes[0], b.attributes[0]);
    }
    let all_failed = layer(vec![Some(G::point(180.0, 0.0)), Some(G::point(180.0, 0.0))]);
    let out = sample(&all_failed, &sample_inputs(&projected)).unwrap();
    assert!(out.features.iter().all(|f| f.attributes[1] == V::Null));
    let warnings = terrio::warnings::take();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("2 points into"));
    projected.raster.crs = Default::default();
    projected.raster.crs.epsg = Some(999_999);
    assert!(sample(&l, &sample_inputs(&projected)).is_err(), "CRS setup errors still fail the operation");
}

fn area(layer: &Layer) -> f64 {
    let ring_area = |r: &Ring| r.0.windows(2).map(|w| w[0].x * w[1].y - w[1].x * w[0].y).sum::<f64>().abs() / 2.0;
    layer
        .features
        .iter()
        .map(|f| match &f.geometry {
            Some(G::Polygon { exterior, interiors }) => ring_area(exterior) - interiors.iter().map(ring_area).sum::<f64>(),
            Some(G::MultiPolygon(ps)) => ps.iter().map(|(e, hs)| ring_area(e) - hs.iter().map(ring_area).sum::<f64>()).sum::<f64>(),
            _ => panic!(),
        })
        .sum()
}

#[test]
fn footprints_preserve_holes_and_band_union_intersection() {
    let r = raster(3, 3, 1, &[1.0, 1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0], Some(0.0));
    let out = footprint(&r, &Default::default()).unwrap();
    assert_eq!(area(&out), 8.0);
    let Some(G::MultiPolygon(ps)) = &out.features[0].geometry else { panic!() };
    assert_eq!(ps[0].1.len(), 1);
    let mut south_up = r.clone();
    south_up.set_geo_transform([100.0, 10.0, 2.0, 200.0, 1.0, 10.0]);
    let reflected = footprint(&south_up, &Default::default()).unwrap();
    assert_eq!(area(&reflected), 8.0 * 98.0);
    let Some(G::MultiPolygon(ps)) = &reflected.features[0].geometry else { panic!() };
    assert_eq!(ps[0].1.len(), 1);
    let r = raster(2, 2, 2, &[1.0, 0.0, 0.0, 1.0, 0.0, 2.0, 0.0, 2.0], Some(0.0));
    assert_eq!(area(&footprint(&r, &Default::default()).unwrap()), 3.0);
    assert_eq!(area(&footprint(&r, &FootprintOptions { intersection: true, ..Default::default() }).unwrap()), 1.0);
    assert_eq!(area(&footprint(&r, &FootprintOptions { bands: vec![1], ..Default::default() }).unwrap()), 2.0);
    let empty = raster(1, 1, 1, &[0.0], Some(0.0));
    assert!(footprint(&empty, &Default::default()).unwrap().features.is_empty());
}

#[test]
fn footprint_regions_touching_only_at_a_corner_are_separate_polygons() {
    // GDAL 3.12.2 returns this valid two-member MultiPolygon, with shared corner (1, 1).
    let r = raster(2, 2, 1, &[1.0, 0.0, 0.0, 1.0], Some(0.0));
    let out = footprint(&r, &Default::default()).unwrap();
    let Some(G::MultiPolygon(parts)) = &out.features[0].geometry else { panic!() };
    assert_eq!(parts.len(), 2);
    assert_eq!(area(&out), 2.0);
    for (exterior, holes) in parts {
        assert!(holes.is_empty());
        assert_eq!(exterior.0.len(), 5);
        assert!(exterior.0.iter().any(|c| (c.x, c.y) == (1.0, 1.0)));
    }
}

#[test]
fn footprints_use_exact_affine_edges_and_explicit_masks() {
    let mut r = raster(2, 2, 1, &[1.0, 1.0, 1.0, 1.0], None);
    r.set_geo_transform([100.0, 10.0, 2.0, 200.0, 1.0, 10.0]);
    r.raster.crs.epsg = Some(3857);
    let mut m = raster(2, 2, 1, &[0.0, 0.0, 0.0, 1.0], None);
    m.set_geo_transform(r.geo_transform());
    m.raster.crs = r.raster.crs.clone();
    let options = FootprintOptions { mask: Some(m), ..Default::default() };
    let out = footprint(&r, &options).unwrap();
    assert_eq!(area(&out), 98.0);
    assert_eq!(out.crs_epsg(), Some(3857));
    let bbox = out.features[0].geometry.as_ref().unwrap().bbox().unwrap();
    assert_eq!((bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y), (112.0, 211.0, 124.0, 222.0));
    let bad_mask = FootprintOptions { mask: Some(raster(2, 2, 1, &[1.0; 4], None)), ..Default::default() };
    assert!(footprint(&r, &bad_mask).is_err());
    assert!(footprint(&r, &FootprintOptions { bands: vec![0], ..Default::default() }).is_err());
    let mut tiny = raster(1, 1, 1, &[1.0], None);
    tiny.set_geo_transform([1e9, 1.0, 0.0, 1e9, 0.0, -1.0]);
    assert_eq!(footprint(&tiny, &Default::default()).unwrap().len(), 1);
}

#[test]
fn real_world_values_from_gdal() {
    // Expected values from GDAL 3.12.2 in the geo conda environment. The fixtures are fetched
    // by scripts/fetch_test_data.sh; the full independent comparison is in
    // scripts/compare_processing_with_gdal.py.
    let Some(dir) = std::env::var_os("TERRIO_TEST_DATA") else { return };
    let dir = std::path::PathBuf::from(dir);
    let l = terrio::open_vector(dir.join("countries.geojson").to_str().unwrap(), &Default::default()).unwrap().layers.remove(0);
    let centres = centroids(&l).unwrap();
    assert_eq!(centres.len(), 176);
    let (x, y) = xy(&centres.features[0].geometry);
    assert!((x - 66.08669022192834).abs() < 1e-10 && (y - 33.85639928169076).abs() < 1e-10);
    assert_eq!(singleparts(&l).len(), 280);
    assert_eq!(vertices(&l).len(), 9993);
    let dem = terrio::open_raster(dir.join("dem.tif").to_str().unwrap()).unwrap();
    let gt = dem.geo_transform();
    let mut sites = layer(vec![Some(G::point(gt[0] + 100.5 * gt[1], gt[3] + 100.5 * gt[5]))]);
    dem.crs().apply_to_layer(&mut sites);
    let sampled = sample(&sites, &sample_inputs(&dem)).unwrap();
    assert_eq!(sampled.features[0].attributes[1], V::Float(69.76741790771484));
}

#[test]
fn footprint_singleparts_keep_holes_attributes_and_empty_schema() {
    let mut r = raster(5, 3, 1, &[1., 1., 1., 0., 1., 1., 0., 1., 0., 0., 1., 1., 1., 0., 0.], Some(0.));
    r.raster.crs.epsg = Some(4326);
    let options = FootprintOptions {
        singlepart: true,
        attributes: vec![("location".into(), "scene.tif".into()), ("label".into(), "a=b".into())],
        ..Default::default()
    };
    let out = footprint(&r, &options).unwrap();
    assert_eq!(out.geom_type, Some(terrio::GeometryType::Polygon));
    assert_eq!(out.len(), 2);
    assert_eq!(area(&out), 9.);
    assert_eq!(out.crs_epsg(), Some(4326));
    let mut holes = 0;
    for (i, feature) in out.features.iter().enumerate() {
        assert_eq!(feature.fid, i as u64 + 1);
        assert_eq!(feature.attributes, vec![V::Text("scene.tif".into()), V::Text("a=b".into())]);
        let Some(G::Polygon { interiors, .. }) = &feature.geometry else { panic!() };
        holes += interiors.len();
    }
    assert_eq!(holes, 1);
    let empty = footprint(&raster(1, 1, 1, &[0.], Some(0.)), &options).unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.geom_type, out.geom_type);
    assert_eq!(empty.schema.len(), 2);
    assert_eq!(empty.schema.fields()[0].name, "location");
    assert_eq!(empty.schema.fields()[1].name, "label");
    for names in [vec![""], vec![" "], vec!["name "], vec![" name"], vec!["name", "NAME"]] {
        let options = FootprintOptions { attributes: names.into_iter().map(|n| (n.into(), "v".into())).collect(), ..Default::default() };
        assert!(footprint(&r, &options).is_err());
    }
}

#[test]
fn footprint_honors_per_band_and_exact_64bit_nodata() {
    // Band 1 declares nodata = 0.0; band 2 declares per-band nodata = -1.0 via VRT.
    let dir = tempfile::tempdir().unwrap();
    let b1_path = dir.path().join("b1.tif");
    let b2_path = dir.path().join("b2.tif");
    let b1 = raster(2, 2, 1, &[0.0, 1.0, 0.0, 0.0], Some(0.0));
    let b2 = raster(2, 2, 1, &[-1.0, -1.0, 5.0, -1.0], Some(-1.0));
    terrio::write_raster_dataset(&b1, b1_path.to_str().unwrap(), &Default::default()).unwrap();
    terrio::write_raster_dataset(&b2, b2_path.to_str().unwrap(), &Default::default()).unwrap();
    let vrt_xml = format!(
        "<VRTDataset rasterXSize=\"2\" rasterYSize=\"2\">\
         <GeoTransform>0, 1, 0, 2, 0, -1</GeoTransform>\
         <VRTRasterBand dataType=\"Float64\" band=\"1\">\
           <NoDataValue>0</NoDataValue>\
           <SimpleSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand></SimpleSource>\
         </VRTRasterBand>\
         <VRTRasterBand dataType=\"Float64\" band=\"2\">\
           <NoDataValue>-1</NoDataValue>\
           <SimpleSource><SourceFilename relativeToVRT=\"0\">{}</SourceFilename><SourceBand>1</SourceBand></SimpleSource>\
         </VRTRasterBand>\
         </VRTDataset>",
        b1_path.display(),
        b2_path.display()
    );
    let vrt_path = dir.path().join("two_band.vrt");
    std::fs::write(&vrt_path, vrt_xml).unwrap();
    let ds = terrio::open_raster(vrt_path.to_str().unwrap()).unwrap();
    assert_eq!(ds.band_nodata(1), Some(0.0));
    assert_eq!(ds.band_nodata(2), Some(-1.0));

    // Band 2 has only 1 valid pixel (value 5.0 at bottom-left); the three -1.0 pixels are nodata.
    let b2_only = footprint(&ds, &FootprintOptions { bands: vec![2], ..Default::default() }).unwrap();
    assert_eq!(area(&b2_only), 1.0);
    // Union of band 1 (top-right valid) and band 2 (bottom-left valid) covers 2 pixels, not 4.
    let union_all = footprint(&ds, &Default::default()).unwrap();
    assert_eq!(area(&union_all), 2.0);
    // Intersection of band 1 and band 2 is empty.
    let inter = footprint(&ds, &FootprintOptions { intersection: true, ..Default::default() }).unwrap();
    assert!(inter.is_empty());

    // `footprint_lazy` on the VRT gives the exact same results.
    let mut lazy_vrt = terrio::open_raster_lazy(vrt_path.to_str().unwrap()).unwrap();
    assert_eq!(
        area(&terrio::ops::footprint::footprint_lazy(&mut lazy_vrt, &FootprintOptions { bands: vec![2], ..Default::default() }).unwrap()),
        1.0
    );
    assert_eq!(area(&terrio::ops::footprint::footprint_lazy(&mut lazy_vrt, &Default::default()).unwrap()), 2.0);

    // Explicit mask whose first band declares nodata = 255.0 excludes both 0 and 255.
    let base = raster(3, 1, 1, &[10.0, 20.0, 30.0], None);
    let mask_ds = raster(3, 1, 1, &[0.0, 255.0, 1.0], Some(255.0));
    let masked = footprint(&base, &FootprintOptions { mask: Some(mask_ds.clone()), ..Default::default() }).unwrap();
    assert_eq!(area(&masked), 1.0);
    let base_path = dir.path().join("base.tif");
    let mask_path = dir.path().join("mask.tif");
    terrio::write_raster_dataset(&base, base_path.to_str().unwrap(), &Default::default()).unwrap();
    terrio::write_raster_dataset(&mask_ds, mask_path.to_str().unwrap(), &Default::default()).unwrap();
    let mut base_lazy = terrio::open_raster_lazy(base_path.to_str().unwrap()).unwrap();
    let mut mask_lazy = terrio::open_raster_lazy(mask_path.to_str().unwrap()).unwrap();
    let masked_lazy = terrio::ops::footprint::footprint_lazy_with_mask(&mut base_lazy, Some(&mut mask_lazy), &Default::default()).unwrap();
    assert_eq!(area(&masked_lazy), 1.0);
    // Passing both a lazy mask and FootprintOptions::mask is rejected.
    assert!(
        terrio::ops::footprint::footprint_lazy_with_mask(
            &mut base_lazy,
            Some(&mut mask_lazy),
            &FootprintOptions { mask: Some(mask_ds), ..Default::default() }
        )
        .is_err()
    );

    // Exact 64-bit integer nodata: (2^53 + 1) rounds to 2^53 in f64, so 2^53 must stay valid.
    let u64_nodata: u64 = (1 << 53) + 1;
    let u64_valid: u64 = 1 << 53;
    let mut tiff_bytes = std::io::Cursor::new(Vec::new());
    {
        use tiff::encoder::{TiffEncoder, colortype::Gray64};
        use tiff::tags::Tag;
        let mut enc = TiffEncoder::new(&mut tiff_bytes).unwrap();
        let mut img = enc.new_image::<Gray64>(2, 1).unwrap();
        img.encoder().write_tag(Tag::Unknown(42113), u64_nodata.to_string().as_str()).unwrap();
        img.write_data(&[u64_nodata, u64_valid]).unwrap();
    }
    let u64_tif = dir.path().join("u64_exact.tif");
    std::fs::write(&u64_tif, tiff_bytes.into_inner()).unwrap();
    let u64_ds = terrio::open_raster(u64_tif.to_str().unwrap()).unwrap();
    assert_eq!(u64_ds.band_integer_nodata(1), Some(i128::from(u64_nodata)));
    assert_eq!(area(&footprint(&u64_ds, &Default::default()).unwrap()), 1.0);
    let mut u64_lazy = terrio::open_raster_lazy(u64_tif.to_str().unwrap()).unwrap();
    assert_eq!(area(&terrio::ops::footprint::footprint_lazy(&mut u64_lazy, &Default::default()).unwrap()), 1.0);
}

#[cfg(feature = "remote")]
#[test]
fn footprint_lazy_fetches_only_selected_band_tiles_from_remote_band_interleaved_cog() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    let (cols, rows, bands) = (1024usize, 1024usize, 6usize);
    let n = cols * rows;
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut values = vec![0.0f64; n * bands];
    // Band 1 is valid only in the upper-left 512x512 quadrant; bands 2..=6 hold incompressible noise.
    for y in 0..rows {
        for x in 0..cols {
            let i = y * cols + x;
            values[i] = if x < 512 && y < 512 { 42.0 } else { 0.0 };
            for b in 1..bands {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                values[b * n + i] = ((seed % 250) + 1) as f64;
            }
        }
    }
    let cfg = RasterConfig { cols, rows, bands, data_type: DataType::U8, nodata: 0.0, ..Default::default() };
    let ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), true);
    let write_opts = terrio::RasterWriteOptions {
        driver: Some(terrio::formats::RasterDriver::Cog),
        tile_size: Some(256),
        compression: Some("DEFLATE".into()),
        creation_options: vec![("INTERLEAVE".into(), "BAND".into())],
        ..Default::default()
    };
    let bytes = terrio::memory::write_raster_bytes(&ds, "band_cog.tif", &write_opts).unwrap();
    let total_bytes = bytes.len() as u64;

    let served = Arc::new(AtomicU64::new(0));
    let served_bg = Arc::clone(&served);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/band_cog.tif", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=")
                    && let Some((a, b)) = v.trim().split_once('-')
                {
                    if let Ok(sfx) = b.parse::<usize>()
                        && a.is_empty()
                    {
                        range = Some((bytes.len().saturating_sub(sfx), bytes.len() - 1));
                    } else if let Ok(start) = a.parse::<usize>() {
                        let end = b.parse::<usize>().unwrap_or(bytes.len() - 1);
                        range = Some((start, end));
                    }
                }
            }
            let (a, b) = range.unwrap_or((0, bytes.len() - 1));
            let b = b.min(bytes.len() - 1);
            let chunk_len = b - a + 1;
            served_bg.fetch_add(chunk_len as u64, Ordering::Relaxed);
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {chunk_len}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            let _ = stream.write_all(&[head.into_bytes(), bytes[a..=b].to_vec()].concat());
        }
    });

    let opts = FootprintOptions { bands: vec![1, 1], ..Default::default() };
    let mut remote = terrio::open_raster_lazy(&url).unwrap();
    let got = terrio::ops::footprint::footprint_lazy(&mut remote, &opts).unwrap();
    let transferred = served.load(Ordering::Relaxed);
    assert!(
        transferred < total_bytes / 3,
        "footprint_lazy transferred {transferred} of {total_bytes} bytes (expected < 1/3 by skipping bands 2..=6 and overviews)"
    );
    let expected = footprint(&ds, &opts).unwrap();
    assert_eq!(area(&got), 512.0 * 512.0);
    assert_eq!(area(&got), area(&expected));
}

#[test]
fn sampling_output_crs_and_rounding_preserve_values_attributes_and_nulls() {
    let mut r = raster(3, 1, 1, &[1.125, -1.125, f64::MAX / 100.], None);
    r.raster.crs.epsg = Some(4326);
    let mut points = layer(vec![
        Some(G::Point(Coord { x: 0.5, y: 0.5, z: Some(7.), m: Some(8.) })),
        Some(G::point(1.5, 0.5)),
        Some(G::point(2.5, 0.5)),
        Some(G::point(10., 0.5)),
        None,
    ]);
    points.schema.add_field(FieldDef::new("source_float", FieldType::Float));
    for feature in &mut points.features {
        feature.attributes.push(V::Float(9.87654321));
    }
    let inputs = [SampleInput { field_name: "value".into(), raster: &r, band: 1 }];
    let options = SampleOptions { dst_srs: Some(terrio::crs::SpatialRef::from_epsg(3857).unwrap()), decimal_places: Some(2) };
    let out = sample_with_options(&points, &inputs, &options).unwrap();
    assert_eq!(out.crs_epsg(), Some(3857));
    for (i, expected) in [V::Float(1.13), V::Float(-1.13), V::Float(f64::MAX / 100.), V::Null, V::Null].iter().enumerate() {
        assert_eq!(&out.features[i].attributes[2], expected);
        assert_eq!(out.features[i].attributes[..2], points.features[i].attributes);
        assert_eq!(out.features[i].fid, points.features[i].fid);
    }
    let Some(G::Point(c)) = &out.features[0].geometry else { panic!() };
    assert!((c.x - 55_659.74539663678).abs() < 1e-6);
    assert!((c.y - 55_660.45186542152).abs() < 1e-6);
    assert_eq!((c.z, c.m), (Some(7.), Some(8.)));
    assert_eq!(sample(&points, &inputs).unwrap().features[0].attributes[2], V::Float(1.125));
    assert!(sample_with_options(&points, &inputs, &SampleOptions { decimal_places: Some(16), ..Default::default() }).is_err());
    points.set_crs_epsg(None);
    r.raster.crs = Default::default();
    let inputs = [SampleInput { field_name: "value".into(), raster: &r, band: 1 }];
    assert!(sample_with_options(&points, &inputs, &options).is_err());
}

#[test]
fn sampling_rounding_respects_precision_limits_and_zero_decimal_places() {
    let points = layer(vec![Some(G::point(0.5, 0.5))]);
    for (value, places, expected) in [(736_754.262_358_918, 15, 736_754.262_358_918), (1.5, 0, 2.), (-1.5, 0, -2.), (f64::MAX, 2, f64::MAX)]
    {
        let mut r = raster(1, 1, 1, &[value], None);
        r.raster.crs.epsg = Some(4326);
        let inputs = [SampleInput { field_name: "value".into(), raster: &r, band: 1 }];
        let options = SampleOptions { decimal_places: Some(places), ..Default::default() };
        let out = sample_with_options(&points, &inputs, &options).unwrap();
        assert_eq!(out.features[0].attributes[1], V::Float(expected));
    }
}

#[test]
fn sample_honors_exact_64bit_integer_nodata() {
    use terrio::ops::sample::{SampleBand, SampleRaster, SampleSource, sample_lazy};

    let dir = tempfile::tempdir().unwrap();
    let u64_nodata: u64 = (1 << 53) + 1;
    let u64_valid: u64 = 1 << 53;
    let mut tiff_bytes = std::io::Cursor::new(Vec::new());
    {
        use tiff::encoder::{TiffEncoder, colortype::Gray64};
        use tiff::tags::Tag;
        let mut enc = TiffEncoder::new(&mut tiff_bytes).unwrap();
        let mut img = enc.new_image::<Gray64>(2, 1).unwrap();
        img.encoder().write_tag(Tag::Unknown(42113), u64_nodata.to_string().as_str()).unwrap();
        img.write_data(&[u64_nodata, u64_valid]).unwrap();
    }
    let u64_tif = dir.path().join("u64_sample.tif");
    std::fs::write(&u64_tif, tiff_bytes.into_inner()).unwrap();
    std::fs::write(dir.path().join("u64_sample.tfw"), "1.0\n0.0\n0.0\n-1.0\n0.5\n0.5\n").unwrap();

    let u64_ds = terrio::open_raster(u64_tif.to_str().unwrap()).unwrap();
    assert_eq!(u64_ds.band_integer_nodata(1), Some(i128::from(u64_nodata)));

    let mut pts = layer(vec![Some(G::point(0.5, 0.5)), Some(G::point(1.5, 0.5))]);
    pts.set_crs_epsg(None);
    let out = sample(&pts, &[SampleInput { field_name: "val".into(), raster: &u64_ds, band: 1 }]).unwrap();
    assert_eq!(out.features[0].attributes[1], V::Null, "exact 2^53 + 1 nodata pixel must yield Null");
    assert_eq!(
        out.features[1].attributes[1],
        V::Float(u64_valid as f64),
        "distinct 2^53 neighbor rounding to the same f64 must remain valid"
    );

    let mut lazy_sources = [SampleSource {
        raster: SampleRaster::Path(u64_tif.to_str().unwrap().to_string()),
        bands: vec![SampleBand { field_name: "val".into(), band: 1 }],
    }];
    let lazy_out = sample_lazy(&pts, &mut lazy_sources).unwrap();
    assert_eq!(lazy_out.features[0].attributes[1], V::Null);
    assert_eq!(lazy_out.features[1].attributes[1], V::Float(u64_valid as f64));
}

#[test]
fn sample_lazy_preserves_native_band_nodata_on_mixed_type_vrts() {
    use terrio::ops::sample::{SampleBand, SampleRaster, SampleSource, sample_lazy};

    let vrt_path = format!("{}/tests/data/float_reads/mixed_types.vrt", env!("CARGO_MANIFEST_DIR"));
    let mut coords = Vec::with_capacity(25);
    for row in 0..4 {
        for col in 0..6 {
            coords.push(Some(G::point(col as f64 + 0.5, 4.0 - (row as f64 + 0.5))));
        }
    }
    coords.push(Some(G::point(-0.5, 0.5)));
    let mut pts = layer(coords);
    pts.set_crs_epsg(None);

    let sample_bands = |bands: &[(usize, &str)]| {
        let mut sources = [SampleSource {
            raster: SampleRaster::Path(vrt_path.clone()),
            bands: bands.iter().map(|(b, name)| SampleBand { field_name: (*name).into(), band: *b }).collect(),
        }];
        sample_lazy(&pts, &mut sources).unwrap()
    };

    let b1 = sample_bands(&[(1, "b1")]);
    let b2 = sample_bands(&[(2, "b2")]);
    let b3 = sample_bands(&[(3, "b3")]);
    assert_eq!(b1.features[0].attributes[1], V::Null);
    assert_eq!(b1.features[1].attributes[1], V::Float(4_294_967_294.0));
    assert_eq!(b1.features[2].attributes[1], V::Float(7.0));

    let b12 = sample_bands(&[(1, "b1"), (2, "b2")]);
    let b321 = sample_bands(&[(3, "b3"), (2, "b2"), (1, "b1"), (1, "b1_dup")]);
    for i in 0..pts.features.len() {
        assert_eq!(b12.features[i].attributes[1], b1.features[i].attributes[1], "point {i} band 1 in [1, 2]");
        assert_eq!(b12.features[i].attributes[2], b2.features[i].attributes[1], "point {i} band 2 in [1, 2]");
        assert_eq!(b321.features[i].attributes[1], b3.features[i].attributes[1], "point {i} band 3 in [3, 2, 1, 1]");
        assert_eq!(b321.features[i].attributes[2], b2.features[i].attributes[1], "point {i} band 2 in [3, 2, 1, 1]");
        assert_eq!(b321.features[i].attributes[3], b1.features[i].attributes[1], "point {i} band 1 in [3, 2, 1, 1]");
        assert_eq!(b321.features[i].attributes[4], b1.features[i].attributes[1], "point {i} dup band 1 in [3, 2, 1, 1]");
    }

    // Mixed Int64 (nodata -(2^53) - 1) + Float32 VRT: neighbors -(2^53) - 2 and -(2^53) + 2 must
    // match single-band reads rather than being nulled by float nodata tolerance.
    let dir = tempfile::tempdir().unwrap();
    let i64_nd: i64 = -(1_i64 << 53) - 1;
    let i64_lo: i64 = -(1_i64 << 53) - 2;
    let i64_hi: i64 = -(1_i64 << 53) + 2;
    let i64_cfg = RasterConfig { cols: 4, rows: 1, bands: 1, data_type: DataType::I64, ..Default::default() };
    let mut i64_ds = RasterDataset::new(
        Raster::from_data_native(i64_cfg, terrio::raster::RasterData::I64(vec![i64_nd, i64_lo, i64_hi, 42])).unwrap(),
        false,
    );
    i64_ds.set_geo_transform([0.0, 1.0, 0.0, 1.0, 0.0, -1.0]);
    i64_ds.set_integer_nodata(Some(i128::from(i64_nd)));
    let i64_path = dir.path().join("i64.tif");
    terrio::write_raster_dataset(&i64_ds, i64_path.to_str().unwrap(), &Default::default()).unwrap();

    let f32_cfg = RasterConfig { cols: 4, rows: 1, bands: 1, data_type: DataType::F32, nodata: -1.0, ..Default::default() };
    let mut f32_ds =
        RasterDataset::new(Raster::from_data_native(f32_cfg, terrio::raster::RasterData::F32(vec![1.25, -1.0, 3.5, 7.0])).unwrap(), true);
    f32_ds.set_geo_transform([0.0, 1.0, 0.0, 1.0, 0.0, -1.0]);
    let f32_path = dir.path().join("f32.tif");
    terrio::write_raster_dataset(&f32_ds, f32_path.to_str().unwrap(), &Default::default()).unwrap();

    let mixed_i64_vrt = dir.path().join("mixed_i64_f32.vrt");
    std::fs::write(
        &mixed_i64_vrt,
        format!(
            "<VRTDataset rasterXSize=\"4\" rasterYSize=\"1\">\
               <GeoTransform>0, 1, 0, 1, 0, -1</GeoTransform>\
               <VRTRasterBand dataType=\"Int64\" band=\"1\">\
                 <NoDataValue>{i64_nd}</NoDataValue>\
                 <SimpleSource><SourceFilename relativeToVRT=\"1\">i64.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource>\
               </VRTRasterBand>\
               <VRTRasterBand dataType=\"Float32\" band=\"2\">\
                 <NoDataValue>-1</NoDataValue>\
                 <SimpleSource><SourceFilename relativeToVRT=\"1\">f32.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource>\
               </VRTRasterBand>\
             </VRTDataset>"
        ),
    )
    .unwrap();

    let mut pts4 = layer((0..4).map(|c| Some(G::point(c as f64 + 0.5, 0.5))).collect());
    pts4.set_crs_epsg(None);
    let vrt_i64_str = mixed_i64_vrt.to_str().unwrap().to_string();
    let i64_only = sample_lazy(
        &pts4,
        &mut [SampleSource {
            raster: SampleRaster::Path(vrt_i64_str.clone()),
            bands: vec![SampleBand { field_name: "i".into(), band: 1 }],
        }],
    )
    .unwrap();
    let f32_only = sample_lazy(
        &pts4,
        &mut [SampleSource {
            raster: SampleRaster::Path(vrt_i64_str.clone()),
            bands: vec![SampleBand { field_name: "f".into(), band: 2 }],
        }],
    )
    .unwrap();
    assert_eq!(i64_only.features[0].attributes[1], V::Null);
    assert_eq!(i64_only.features[1].attributes[1], V::Float(i64_lo as f64));
    assert_eq!(i64_only.features[2].attributes[1], V::Float(i64_hi as f64));
    assert_eq!(i64_only.features[3].attributes[1], V::Float(42.0));

    let combined = sample_lazy(
        &pts4,
        &mut [SampleSource {
            raster: SampleRaster::Path(vrt_i64_str),
            bands: vec![SampleBand { field_name: "i".into(), band: 1 }, SampleBand { field_name: "f".into(), band: 2 }],
        }],
    )
    .unwrap();
    for i in 0..4 {
        assert_eq!(combined.features[i].attributes[1], i64_only.features[i].attributes[1], "Int64 point {i}");
        assert_eq!(combined.features[i].attributes[2], f32_only.features[i].attributes[1], "Float32 point {i}");
    }

    // Also cover `!reads_by_window()` mixed-type VRTs (a nested VRT reference forces non-windowed
    // fallback while still reading each band DataType group natively).
    let outer_vrt = dir.path().join("outer_mixed.vrt");
    std::fs::write(
        &outer_vrt,
        "<VRTDataset rasterXSize=\"4\" rasterYSize=\"1\">\
           <GeoTransform>0, 1, 0, 1, 0, -1</GeoTransform>\
           <VRTRasterBand dataType=\"Int64\" band=\"1\">\
             <NoDataValue>-9007199254740993</NoDataValue>\
             <SimpleSource><SourceFilename relativeToVRT=\"1\">mixed_i64_f32.vrt</SourceFilename><SourceBand>1</SourceBand></SimpleSource>\
           </VRTRasterBand>\
           <VRTRasterBand dataType=\"Float32\" band=\"2\">\
             <NoDataValue>-1</NoDataValue>\
             <SimpleSource><SourceFilename relativeToVRT=\"1\">mixed_i64_f32.vrt</SourceFilename><SourceBand>2</SourceBand></SimpleSource>\
           </VRTRasterBand>\
         </VRTDataset>",
    )
    .unwrap();
    let outer_lazy = terrio::open_raster_lazy(outer_vrt.to_str().unwrap()).unwrap();
    assert!(!outer_lazy.reads_by_window(), "nested VRT must exercise !reads_by_window() path");
    let outer_combined = sample_lazy(
        &pts4,
        &mut [SampleSource {
            raster: SampleRaster::Open(outer_lazy),
            bands: vec![SampleBand { field_name: "i".into(), band: 1 }, SampleBand { field_name: "f".into(), band: 2 }],
        }],
    )
    .unwrap();
    for i in 0..4 {
        assert_eq!(outer_combined.features[i].attributes[1], i64_only.features[i].attributes[1], "nested VRT Int64 point {i}");
        assert_eq!(outer_combined.features[i].attributes[2], f32_only.features[i].attributes[1], "nested VRT Float32 point {i}");
    }
}

#[cfg(feature = "remote")]
#[test]
fn sample_lazy_fetches_only_touched_tiles_from_remote_cog() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use terrio::ops::sample::{SampleBand, SampleRaster, SampleSource, sample_lazy_with_options};

    // 1024 x 1024 6-band Float32 COG (128 x 128 tiles = 64 base tiles + overviews).
    let (cols, rows, bands) = (1024usize, 1024usize, 6usize);
    let plane = cols * rows;
    let mut data = vec![0.0f32; plane * bands];
    for b in 0..bands {
        for r in 0..rows {
            for c in 0..cols {
                // 64-bit wrapping hash avoids 32-bit usize overflow and keeps DEFLATE tiles non-trivial.
                let hash = ((b as u64 + 1).wrapping_mul(73_856_093))
                    ^ ((r as u64).wrapping_mul(19_349_663))
                    ^ ((c as u64).wrapping_mul(83_492_791));
                data[b * plane + r * cols + c] = (hash % 10_000) as f32 * 0.25 + (b as f32) * 1_000.0;
            }
        }
    }
    let cfg = RasterConfig {
        cols,
        rows,
        bands,
        data_type: DataType::F32,
        nodata: -9999.0,
        x_min: 0.0,
        y_min: 0.0,
        cell_size: 1.0,
        ..Default::default()
    };
    let mut ds = RasterDataset::new(Raster::from_data_native(cfg, terrio::raster::RasterData::F32(data)).unwrap(), true);
    ds.raster.crs.epsg = Some(4326);

    let write_opts = terrio::RasterWriteOptions {
        driver: Some(terrio::formats::RasterDriver::Cog),
        compression: Some("DEFLATE".into()),
        creation_options: vec![("BLOCKSIZE".into(), "128".into()), ("OVERVIEWS".into(), "AUTO".into())],
        ..Default::default()
    };
    let bytes = terrio::memory::write_raster_bytes(&ds, "era5_like_cog.tif", &write_opts).unwrap();
    let total_bytes = bytes.len() as u64;

    let served = Arc::new(AtomicU64::new(0));
    let served_bg = Arc::clone(&served);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/era5_like_cog.tif", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=")
                    && let Some((a, b)) = v.trim().split_once('-')
                {
                    if let Ok(sfx) = b.parse::<usize>()
                        && a.is_empty()
                    {
                        range = Some((bytes.len().saturating_sub(sfx), bytes.len() - 1));
                    } else if let Ok(start) = a.parse::<usize>() {
                        let end = b.parse::<usize>().unwrap_or(bytes.len() - 1);
                        range = Some((start, end));
                    }
                }
            }
            let (a, b) = range.unwrap_or((0, bytes.len() - 1));
            let b = b.min(bytes.len() - 1);
            let chunk_len = b - a + 1;
            served_bg.fetch_add(chunk_len as u64, Ordering::Relaxed);
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {chunk_len}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            let _ = stream.write_all(&[head.into_bytes(), bytes[a..=b].to_vec()].concat());
        }
    });

    // 4 points touching only 2 of the 64 base tiles (plus 1 out-of-bounds point), requesting bands [5, 2, 5].
    let pts =
        layer(vec![Some(G::point(12.5, 1020.5)), Some(G::point(40.5, 1000.5)), Some(G::point(950.5, 50.5)), Some(G::point(-50.0, -50.0))]);
    let eager_inputs = [
        SampleInput { field_name: "cog_b5".into(), raster: &ds, band: 5 },
        SampleInput { field_name: "cog_b2".into(), raster: &ds, band: 2 },
        SampleInput { field_name: "cog_b5_dup".into(), raster: &ds, band: 5 },
    ];
    let opts = SampleOptions { decimal_places: Some(2), ..Default::default() };
    let expected = sample_with_options(&pts, &eager_inputs, &opts).unwrap();

    let mut sources = [SampleSource {
        raster: SampleRaster::Open(terrio::open_raster_lazy(&url).unwrap()),
        bands: vec![
            SampleBand { field_name: "cog_b5".into(), band: 5 },
            SampleBand { field_name: "cog_b2".into(), band: 2 },
            SampleBand { field_name: "cog_b5_dup".into(), band: 5 },
        ],
    }];
    let got = sample_lazy_with_options(&pts, &mut sources, &opts).unwrap();
    let transferred = served.load(Ordering::Relaxed);
    assert!(
        transferred < total_bytes / 10,
        "sample_lazy transferred {transferred} of {total_bytes} bytes (expected < 10% for 2 of 64 tiles)"
    );
    let got_fields: Vec<_> = got.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect();
    let expected_fields: Vec<_> = expected.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect();
    assert_eq!(got_fields, expected_fields);
    for (a, b) in got.features.iter().zip(&expected.features) {
        assert_eq!(a.fid, b.fid);
        assert_eq!(a.geometry, b.geometry);
        assert_eq!(a.attributes, b.attributes);
    }
}

#[cfg(feature = "remote")]
#[test]
fn sample_lazy_coalesces_adjacent_cells_and_prefetches_remote_ranges() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use terrio::ops::sample::{SampleBand, SampleRaster, SampleSource, sample_lazy};

    let (cols, rows) = (2048usize, 2048usize);
    let mut data = vec![0.0f32; cols * rows];
    for r in 0..rows {
        for c in 0..cols {
            let h = ((r as u64).wrapping_mul(19_349_663)) ^ ((c as u64).wrapping_mul(83_492_791));
            data[r * cols + c] = if h.is_multiple_of(17) { -9999.0 } else { (h % 100_000) as f32 * 0.125 };
        }
    }
    let cfg = RasterConfig {
        cols,
        rows,
        bands: 1,
        data_type: DataType::F32,
        nodata: -9999.0,
        x_min: 0.0,
        y_min: 0.0,
        cell_size: 1.0,
        ..Default::default()
    };
    let mut ds = RasterDataset::new(Raster::from_data_native(cfg, terrio::raster::RasterData::F32(data)).unwrap(), true);
    ds.raster.crs.epsg = Some(4326);

    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut geoms = Vec::with_capacity(400);
    for _ in 0..400 {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let x = ((state >> 32) as usize % cols) as f64 + 0.5;
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let y = ((state >> 32) as usize % rows) as f64 + 0.5;
        geoms.push(Some(G::point(x, y)));
    }
    let pts = layer(geoms);
    let expected = sample(&pts, &[SampleInput { field_name: "v".into(), raster: &ds, band: 1 }]).unwrap();

    let serve_bytes = |bytes: Vec<u8>| -> (String, Arc<AtomicU64>) {
        let requests = Arc::new(AtomicU64::new(0));
        let req_bg = Arc::clone(&requests);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/raster.tif", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut range = None;
                let mut saw_request = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    saw_request = true;
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=")
                        && let Some((a, b)) = v.trim().split_once('-')
                    {
                        if let Ok(sfx) = b.parse::<usize>()
                            && a.is_empty()
                        {
                            range = Some((bytes.len().saturating_sub(sfx), bytes.len() - 1));
                        } else if let Ok(start) = a.parse::<usize>() {
                            let end = b.parse::<usize>().unwrap_or(bytes.len() - 1);
                            range = Some((start, end));
                        }
                    }
                }
                if !saw_request {
                    continue;
                }
                req_bg.fetch_add(1, Ordering::Relaxed);
                let (a, b) = range.unwrap_or((0, bytes.len() - 1));
                let b = b.min(bytes.len() - 1);
                let chunk_len = b - a + 1;
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {chunk_len}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(&[head.into_bytes(), bytes[a..=b].to_vec()].concat());
            }
        });
        (url, requests)
    };

    // 1) Striped GeoTIFF (256 strips of 8 rows): 400 scattered points touch >180 strips.
    let striped_opts = terrio::RasterWriteOptions {
        driver: Some(terrio::formats::RasterDriver::GTiff),
        compression: Some("DEFLATE".into()),
        creation_options: vec![("BLOCKYSIZE".into(), "8".into())],
        ..Default::default()
    };
    let (striped_url, striped_reqs) = serve_bytes(terrio::memory::write_raster_bytes(&ds, "striped.tif", &striped_opts).unwrap());
    let mut striped_src = [SampleSource {
        raster: SampleRaster::Open(terrio::open_raster_lazy(&striped_url).unwrap()),
        bands: vec![SampleBand { field_name: "v".into(), band: 1 }],
    }];
    let got_striped = sample_lazy(&pts, &mut striped_src).unwrap();
    let n_striped = striped_reqs.load(Ordering::Relaxed);
    assert!(n_striped <= 16, "striped remote GeoTIFF made {n_striped} HTTP requests for 400 scattered points (expected <= 16)");
    for (a, b) in got_striped.features.iter().zip(&expected.features) {
        assert_eq!(a.attributes, b.attributes);
    }

    // 2) Tiled COG (64 base tiles of 256x256): 400 scattered points touch almost all 64 tiles.
    let cog_opts = terrio::RasterWriteOptions {
        driver: Some(terrio::formats::RasterDriver::Cog),
        compression: Some("DEFLATE".into()),
        creation_options: vec![("BLOCKSIZE".into(), "256".into()), ("OVERVIEWS".into(), "NONE".into())],
        ..Default::default()
    };
    let (cog_url, cog_reqs) = serve_bytes(terrio::memory::write_raster_bytes(&ds, "tiled.tif", &cog_opts).unwrap());
    let mut cog_src = [SampleSource {
        raster: SampleRaster::Open(terrio::open_raster_lazy(&cog_url).unwrap()),
        bands: vec![SampleBand { field_name: "v".into(), band: 1 }],
    }];
    let got_cog = sample_lazy(&pts, &mut cog_src).unwrap();
    let n_cog = cog_reqs.load(Ordering::Relaxed);
    assert!(n_cog <= 16, "tiled remote COG made {n_cog} HTTP requests for 400 scattered points (expected <= 16)");
    for (a, b) in got_cog.features.iter().zip(&expected.features) {
        assert_eq!(a.attributes, b.attributes);
    }
}

#[cfg(feature = "remote")]
#[test]
fn sampling_a_vrt_opens_only_the_sources_under_its_points() {
    use std::sync::atomic::Ordering;
    use terrio::ops::sample::{SampleBand, SampleRaster, SampleSource, sample_lazy};

    // Four 64 x 64 sources side by side, each on a server of its own that counts its requests.
    let (side, count) = (64usize, 4usize);
    let dir = tempfile::tempdir().unwrap();
    let mut sources = String::new();
    let mut requests = Vec::new();
    for i in 0..count {
        let root = dir.path().join(i.to_string());
        std::fs::create_dir(&root).unwrap();
        let tile = raster(side, side, 1, &vec![(i + 1) as f64; side * side], None);
        terrio::write_raster_dataset(&tile, root.join("tile.tif").to_str().unwrap(), &Default::default()).unwrap();
        let (url, counter, _) = serve::serve(root);
        requests.push(counter);
        sources += &format!(
            r#"<SimpleSource><SourceFilename relativeToVRT="0">{url}/tile.tif</SourceFilename><SourceBand>1</SourceBand>
<SrcRect xOff="0" yOff="0" xSize="{side}" ySize="{side}"/><DstRect xOff="{}" yOff="0" xSize="{side}" ySize="{side}"/></SimpleSource>"#,
            i * side
        );
    }
    let vrt = dir.path().join("mosaic.vrt");
    let xml = format!(
        r#"<VRTDataset rasterXSize="{}" rasterYSize="{side}"><SRS>EPSG:4326</SRS><GeoTransform>0, 1, 0, {side}, 0, -1</GeoTransform>
<VRTRasterBand dataType="Float64" band="1">{sources}</VRTRasterBand></VRTDataset>"#,
        side * count
    );
    std::fs::write(&vrt, xml).unwrap();

    // One point, in the third source.
    let pts = layer(vec![Some(G::point(2.5 * side as f64, 0.5))]);
    let mut input = [SampleSource {
        raster: SampleRaster::Open(terrio::open_raster_lazy(vrt.to_str().unwrap()).unwrap()),
        bands: vec![SampleBand { field_name: "v".into(), band: 1 }],
    }];
    let got = sample_lazy(&pts, &mut input).unwrap();
    assert_eq!(got.features[0].attributes[1], V::Float(3.0));
    let served: Vec<u64> = requests.iter().map(|r| r.load(Ordering::Relaxed)).collect();
    assert!(served[2] > 0, "the source under the point is read: {served:?}");
    assert_eq!((served[0], served[1], served[3]), (0, 0, 0), "only the source under the point is opened: {served:?}");
}
