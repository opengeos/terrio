use super::*;
use crate::ops::vector_filter::VectorTranslateOptions;
use crate::vector::{Coord, FieldDef, FieldType, FieldValue, Geometry};

#[test]
fn failed_shapefile_conversion_removes_only_normalized_components() {
    for name in ["roads.v2.geojson", "roads.v2.SHP", "roads.v2"] {
        let directory = tempfile::tempdir().unwrap();
        let requested = directory.path().join(name);
        let geometry = shapefile::output_path(requested.to_str().unwrap());
        let unrelated = directory.path().join("roads.shp");
        std::fs::write(&unrelated, b"neighbor").unwrap();
        if requested != geometry {
            std::fs::write(&requested, b"unrelated source").unwrap();
        }
        for path in std::iter::once(geometry.clone()).chain(["shx", "dbf", "prj", "cpg"].map(|ext| geometry.with_extension(ext))) {
            std::fs::write(path, b"partial output").unwrap();
        }
        let result = remove_on_error(requested.to_str().unwrap(), VectorDriver::Shapefile, Err(Error::InvalidData("write failed".into())));
        assert!(result.is_err());
        assert!(!geometry.exists());
        for ext in ["shx", "dbf", "prj", "cpg"] {
            assert!(!geometry.with_extension(ext).exists());
        }
        assert_eq!(std::fs::read(unrelated).unwrap(), b"neighbor");
        if requested != geometry {
            assert_eq!(std::fs::read(requested).unwrap(), b"unrelated source");
        }
    }
}

#[cfg(unix)]
#[test]
fn failed_stream_conversion_does_not_unlink_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("stdout.geojson");
    std::os::unix::fs::symlink("/dev/null", &link).unwrap();
    let result = remove_on_error(link.to_str().unwrap(), VectorDriver::GeoJSON, Err(Error::InvalidData("broken pipe".into())));
    assert!(result.is_err());
    assert!(std::fs::symlink_metadata(&link).is_ok(), "symlink must not be unlinked on write failure");
}

#[test]
fn abandoned_flatgeobuf_stream_keeps_the_previous_destination() {
    // `convert` drops the writer without finishing it when reading or writing fails.
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("out.fgb");
    std::fs::write(&dst, b"previous file").unwrap();
    let layer = sample(10);
    let mut w = FeatureWriter::create(dst.to_str().unwrap(), &layer, None, &Default::default()).unwrap();
    for c in layer.features.chunks(4) {
        let mut chunk = schema_of(&layer);
        chunk.features = c.to_vec();
        w.write(&chunk).unwrap();
    }
    drop(w);
    assert_eq!(std::fs::read(&dst).unwrap(), b"previous file");
    let names: Vec<_> = dir.path().read_dir().unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["out.fgb"]);
}

#[test]
fn range_source_stops_decoding_batches_at_its_limit() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountedSource {
        batches: VecDeque<Vec<Feature>>,
        calls: Arc<AtomicUsize>,
    }

    impl FeatureSource for CountedSource {
        fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.batches.pop_front())
        }
    }

    for (skip, limit, expected_calls, expected_rows) in [(0, 0, 0, 0), (1, 2, 3, 2), (3, 1, 4, 1)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let rows = sample(10).features.into_iter().map(|feature| vec![feature]).collect();
        let inner = CountedSource { batches: rows, calls: calls.clone() };
        let mut source = RangedSource {
            inner: Box::new(inner),
            initial_skip: skip,
            initial_remaining: Some(limit),
            skip,
            remaining: Some(limit),
            #[cfg(feature = "parquet")]
            stored: None,
        };
        let mut actual = Vec::new();
        while let Some(batch) = source.next_batch().unwrap() {
            actual.extend(batch);
        }
        assert_eq!(actual.len(), expected_rows);
        assert_eq!(calls.load(Ordering::Relaxed), expected_calls);
        assert!(source.next_batch().unwrap().is_none());
        assert_eq!(calls.load(Ordering::Relaxed), expected_calls);
    }
}

/// A layer with every field type, null values and geometries, empty geometries, Z and
/// integers beyond 32 bits.
fn sample(n: usize) -> Layer {
    let mut l = Layer::new("sample").with_epsg(4326);
    l.add_field(FieldDef::new("name", FieldType::Text));
    l.add_field(FieldDef::new("i", FieldType::Integer));
    l.add_field(FieldDef::new("x", FieldType::Float));
    l.add_field(FieldDef::new("d", FieldType::Date));
    for k in 0..n {
        let x = -100.0 + k as f64 * 0.37;
        let g = match k % 4 {
            0 => Some(Geometry::point(x, 40.0 + (k % 7) as f64)),
            1 => Some(Geometry::point(x, -10.5)),
            2 => None,
            _ => Some(Geometry::point(x + 0.25, 12.0)),
        };
        let i = if k == 7 { FieldValue::Integer(5_000_000_000) } else { FieldValue::Integer(k as i64 * 3 - 20) };
        let name = if k % 5 == 0 { FieldValue::Null } else { FieldValue::Text(format!("feature {k} é \"q\", x")) };
        l.push(Feature {
            fid: k as u64,
            geometry: g,
            attributes: vec![name, i, FieldValue::Float(k as f64 / 3.0), FieldValue::Date(format!("2024-01-{:02}", k % 28 + 1))],
        });
    }
    l
}

fn polygons(n: usize) -> Layer {
    let mut l = Layer::new("polys").with_epsg(32633);
    l.add_field(FieldDef::new("v", FieldType::Integer));
    for k in 0..n {
        let x = 500000.0 + 10.0 * k as f64;
        let ring = vec![Coord::xyz(x, 0.0, 1.0), Coord::xyz(x + 5.0, 0.0, 2.0), Coord::xyz(x + 5.0, 5.0, 3.0), Coord::xyz(x, 5.0, 4.0)];
        l.push(Feature {
            fid: k as u64 + 1,
            geometry: Some(Geometry::polygon(ring, vec![])),
            attributes: vec![FieldValue::Integer(k as i64)],
        });
    }
    l
}

fn same_features(a: &Layer, b: &Layer) {
    same_content(a, b);
    assert_eq!(a.name, b.name);
}

/// The same fields, CRS and features (layers read from files of different names).
fn same_content(a: &Layer, b: &Layer) {
    assert_eq!(
        a.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect::<Vec<_>>(),
        b.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect::<Vec<_>>()
    );
    assert_eq!(a.crs_epsg(), b.crs_epsg());
    assert_eq!(a.geom_type, b.geom_type);
    assert_eq!(a.features.len(), b.features.len());
    for (x, y) in a.features.iter().zip(&b.features) {
        assert_eq!(x.fid, y.fid);
        assert_eq!(x.attributes, y.attributes);
        assert_eq!(x.geometry, y.geometry);
    }
}

const FORMATS: &[(&str, VectorDriver)] = &[
    ("geojson", VectorDriver::GeoJSON),
    ("geojsonl", VectorDriver::GeoJSONSeq),
    ("csv", VectorDriver::CSV),
    ("shp", VectorDriver::Shapefile),
    ("fgb", VectorDriver::FlatGeobuf),
    ("parquet", VectorDriver::Parquet),
    ("gpkg", VectorDriver::GPKG),
];

#[test]
fn streamed_reads_match_whole_reads() {
    let dir = tempfile::tempdir().unwrap();
    for layer in [sample(53), polygons(41)] {
        for (ext, _) in FORMATS {
            let path = dir.path().join(format!("{}.{ext}", layer.name)).to_string_lossy().into_owned();
            crate::write_vector(std::slice::from_ref(&layer), &path, &Default::default()).unwrap();
            let whole = crate::open_vector(&path, &Default::default()).unwrap().layers.remove(0);
            let mut readers = open_layers(&path, &Default::default(), 4).unwrap();
            assert_eq!(readers.len(), 1, "{ext}");
            let mut streamed = schema_of(readers[0].layer());
            while let Some(c) = readers[0].read_chunk(7).unwrap() {
                assert!(c.features.len() <= 7);
                streamed.features.extend(c.features);
            }
            same_features(&whole, &streamed);
            // Feature by feature.
            let r = open_layers(&path, &Default::default(), 5).unwrap().remove(0);
            let fids: Vec<u64> = r.map(|f| f.unwrap().fid).collect();
            assert_eq!(fids, whole.features.iter().map(|f| f.fid).collect::<Vec<_>>(), "{ext}");
        }
    }
}

#[test]
fn spatial_filters_apply_to_streams() {
    let dir = tempfile::tempdir().unwrap();
    let layer = sample(200);
    for ext in ["gpkg", "parquet", "shp"] {
        let path = dir.path().join(format!("s.{ext}")).to_string_lossy().into_owned();
        crate::write_vector(std::slice::from_ref(&layer), &path, &Default::default()).unwrap();
        let options = VectorOpenOptions { spatial_filter: Some((-90.0, 0.0, -50.0, 50.0)), ..Default::default() };
        let whole = crate::open_vector(&path, &options).unwrap().layers.remove(0);
        let streamed = open_layers(&path, &options, 9).unwrap().remove(0).read_all().unwrap();
        assert!(!whole.features.is_empty() && whole.features.len() < 150, "{ext}: {}", whole.features.len());
        same_features(&whole, &streamed);
    }
}

#[test]
fn streamed_writes_match_whole_writes() {
    let dir = tempfile::tempdir().unwrap();
    for layer in [sample(53), polygons(41)] {
        for (ext, driver) in FORMATS {
            if !can_write_stream(*driver) {
                continue;
            }
            let whole = dir.path().join(format!("whole_{}.{ext}", layer.name)).to_string_lossy().into_owned();
            let streamed = dir.path().join(format!("stream_{}.{ext}", layer.name)).to_string_lossy().into_owned();
            crate::write_vector(std::slice::from_ref(&layer), &whole, &Default::default()).unwrap();
            let profile = needs_profile(*driver, &layer).then(|| LayerProfile::of(&layer));
            let mut w = FeatureWriter::create(&streamed, &layer, profile.as_ref(), &Default::default()).unwrap();
            for c in layer.features.chunks(6) {
                let mut chunk = schema_of(&layer);
                chunk.features = c.to_vec();
                w.write(&chunk).unwrap();
            }
            w.finish().unwrap();
            // GeoParquet row groups and GeoPackage pages are laid out differently when streamed.
            if matches!(driver, VectorDriver::Parquet | VectorDriver::GPKG) {
                let a = crate::open_vector(&whole, &Default::default()).unwrap().layers.remove(0);
                let b = crate::open_vector(&streamed, &Default::default()).unwrap().layers.remove(0);
                same_content(&a, &b);
                continue;
            }
            let exts: &[&str] = if *driver == VectorDriver::Shapefile { &["shp", "shx", "dbf", "prj", "cpg"] } else { &[ext] };
            for e in exts {
                let a = std::fs::read(std::path::Path::new(&whole).with_extension(e)).unwrap();
                let b = std::fs::read(std::path::Path::new(&streamed).with_extension(e)).unwrap();
                assert!(a == b, "{} .{e} differs", layer.name);
            }
        }
        assert!(!dir.path().read_dir().unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("terrio-features")));
    }
}

/// The `geo` metadata of a GeoParquet file.
fn parquet_geo(path: &str) -> serde_json::Value {
    use parquet::file::reader::FileReader;
    let reader = parquet::file::reader::SerializedFileReader::new(File::open(path).unwrap()).unwrap();
    let kv = reader.metadata().file_metadata().key_value_metadata().unwrap();
    let geo = kv.iter().find(|k| k.key == "geo").and_then(|k| k.value.as_deref()).unwrap();
    serde_json::from_str(geo).unwrap()
}

/// Layers without integer or date fields stream to GeoParquet without a profile, their geometry
/// types and extent gathered as they are written.
#[test]
fn geoparquet_streams_text_fields_without_a_profile() {
    let dir = tempfile::tempdir().unwrap();
    let mut layer = Layer::new("t").with_epsg(4326);
    layer.add_field(FieldDef::new("name", FieldType::Text));
    for k in 0..40 {
        let x = k as f64 - 10.0;
        let geometry = match k % 5 {
            0 => None,
            1 => Some(Geometry::point(x, 2.0)),
            2 => Some(Geometry::multi_point(vec![Coord::xy(x, -3.0), Coord::xy(x + 1.0, 4.5)])),
            3 if k > 20 => Some(Geometry::point_z(x, 1.0, 9.0)),
            _ => Some(Geometry::point(x, 0.0)),
        };
        layer.push(Feature { fid: k, geometry, attributes: vec![FieldValue::Text(format!("f{k}"))] });
    }
    assert!(!needs_profile(VectorDriver::Parquet, &layer));
    assert!(needs_profile(VectorDriver::Parquet, &sample(1)));
    let whole = dir.path().join("whole.parquet").to_string_lossy().into_owned();
    let streamed = dir.path().join("stream.parquet").to_string_lossy().into_owned();
    crate::write_vector(std::slice::from_ref(&layer), &whole, &Default::default()).unwrap();
    let mut w = FeatureWriter::create(&streamed, &layer, None, &Default::default()).unwrap();
    for c in layer.features.chunks(6) {
        let mut chunk = schema_of(&layer);
        chunk.features = c.to_vec();
        w.write(&chunk).unwrap();
    }
    w.finish().unwrap();
    let geo = parquet_geo(&streamed);
    assert_eq!(geo, parquet_geo(&whole));
    let col = &geo["columns"]["geometry"];
    assert_eq!(col["geometry_types"], serde_json::json!(["Point", "MultiPoint", "Point Z"]));
    assert_eq!(col["bbox"], serde_json::json!([-9.0, -3.0, 29.0, 4.5]));
    let a = crate::open_vector(&whole, &Default::default()).unwrap().layers.remove(0);
    let b = crate::open_vector(&streamed, &Default::default()).unwrap().layers.remove(0);
    same_content(&a, &b);
}

#[test]
fn converts_as_streams_like_whole_conversions() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.gpkg").to_string_lossy().into_owned();
    crate::write_vector(&[sample(300)], &src, &Default::default()).unwrap();
    let translate = VectorTranslateOptions {
        where_clause: Some("i > 10".into()),
        limit: Some(150),
        select: Some(vec!["i".into(), "name".into()]),
        dst_srs: Some(crate::crs::SpatialRef::from_epsg(3857).unwrap()),
        ..Default::default()
    };
    for ext in ["shp", "fgb", "geojsonl", "csv", "parquet", "geojson", "gpkg"] {
        let streamed = dir.path().join(format!("s.{ext}")).to_string_lossy().into_owned();
        let whole = dir.path().join(format!("w.{ext}")).to_string_lossy().into_owned();
        let options = ConvertOptions { translate: translate.clone(), chunk_size: 16, ..Default::default() };
        assert!(can_convert_stream(&src, &streamed, &options), "{ext}");
        convert(&src, &streamed, &options).unwrap();
        let layers =
            crate::ops::vector_filter::translate(&crate::open_vector(&src, &Default::default()).unwrap().layers, &translate).unwrap();
        crate::write_vector(&layers, &whole, &Default::default()).unwrap();
        let a = crate::open_vector(&whole, &Default::default()).unwrap().layers.remove(0);
        let b = crate::open_vector(&streamed, &Default::default()).unwrap().layers.remove(0);
        assert_eq!(a.features.len(), 150, "{ext}");
        same_content(&a, &b);
    }
}

/// An overwrite of a file of one layer writes what a new file would hold, a chunk at a time, whatever
/// is there: the same layer, another one, a damaged file or nothing. A failure leaves the file as it was.
#[test]
fn overwrites_of_files_of_one_layer_stream_as_new_files() {
    use crate::ops::vector_filter::{WriteMode, write_vector_with_mode};
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let src = path("src.gpkg");
    crate::write_vector(&[sample(300)], &src, &Default::default()).unwrap();
    let overwrite = ConvertOptions { chunk_size: 16, mode: WriteMode::Overwrite, ..Default::default() };
    let create = ConvertOptions { mode: WriteMode::Create, ..overwrite.clone() };
    for ext in ["parquet", "fgb", "geojson", "geojsonl", "csv"] {
        // The layer of some formats is named after the file.
        std::fs::create_dir(path(ext)).unwrap();
        let (new, out) = (path(&format!("{ext}/out.{ext}")), path(&format!("out.{ext}")));
        convert(&src, &new, &create).unwrap();
        let expected = std::fs::read(&new).unwrap();
        let mut other = sample(3);
        other.name = "other".into();
        for existing in ["same", "other", "damaged", "none"] {
            let before = |path: &str| match existing {
                "same" => crate::write_vector(&[sample(5)], path, &Default::default()).unwrap(),
                "other" => crate::write_vector(&[other.clone()], path, &Default::default()).unwrap(),
                "damaged" => std::fs::write(path, "not a file of this format").unwrap(),
                _ => std::fs::remove_file(path).unwrap(),
            };
            before(&out);
            assert!(can_convert_stream(&src, &out, &overwrite), "{ext}");
            convert(&src, &out, &overwrite).unwrap();
            assert!(std::fs::read(&out).unwrap() == expected, "{ext} over {existing}");
            // Layers in memory too.
            before(&out);
            write_vector_with_mode(&[sample(7)], &out, &Default::default(), WriteMode::Overwrite).unwrap();
            assert_eq!(crate::open_vector(&out, &Default::default()).unwrap().layers[0].features.len(), 7, "{ext} over {existing}");
        }
        let before = std::fs::read(&out).unwrap();
        let held = crate::update_lock::UpdateLock::beside(&out).unwrap();
        assert!(convert(&src, &out, &overwrite).unwrap_err().to_string().contains("is being updated by another"), "{ext}");
        drop(held);
        let bad = path("bad.geojsonl");
        std::fs::write(&bad, [r#"{"type":"Feature","geometry":null,"properties":{"a":1}}"#, "{"].join("\n")).unwrap();
        convert(&bad, &out, &overwrite).unwrap_err();
        assert!(std::fs::read(&out).unwrap() == before, "{ext}");
        assert!(!can_convert_stream(&src, &out, &ConvertOptions { mode: WriteMode::Append, ..create.clone() }), "{ext}");
    }
    // A file with another name (a hard link) keeps it, and a link is judged by the file it points to.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for ext in ["parquet", "fgb", "geojson", "geojsonl", "csv"] {
            let (out, link) = (path(&format!("out.{ext}")), path(&format!("link.{ext}")));
            std::fs::hard_link(&out, &link).unwrap();
            crate::write_vector(&[sample(5)], &out, &Default::default()).unwrap();
            assert_eq!(std::fs::metadata(&out).unwrap().nlink(), 2, "{ext}");
            convert(&src, &out, &overwrite).unwrap();
            assert_eq!(std::fs::metadata(&out).unwrap().nlink(), 2, "{ext}");
            assert_eq!(crate::open_vector(&link, &Default::default()).unwrap().layers[0].features.len(), 300, "{ext}");
        }
        let model = r#"{"type":"CityJSON","version":"2.0","CityObjects":{},"vertices":[]}"#;
        std::fs::write(path("model.city.json"), model).unwrap();
        std::os::unix::fs::symlink("model.city.json", path("model.geojson")).unwrap();
        assert!(convert(&src, &path("model.geojson"), &overwrite).unwrap_err().to_string().contains("CityJSON"));
        write_vector_with_mode(&[sample(7)], &path("model.geojson"), &Default::default(), WriteMode::Overwrite).unwrap_err();
        assert_eq!(std::fs::read_to_string(path("model.city.json")).unwrap(), model);
    }
    // What a GeoPackage or a `.json` file holds is looked at first.
    for name in ["out.gpkg", "out.json", "out.pmtiles"] {
        assert!(!can_convert_stream(&src, &path(name), &overwrite), "{name}");
    }
    let out = path("two.gpkg");
    let mut other = sample(3);
    other.name = "other".into();
    crate::write_vector(&[sample(5), other], &out, &Default::default()).unwrap();
    convert(&src, &out, &overwrite).unwrap();
    let layers = crate::open_vector(&out, &Default::default()).unwrap().layers;
    let mut sizes: Vec<_> = layers.iter().map(|l| (l.name.as_str(), l.features.len())).collect();
    sizes.sort();
    assert_eq!(sizes, [("other", 3), (sample(1).name.as_str(), 300)]);
}

/// A conversion of GeoParquet with `-select` reads only the selected columns, and writes what a
/// whole conversion writes: fields in the selection's order (into a GeoParquet output too, whose
/// writer profiles the values), and `-where` on a field left out still filters.
#[test]
fn geoparquet_selections_convert_like_whole_conversions() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.parquet").to_string_lossy().into_owned();
    crate::write_vector(&[sample(300)], &src, &Default::default()).unwrap();
    let selections = [
        VectorTranslateOptions { select: Some(vec!["d".into(), "I".into()]), ..Default::default() },
        VectorTranslateOptions { select: Some(vec!["d".into()]), where_clause: Some("i > 100".into()), ..Default::default() },
    ];
    for translate in selections {
        for ext in ["parquet", "geojson"] {
            let streamed = dir.path().join(format!("s.{ext}")).to_string_lossy().into_owned();
            let whole = dir.path().join(format!("w.{ext}")).to_string_lossy().into_owned();
            let options = ConvertOptions { translate: translate.clone(), chunk_size: 16, ..Default::default() };
            convert(&src, &streamed, &options).unwrap();
            let layers =
                crate::ops::vector_filter::translate(&crate::open_vector(&src, &Default::default()).unwrap().layers, &translate).unwrap();
            crate::write_vector(&layers, &whole, &Default::default()).unwrap();
            let a = crate::open_vector(&whole, &Default::default()).unwrap().layers.remove(0);
            let b = crate::open_vector(&streamed, &Default::default()).unwrap().layers.remove(0);
            let names = |l: &Layer| l.schema.fields().iter().map(|f| f.name.clone()).collect::<Vec<_>>();
            assert_eq!(names(&b), names(&a), "{ext} {:?}", translate.select);
            assert!(!a.features.is_empty() && a.features.len() <= 300, "{ext}");
            same_content(&a, &b);
        }
    }
}

/// Shapefiles read as streams (a batch of records read, then decoded in parallel) are those read
/// whole: past a batch, and with fewer shapes than records or fewer records than shapes.
#[test]
fn shapefiles_streamed_match_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str, ext: &str| dir.path().join(format!("{name}.{ext}"));
    crate::write_vector(&[sample(9000)], &path("all", "shp").to_string_lossy(), &Default::default()).unwrap();
    // The same files with the .shp, then the .dbf, cut short: points are 28-byte records and null
    // shapes 12, and the first 8500 features hold 6375 points and 2125 null shapes.
    let dbf = std::fs::read(path("all", "dbf")).unwrap();
    let (header_len, record_len) = (u16::from_le_bytes([dbf[8], dbf[9]]) as usize, u16::from_le_bytes([dbf[10], dbf[11]]) as usize);
    for (name, shp_len, dbf_len) in [
        ("all", None, None),
        ("few_shapes", Some(100 + 28 * 6375 + 12 * 2125), None),
        ("few_records", None, Some(header_len + record_len * 8600)),
    ] {
        for ext in ["shp", "shx", "dbf", "prj", "cpg"] {
            let mut bytes = std::fs::read(path("all", ext)).unwrap();
            match ext {
                "shp" => bytes.truncate(shp_len.unwrap_or(bytes.len())),
                "dbf" => bytes.truncate(dbf_len.unwrap_or(bytes.len())),
                _ => {}
            }
            std::fs::write(path(name, ext), bytes).unwrap();
        }
        let p = path(name, "shp").to_string_lossy().into_owned();
        let whole = crate::open_vector(&p, &Default::default()).unwrap().layers.remove(0);
        let streamed = open_layers(&p, &Default::default(), DEFAULT_CHUNK).unwrap().remove(0).read_all().unwrap();
        assert_eq!(streamed.features.len(), 9000, "{name}");
        same_features(&whole, &streamed);
    }
}

/// Reading GeoJSON, whole or as a stream, gives the same layer whatever the caller's thread limit,
/// with more or fewer features than threads: the field of the last feature is found too.
#[test]
fn geojson_reads_the_same_under_any_thread_limit() {
    let dir = tempfile::tempdir().unwrap();
    for n in [1, 2, 3, 10, 100] {
        let features: Vec<String> = (0..n)
            .map(|i| {
                let last = if i + 1 == n { r#","last":true"# } else { "" };
                format!(r#"{{"type":"Feature","properties":{{"id":{i}{last}}},"geometry":{{"type":"Point","coordinates":[{i},{i}]}}}}"#)
            })
            .collect();
        for (ext, text) in [
            ("geojson", format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, features.join(","))),
            ("geojsonl", features.join("\n")),
        ] {
            let src = dir.path().join(format!("p{n}.{ext}")).to_str().unwrap().to_string();
            std::fs::write(&src, text).unwrap();
            let read = || {
                let csv = format!("{src}.csv");
                convert(&src, &csv, &Default::default()).unwrap();
                let whole = crate::open_vector(&src, &Default::default()).unwrap().layers.remove(0);
                (format!("{:?} {:?} {:?}", whole.schema.fields(), whole.geom_type, whole.features), std::fs::read_to_string(&csv).unwrap())
            };
            let want = read();
            assert!(want.1.lines().next().unwrap().contains("last"), "{}", want.1);
            assert_eq!(want.1.lines().count(), n + 1);
            for limit in 1..=4 {
                assert_eq!(crate::with_thread_limit(limit, read), want, "{n} features, {limit} threads, {ext}");
            }
        }
    }
}

#[test]
fn reads_geojson_members_after_the_features() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("late.geojson");
    std::fs::write(
        &path,
        r#"{"features":[{"type":"Feature","id":"a","properties":{"k":1},"geometry":{"type":"Point","coordinates":[500000,1]}},
        {"type":"Feature","id":7,"properties":{"k":2.5,"s":"x"},"geometry":null}],"type":"FeatureCollection","name":"late",
        "crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::32633"}}}"#,
    )
    .unwrap();
    let path = path.to_string_lossy().into_owned();
    let whole = crate::open_vector(&path, &Default::default()).unwrap().layers.remove(0);
    let streamed = open_layers(&path, &Default::default(), 1).unwrap().remove(0).read_all().unwrap();
    same_features(&whole, &streamed);
    assert_eq!(streamed.crs_epsg(), Some(32633));
    assert_eq!(streamed.name, "late");
}

#[test]
fn arrow_streams_match_whole_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.fgb").to_string_lossy().into_owned();
    crate::write_vector(&[sample(77)], &path, &Default::default()).unwrap();
    let whole = crate::open_vector(&path, &Default::default()).unwrap().layers.remove(0);
    for encoding in [crate::arrow::GeometryEncoding::Wkb, crate::arrow::GeometryEncoding::GeoArrow] {
        let options = crate::arrow::ArrowWriteOptions { geometry_encoding: encoding, batch_size: 10, ..Default::default() };
        let table = crate::arrow::layer_to_arrow(&whole, &options).unwrap();
        let stream = ArrowStream::open(&path, None, &Default::default(), &options).unwrap();
        assert_eq!(stream.schema(), table.schema);
        let batches: Vec<_> = stream.map(|b| b.unwrap()).collect();
        assert_eq!(batches.len(), 8);
        assert_eq!(batches, table.batches);
    }
}

#[test]
fn converts_a_file_onto_itself_whole() {
    let dir = tempfile::tempdir().unwrap();
    let layer = sample(40);
    for ext in ["geojson", "shp", "fgb"] {
        let path = dir.path().join(format!("same.{ext}")).to_string_lossy().into_owned();
        crate::write_vector(std::slice::from_ref(&layer), &path, &Default::default()).unwrap();
        let options = ConvertOptions::default();
        assert!(!can_convert_stream(&path, &path, &options), "{ext}");
        let other = dir.path().join(format!("other.{ext}")).to_string_lossy().into_owned();
        assert!(can_convert_stream(&path, &other, &options), "{ext}");
        #[cfg(unix)]
        {
            let link = dir.path().join(format!("link.{ext}"));
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(!can_convert_stream(&path, &link.to_string_lossy(), &options), "{ext}");
        }
        convert(&path, &path, &options).unwrap();
        let read = crate::open_vector(&path, &Default::default()).unwrap().layers.remove(0);
        assert_eq!(read.features.len(), 40, "{ext}");
    }
}

#[test]
fn failed_conversions_leave_no_output() {
    let dir = tempfile::tempdir().unwrap();
    // A FlatGeobuf whose last feature is cut short: reading fails after features were written.
    let src = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    crate::write_vector(&[sample(40)], &src, &Default::default()).unwrap();
    let bytes = std::fs::read(&src).unwrap();
    std::fs::write(&src, &bytes[..bytes.len() - 10]).unwrap();
    // Shapefiles profile the layer first, so they fail before the output is created.
    for ext in ["geojson", "geojsonl", "shp", "parquet"] {
        let dst = dir.path().join(format!("out.{ext}"));
        let options = ConvertOptions { chunk_size: 1, ..Default::default() };
        assert!(can_convert_stream(&src, &dst.to_string_lossy(), &options));
        assert!(convert(&src, &dst.to_string_lossy(), &options).is_err(), "{ext}");
        assert!(!dst.exists() && !dst.with_extension("dbf").exists(), "{ext}");
    }
}

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// A FlatGeobuf whose last feature is cut short, so that reading fails after features were written.
fn cut_flatgeobuf(dir: &std::path::Path, layer: &Layer) -> String {
    let src = dir.join("cut.fgb").to_string_lossy().into_owned();
    crate::write_vector(std::slice::from_ref(layer), &src, &Default::default()).unwrap();
    let bytes = std::fs::read(&src).unwrap();
    std::fs::write(&src, &bytes[..bytes.len() - 10]).unwrap();
    src
}

/// A layer of text and float fields, which GeoParquet writes without profiling it first.
fn plain(n: usize) -> Layer {
    let mut l = Layer::new("plain").with_epsg(4326);
    l.add_field(FieldDef::new("name", FieldType::Text));
    l.add_field(FieldDef::new("x", FieldType::Float));
    for k in 0..n {
        l.push(Feature {
            fid: k as u64,
            geometry: Some(Geometry::point(k as f64, 1.0)),
            attributes: vec![FieldValue::Text(format!("feature {k}")), FieldValue::Float(k as f64 / 3.0)],
        });
    }
    l
}

/// A conversion that fails after it started writing leaves the output that was already there as it
/// was, and no temporary file; without an output there before, it leaves nothing.
#[test]
fn a_failed_conversion_keeps_the_output_that_was_there() {
    let dir = tempfile::tempdir().unwrap();
    let src = cut_flatgeobuf(dir.path(), &plain(400));
    let good = dir.path().join("good.fgb").to_string_lossy().into_owned();
    crate::write_vector(&[plain(3)], &good, &Default::default()).unwrap();
    for ext in ["geojson", "geojsonl", "gpkg", "csv", "tsv", "parquet", "shp", "fgb"] {
        let dst = dir.path().join(format!("out.{ext}"));
        let dst = dst.to_string_lossy().into_owned();
        let options = ConvertOptions { chunk_size: 8, ..Default::default() };
        assert!(can_convert_stream(&src, &dst, &options), "{ext}");
        convert(&good, &dst, &options).unwrap();
        let (kept, before) = (std::fs::read(&dst).unwrap(), names(dir.path()));
        assert!(convert(&src, &dst, &options).is_err(), "{ext}");
        assert_eq!(std::fs::read(&dst).unwrap(), kept, "{ext}");
        assert_eq!(names(dir.path()), before, "{ext}");
        std::fs::remove_file(&dst).unwrap();
        let before = names(dir.path());
        assert!(convert(&src, &dst, &options).is_err(), "{ext}");
        assert_eq!(names(dir.path()), before, "{ext}");
    }
}

/// A conversion over an output that was there writes the file a new output gets (its layer or
/// table name, the separator of a `.tsv`, the driver the extension names), keeps the permissions
/// of the old file and leaves no temporary file.
#[test]
fn a_conversion_over_an_existing_output_writes_the_file_a_new_output_gets() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.fgb").to_string_lossy().into_owned();
    crate::write_vector(&[sample(40)], &src, &Default::default()).unwrap();
    let old = dir.path().join("old.fgb").to_string_lossy().into_owned();
    crate::write_vector(&[plain(3)], &old, &Default::default()).unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let cases: [(&str, VectorWriteOptions); 8] = [
        ("geojson", Default::default()),
        ("geojsonl", Default::default()),
        ("gpkg", Default::default()),
        // A key column named as an integer field: the layer is collected, then written whole.
        ("gpkg", VectorWriteOptions { fid_column: Some("i".into()), ..Default::default() }),
        ("csv", Default::default()),
        ("tsv", Default::default()),
        ("parquet", Default::default()),
        (
            "parquet",
            VectorWriteOptions {
                parquet: crate::drivers::vector::parquet_options::ParquetOptions { sort_by_bbox: true, ..Default::default() },
                ..Default::default()
            },
        ),
    ];
    for (k, (ext, write)) in cases.into_iter().enumerate() {
        let options = ConvertOptions { chunk_size: 8, write, ..Default::default() };
        // A long name, which the temporary name shortens.
        let name = format!("out{k}_{}.{ext}", "n".repeat(200));
        let expected = fresh.path().join(&name).to_string_lossy().into_owned();
        convert(&src, &expected, &options).unwrap();
        let dst = dir.path().join(&name);
        let dst_text = dst.to_string_lossy().into_owned();
        convert(&old, &dst_text, &ConvertOptions { write: options.write.clone(), ..Default::default() }).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let before = names(dir.path());
        convert(&src, &dst_text, &options).unwrap();
        let (written, expected_bytes) = (std::fs::read(&dst).unwrap(), std::fs::read(&expected).unwrap());
        if ext == "gpkg" {
            // The bytes of a GeoPackage hold the time it was written (second by second).
            assert_eq!(written.len(), expected_bytes.len(), "{name}");
            let layers = |p: &str| crate::open_vector(p, &Default::default()).unwrap().layers;
            let (a, b) = (layers(&dst_text), layers(&expected));
            assert_eq!(a.iter().map(|l| &l.name).collect::<Vec<_>>(), b.iter().map(|l| &l.name).collect::<Vec<_>>(), "{name}");
            for (x, y) in a.iter().zip(&b) {
                same_features(x, y);
            }
        } else {
            assert_eq!(written, expected_bytes, "{name}");
        }
        assert_eq!(names(dir.path()), before, "{name}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o640, "{name}");
        }
    }
}

#[test]
fn corrupt_geopackages_are_errors_not_panics() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.gpkg").to_string_lossy().into_owned();
    crate::write_vector(&[sample(300)], &path, &Default::default()).unwrap();
    let good = std::fs::read(&path).unwrap();
    let read = |bytes: &[u8]| {
        std::fs::write(&path, bytes).unwrap();
        open_layers(&path, &Default::default(), 50).and_then(|mut r| match r.pop() {
            Some(r) => r.read_all().map(|_| ()),
            None => Ok(()),
        })
    };
    // Invalid page sizes; reserved space leaving too few usable bytes.
    for (offset, value) in [(16usize, 0u8), (17, 7)] {
        let mut b = good.clone();
        b[offset] = value;
        assert!(read(&b).is_err(), "header byte {offset}");
    }
    let mut b = good.clone();
    b[16..18].copy_from_slice(&512u16.to_be_bytes());
    b[20] = 100;
    assert!(read(&b).is_err());
    // Huge cell counts, then a huge payload size in the first cell, on every page.
    for page in 0..good.len() / 4096 {
        let h = if page == 0 { 100 } else { 0 };
        let mut b = good.clone();
        b[page * 4096 + h + 3..page * 4096 + h + 5].copy_from_slice(&[0xff, 0xff]);
        let _ = read(&b);
        let mut b = good.clone();
        let ptr = page * 4096 + h + if b[page * 4096 + h] == 0x05 { 12 } else { 8 };
        let cell = page * 4096 + u16::from_be_bytes([b[ptr], b[ptr + 1]]) as usize;
        if b[page * 4096 + h] == 0x0d && cell + 9 <= b.len() {
            b[cell..cell + 9].copy_from_slice(&[0xff; 9]);
            let _ = read(&b);
        }
    }
}

#[test]
fn converts_several_layers_to_a_geopackage_like_whole_conversions() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("two.gpkg").to_string_lossy().into_owned();
    crate::write_vector(&[sample(120), polygons(77)], &src, &Default::default()).unwrap();
    let options = ConvertOptions { chunk_size: 9, ..Default::default() };
    let streamed = dir.path().join("s.gpkg").to_string_lossy().into_owned();
    let whole = dir.path().join("w.gpkg").to_string_lossy().into_owned();
    assert!(can_convert_stream(&src, &streamed, &options));
    convert(&src, &streamed, &options).unwrap();
    crate::write_vector(&crate::open_vector(&src, &Default::default()).unwrap().layers, &whole, &Default::default()).unwrap();
    let a = crate::open_vector(&whole, &Default::default()).unwrap().layers;
    let b = crate::open_vector(&streamed, &Default::default()).unwrap().layers;
    assert_eq!(a.len(), 2);
    assert_eq!(b.len(), a.len());
    for (x, y) in a.iter().zip(&b) {
        same_features(x, y);
    }
}

/// XTF layers declare no geometry type or CRS: which of them are spatial tables is known only at the
/// end of the stream, and the GeoPackage is the one a whole conversion writes.
#[test]
fn converts_xtf_to_a_geopackage_like_whole_conversions() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let point = "<G><COORD><C1>1</C1><C2>2</C2></COORD></G>";
    let objects = [
        // One class with geometry in some objects, one with none.
        format!(r#"<M.T.A TID="1"><N>a</N>{point}</M.T.A><M.T.A TID="2"><N>b</N></M.T.A><M.T.B TID="3"><R REF="1"/></M.T.B>"#),
        // No class with geometry.
        r#"<M.T.B TID="3"><R REF="1"/></M.T.B><M.T.C TID="4"/>"#.to_string(),
    ];
    for (i, body) in objects.iter().enumerate() {
        let src = path(&format!("{i}.xtf"));
        std::fs::write(
            &src,
            format!(r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T>{body}</M.T></DATASECTION></TRANSFER>"#),
        )
        .unwrap();
        use crate::ops::vector_filter::VectorTranslateOptions as Translate;
        let assign_srs = Some(crate::crs::SpatialRef::from_epsg(9377).unwrap());
        // The filters leave a class with only some of its features, or with no geometry.
        let variants = [
            (Translate::default(), None),
            (Translate { assign_srs, ..Default::default() }, None),
            (Translate { where_clause: Some("TID = '2'".into()), ..Default::default() }, None),
            (Translate { spatial_filter: Some((0.0, 0.0, 3.0, 3.0)), ..Default::default() }, None),
            (Translate::default(), Some(1)),
        ];
        for (j, (translate, max_features)) in variants.into_iter().enumerate() {
            let open = crate::VectorOpenOptions { max_features, ..Default::default() };
            let options = ConvertOptions { translate, open, chunk_size: 1, ..Default::default() };
            let (streamed, whole) = (path(&format!("s{i}{j}.gpkg")), path(&format!("w{i}{j}.gpkg")));
            assert!(can_convert_stream(&src, &streamed, &options));
            convert(&src, &streamed, &options).unwrap();
            super::convert_whole(&src, &whole, &options).unwrap();
            let tables = |p: &str| {
                let layers = crate::open_vector(p, &Default::default()).unwrap().layers;
                layers
                    .into_iter()
                    .map(|l| {
                        let fields: Vec<_> = l.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect();
                        let features: Vec<_> = l.features.iter().map(|f| (f.fid, f.geometry.clone(), f.attributes.clone())).collect();
                        (l.name.clone(), l.geom_type, l.crs_epsg(), fields, features)
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(tables(&streamed), tables(&whole));
        }
    }
}

#[test]
fn a_file_named_xtf_that_is_no_transfer_is_not_converted_as_a_stream() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sonar.xtf").to_string_lossy().into_owned();
    std::fs::write(&src, [0x7b, 0, 0, 0]).unwrap();
    let dst = dir.path().join("out.gpkg").to_string_lossy().into_owned();
    assert!(!can_convert_stream(&src, &dst, &Default::default()));
}

#[cfg(feature = "sqlite")]
#[test]
fn drop_geometry_rewrites_short_wide_and_multibyte_records_and_rejects_non_null_geometry() {
    use crate::drivers::vector::sqlite::{Value, record};

    // Short record (1-byte header varint) with multi-byte UTF-8 text and mixed column types.
    let short = vec![
        Value::Null,
        Value::Null,
        Value::Text("Bogotá — 🗺️".into()),
        Value::Int(42),
        Value::Real(3.5),
        Value::Blob(vec![0xde, 0xad, 0xbe, 0xef]),
        Value::Null,
    ];
    let mut rec = record(&short);
    super::drop_geometry(&mut rec).unwrap();
    let mut expected = short.clone();
    expected.remove(1);
    assert_eq!(rec, record(&expected));

    // Wide records straddling the 1-byte / 2-byte header-size varint boundary (127 -> 128),
    // including a long multi-byte text value whose own serial type is a multi-byte varint.
    for extra in [124usize, 125, 126, 127, 130] {
        let mut values = Vec::with_capacity(extra + 2);
        values.push(Value::Null);
        values.push(Value::Null);
        values.push(Value::Text("ñ".repeat(80)));
        for i in 1..extra {
            values.push(Value::Int(i as i64));
        }
        let mut rec = record(&values);
        super::drop_geometry(&mut rec).unwrap();
        values.remove(1);
        assert_eq!(rec, record(&values), "failed for {extra} attribute columns");
    }

    // Non-NULL geometry column must fail unconditionally (not only under debug_assert).
    let mut bad = record(&[Value::Null, Value::Blob(vec![1, 2, 3]), Value::Text("a".into())]);
    assert!(matches!(super::drop_geometry(&mut bad), Err(crate::Error::InvalidData(_))));
}

#[cfg(feature = "gdal")]
#[test]
fn xtf_stream_non_resource_refusal_falls_back_to_gdal_and_resource_refusal_is_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let bad_xtf = dir.path().join("unsupported_seg.xtf").to_string_lossy().into_owned();
    let xtf = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3">"#,
        r#"<HEADERSECTION VERSION="2.3" SENDER="t"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION>"#,
        r#"<DATASECTION><M.T BID="b1"><M.T.A TID="1"><G><POLYLINE>"#,
        r#"<COORD><C1>0</C1><C2>0</C2></COORD>"#,
        r#"<CUSTOMSEG><C1>10</C1><C2>0</C2></CUSTOMSEG>"#,
        r#"</POLYLINE></G></M.T.A></M.T></DATASECTION></TRANSFER>"#,
    );
    std::fs::write(&bad_xtf, xtf).unwrap();

    // Native stream reader refuses unknown line segment forms with a non-resource error.
    let err = crate::drivers::vector::interlis::open_stream(&bad_xtf).err().expect("native stream must refuse unknown segment");
    assert!(!err.is_resource_refusal(), "expected non-resource refusal, got {err:?}");

    // `gdal_fallback` retries non-resource refusals from `interlis::open_stream` ...
    let mut retried = false;
    let fallback: crate::Result<()> = crate::dataset::gdal_fallback(&bad_xtf, Err(err), |_| {
        retried = true;
        Ok(())
    });
    assert!(retried && fallback.is_ok(), "non-resource refusal should reach GDAL fallback");

    // ... while `ResourceLimit` refusals (such as the 256 MiB object cap) remain terminal.
    let limit_err = crate::Error::ResourceLimit("INTERLIS: an object exceeds 268435456 bytes".into());
    let terminal: crate::Result<()> = crate::dataset::gdal_fallback(&bad_xtf, Err(limit_err), |_| {
        panic!("resource refusal must not fall back to GDAL");
    });
    assert!(matches!(terminal, Err(crate::Error::ResourceLimit(_))));

    // End-to-end: ARC transfers now read natively through `open_layers`, matching `open_vector`.
    let arc_xtf = dir.path().join("arc.xtf").to_string_lossy().into_owned();
    let arc_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3">"#,
        r#"<HEADERSECTION VERSION="2.3" SENDER="t"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION>"#,
        r#"<DATASECTION><M.T BID="b1"><M.T.A TID="1"><G><POLYLINE>"#,
        r#"<COORD><C1>0</C1><C2>0</C2></COORD>"#,
        r#"<ARC><C1>10</C1><C2>0</C2><A1>5</A1><A2>5</A2></ARC>"#,
        r#"</POLYLINE></G></M.T.A></M.T></DATASECTION></TRANSFER>"#,
    );
    std::fs::write(&arc_xtf, arc_xml).unwrap();
    let whole = crate::open_vector(&arc_xtf, &Default::default()).unwrap();
    let mut readers = open_layers(&arc_xtf, &Default::default(), 16).unwrap();
    assert_eq!(readers.len(), whole.layers.len());
    let mut streamed_count = 0;
    while let Some(chunk) = readers[0].read_chunk(16).unwrap() {
        streamed_count += chunk.features.len();
    }
    assert_eq!(streamed_count, whole.layers[0].features.len());
}

/// OpenStreetMap PBF files convert as streams like whole conversions (with `TERRIO_TEST_DATA`).
#[test]
fn converts_osm_like_whole_conversions() {
    let Some(dir) = std::env::var_os("TERRIO_TEST_DATA") else { return };
    let src = std::path::Path::new(&dir).join("liechtenstein.osm.pbf").to_string_lossy().into_owned();
    if !std::path::Path::new(&src).exists() {
        return;
    }
    let out = tempfile::tempdir().unwrap();
    let whole = crate::open_vector(&src, &Default::default()).unwrap().layers;
    // All five layers into a GeoPackage.
    let gpkg = out.path().join("osm.gpkg").to_string_lossy().into_owned();
    let options = ConvertOptions { chunk_size: 100, ..Default::default() };
    assert!(can_convert_stream(&src, &gpkg, &options));
    convert(&src, &gpkg, &options).unwrap();
    let w = out.path().join("whole.gpkg").to_string_lossy().into_owned();
    crate::write_vector(&whole, &w, &Default::default()).unwrap();
    let a = crate::open_vector(&w, &Default::default()).unwrap().layers;
    let b = crate::open_vector(&gpkg, &Default::default()).unwrap().layers;
    assert_eq!(a.len(), 5);
    assert_eq!(b.len(), a.len());
    for (x, y) in a.iter().zip(&b) {
        same_features(x, y);
    }
    // One layer, filtered and limited, to a FlatGeobuf (profiled first) and to GeoJSON.
    let translate = VectorTranslateOptions { where_clause: Some("highway IS NOT NULL".into()), limit: Some(500), ..Default::default() };
    let open = VectorOpenOptions { layers: vec!["lines".into()], ..Default::default() };
    let lines = crate::ops::vector_filter::translate(&whole[1..2], &translate).unwrap();
    for ext in ["fgb", "geojson"] {
        let path = out.path().join(format!("lines.{ext}")).to_string_lossy().into_owned();
        let options = ConvertOptions { open: open.clone(), translate: translate.clone(), chunk_size: 64, ..Default::default() };
        convert(&src, &path, &options).unwrap();
        let w = out.path().join(format!("whole_lines.{ext}")).to_string_lossy().into_owned();
        crate::write_vector(&lines, &w, &Default::default()).unwrap();
        assert_eq!(std::fs::read(&w).unwrap(), std::fs::read(&path).unwrap(), "{ext}");
    }
    // Several layers into a format holding one.
    let all = ConvertOptions::default();
    assert!(convert(&src, &out.path().join("all.fgb").to_string_lossy(), &all).is_err());
}

/// A vector tile named `.pbf` is not taken for an OpenStreetMap file: it converts whole.
#[test]
fn converts_vector_tiles_named_pbf_whole() {
    use crate::tiles::mvt;
    let dir = tempfile::tempdir().unwrap();
    let f = mvt::MvtFeature {
        id: Some(3),
        geom_type: mvt::POINT,
        geometry: mvt::encode_points(&[(100, 200)]),
        tags: vec![("name".into(), mvt::MvtValue::String("a".into()))],
        size: 0.0,
    };
    let tile = mvt::encode(&[mvt::MvtLayer { name: "l".into(), extent: 4096, features: vec![f] }]);
    let src = dir.path().join("0.pbf").to_string_lossy().into_owned();
    std::fs::write(&src, tile).unwrap();
    let dst = dir.path().join("out.geojson").to_string_lossy().into_owned();
    let whole = dir.path().join("whole.geojson").to_string_lossy().into_owned();
    convert(&src, &dst, &ConvertOptions::default()).unwrap();
    crate::write_vector(&crate::open_vector(&src, &Default::default()).unwrap().layers, &whole, &Default::default()).unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), std::fs::read(&whole).unwrap());
}

/// FlatGeobuf streams without a profile: when a later chunk widens the types (an integer beyond
/// 32 bits, Z, a second geometry type, the first geometry after features without), the features
/// already spooled are re-encoded, and the file is the one written whole.
#[test]
fn flatgeobuf_streams_without_a_profile_when_types_widen() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!needs_profile(VectorDriver::FlatGeobuf, &sample(1)));
    let mut layer = Layer::new("t").with_epsg(4326);
    layer.add_field(FieldDef::new("a", FieldType::Integer));
    layer.add_field(FieldDef::new("b", FieldType::Integer));
    layer.add_field(FieldDef::new("name", FieldType::Text));
    for k in 0..60i64 {
        let x = k as f64 - 10.0;
        let geometry = match k {
            0..=4 => None,
            _ if k % 7 == 0 => Some(Geometry::line_string(vec![Coord::xy(x, 0.0), Coord::xy(x + 1.0, 1.0)])),
            _ if k > 30 && k % 5 == 0 => Some(Geometry::point_z(x, 1.0, 9.0)),
            _ => Some(Geometry::point(x, 2.0)),
        };
        let a = if k == 45 { FieldValue::Integer(1 << 40) } else { FieldValue::Integer(k) };
        let b = if k == 20 { FieldValue::Integer(-(1 << 35)) } else { FieldValue::Null };
        layer.push(Feature { fid: k as u64, geometry, attributes: vec![a, b, FieldValue::Text(format!("f{k}"))] });
    }
    let whole = dir.path().join("whole.fgb").to_string_lossy().into_owned();
    crate::write_vector(std::slice::from_ref(&layer), &whole, &Default::default()).unwrap();
    for size in [1, 4, 6, 60] {
        let streamed = dir.path().join(format!("stream_{size}.fgb")).to_string_lossy().into_owned();
        let mut w = FeatureWriter::create(&streamed, &layer, None, &Default::default()).unwrap();
        for c in layer.features.chunks(size) {
            let mut chunk = schema_of(&layer);
            chunk.features = c.to_vec();
            w.write(&chunk).unwrap();
        }
        w.finish().unwrap();
        assert!(std::fs::read(&whole).unwrap() == std::fs::read(&streamed).unwrap(), "chunks of {size} differ");
    }
    assert!(!dir.path().read_dir().unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("terrio-features")));
}

/// Re-encoded FlatGeobuf features keep what they had: rings with a vertical closing edge, rings
/// with a distinct closing measure, rings of two equal points, multipolygons, and float, date,
/// date-time and blob values, when an integer widens after them.
#[test]
fn flatgeobuf_reencodes_rings_and_values_as_they_were() {
    let dir = tempfile::tempdir().unwrap();
    let mut layer = Layer::new("t").with_epsg(32633);
    for (name, t) in [
        ("i", FieldType::Integer),
        ("f", FieldType::Float),
        ("d", FieldType::Date),
        ("dt", FieldType::DateTime),
        ("b", FieldType::Blob),
        ("ok", FieldType::Boolean),
    ] {
        layer.add_field(FieldDef::new(name, t));
    }
    for k in 0..30i64 {
        let x = 10.0 * k as f64;
        // Last vertex shares XY with the first but has a different Z (vertical closing edge).
        let closed = vec![Coord::xyz(x, 0.0, 1.0), Coord::xyz(x + 5.0, 0.0, 2.0), Coord::xyz(x + 5.0, 5.0, 3.0), Coord::xyz(x, 0.0, 9.0)];
        let degenerate = vec![Coord::xyz(x, 1.0, 1.0), Coord::xyz(x, 1.0, 1.0)];
        let geometry = match k % 3 {
            0 => Geometry::polygon(closed, vec![degenerate]),
            1 => Geometry::multi_polygon(vec![(closed.clone(), vec![]), (degenerate, vec![])]),
            _ => Geometry::polygon(closed[..3].to_vec(), vec![]),
        };
        let i = if k == 25 { FieldValue::Integer(1 << 40) } else { FieldValue::Integer(k) };
        let attributes = vec![
            i,
            FieldValue::Float(k as f64 / 3.0),
            FieldValue::Date(format!("2024-01-{:02}", k % 28 + 1)),
            FieldValue::DateTime(format!("2024-01-01T00:00:{:02}Z", k % 60)),
            FieldValue::Blob(vec![k as u8, 0, 255]),
            FieldValue::Boolean(k % 2 == 0),
        ];
        layer.push(Feature { fid: k as u64, geometry: Some(geometry), attributes });
    }
    let whole = dir.path().join("whole.fgb").to_string_lossy().into_owned();
    crate::write_vector(std::slice::from_ref(&layer), &whole, &Default::default()).unwrap();
    let streamed = dir.path().join("stream.fgb").to_string_lossy().into_owned();
    let mut w = FeatureWriter::create(&streamed, &layer, None, &Default::default()).unwrap();
    for c in layer.features.chunks(4) {
        let mut chunk = schema_of(&layer);
        chunk.features = c.to_vec();
        w.write(&chunk).unwrap();
    }
    w.finish().unwrap();
    assert!(std::fs::read(&whole).unwrap() == std::fs::read(&streamed).unwrap());
}

/// Chunks of large geometries stop at about `CHUNK_BYTES`, short of the number of features
/// asked for, and keep every feature in order.
#[test]
fn chunks_stop_at_their_size() {
    let mut layer = Layer::new("big").with_epsg(4326);
    layer.add_field(FieldDef::new("k", FieldType::Integer));
    // A little over a third of a chunk each, whatever the size of a coordinate.
    let n = CHUNK_BYTES / 3 / std::mem::size_of::<Coord>() + 1;
    let line: Vec<Coord> = (0..n).map(|i| Coord::xy(i as f64, 0.0)).collect();
    for k in 0..6 {
        layer.push(Feature {
            fid: k,
            geometry: Some(Geometry::line_string(line.clone())),
            attributes: vec![FieldValue::Integer(k as i64)],
        });
    }
    let source = MemorySource { features: std::mem::take(&mut layer.features).into_iter(), batch: 4 };
    let mut reader = FeatureReader::new(layer, Box::new(source));
    let mut sizes = Vec::new();
    let mut fids = Vec::new();
    while let Some(chunk) = reader.read_chunk(DEFAULT_CHUNK).unwrap() {
        sizes.push(chunk.features.len());
        fids.extend(chunk.features.iter().map(|f| f.fid));
    }
    assert_eq!(sizes, [3, 3]);
    assert_eq!(fids, (0..6).collect::<Vec<_>>());

    // Chunks of `AHEAD_CHUNK_BYTES` (a quarter of `CHUNK_BYTES`) hold one of them each.
    let mut layer = schema_of(&reader.layer);
    let features = (0..6).map(|k| Feature {
        fid: k,
        geometry: Some(Geometry::line_string(line.clone())),
        attributes: vec![FieldValue::Integer(k as i64)],
    });
    let source = MemorySource { features: features.collect::<Vec<_>>().into_iter(), batch: 4 };
    layer.features.clear();
    let mut reader = FeatureReader::new(layer, Box::new(source));
    reader.set_chunk_bytes(AHEAD_CHUNK_BYTES);
    let mut sizes = Vec::new();
    while let Some(chunk) = reader.read_chunk(DEFAULT_CHUNK).unwrap() {
        sizes.push(chunk.features.len());
    }
    assert_eq!(sizes, [1; 6]);
}

/// Chunks read ahead are written in order, each once; an error reading or writing stops the
/// writing and is returned, and a panic in either is propagated.
#[test]
fn chunks_written_ahead_are_written_in_order() {
    let chunks = |n: u64, fail: Option<u64>| {
        let mut k = 0;
        move || {
            k += 1;
            if Some(k) == fail {
                return Err(Error::InvalidData("read".into()));
            }
            let mut l = Layer::new("t");
            l.push(Feature { fid: k, geometry: None, attributes: Vec::new() });
            Ok((k <= n).then_some(l))
        }
    };
    let mut fids = Vec::new();
    write_ahead(chunks(20, None), |c| {
        fids.push(c.features[0].fid);
        Ok(())
    })
    .unwrap();
    assert_eq!(fids, (1..=20).collect::<Vec<_>>());

    let mut fids = Vec::new();
    let read_fails = write_ahead(chunks(20, Some(6)), |c| {
        fids.push(c.features[0].fid);
        Ok(())
    });
    assert!(read_fails.is_err());
    assert_eq!(fids, (1..6).collect::<Vec<_>>());
    let write = |c: Layer| if c.features[0].fid == 3 { Err(Error::InvalidData("write".into())) } else { Ok(()) };
    assert!(write_ahead(chunks(1000, None), write).is_err());

    // Read with the caller's thread limit and configuration scopes.
    let mut seen = Vec::new();
    crate::config::with_options(&[("TERRIO_TEST_WRITE_AHEAD", "caller")], || {
        crate::par::with_thread_limit(1, || {
            let mut read = chunks(1, None);
            let next = || {
                seen.push((crate::par::scoped_thread_limit(), crate::config::get("TERRIO_TEST_WRITE_AHEAD")));
                read()
            };
            write_ahead(next, |_| Ok(())).unwrap();
        })
    });
    assert_eq!(seen, vec![(Some(1), Some("caller".to_string())); 2]);

    let read = || -> Result<Option<Layer>> { panic!("read") };
    assert!(std::panic::catch_unwind(|| write_ahead(read, |_| Ok(()))).is_err());
    let write = |_: Layer| -> Result<()> { panic!("write") };
    assert!(std::panic::catch_unwind(|| write_ahead(chunks(1000, None), write)).is_err());
}

/// The thread that writes the row groups of a GeoParquet file and the one that reads an OpenStreetMap
/// PBF file ahead take the caller's thread limit and options, with a limit of 1 as well (the file is
/// complete: nothing waits for another thread of the pool).
#[test]
fn row_group_and_osm_reader_threads_take_the_callers_thread_limit() {
    let seen = |marker: &str| {
        let helpers = crate::par::HELPERS.lock().unwrap();
        helpers.iter().filter(|(option, _)| option.as_deref() == Some(marker)).map(|(_, limit)| *limit).collect::<Vec<_>>()
    };
    let dir = tempfile::tempdir().unwrap();
    let mut layer = Layer::new("t").with_epsg(4326);
    layer.add_field(FieldDef::new("name", FieldType::Text));
    for k in 0..300 {
        layer.push(Feature { fid: k, geometry: Some(Geometry::point(k as f64, 0.0)), attributes: vec![FieldValue::Text(format!("f{k}"))] });
    }
    for limit in [1, 2] {
        let marker = format!("parquet-{limit}");
        let path = dir.path().join(format!("{limit}.parquet")).to_string_lossy().into_owned();
        crate::config::with_options(&[("TERRIO_TEST_HELPER", marker.as_str())], || {
            crate::par::with_thread_limit(limit, || {
                let mut w = FeatureWriter::create(&path, &layer, None, &Default::default()).unwrap();
                for c in layer.features.chunks(100) {
                    let mut chunk = schema_of(&layer);
                    chunk.features = c.to_vec();
                    w.write_owned(chunk).unwrap();
                }
                w.finish().unwrap();
            })
        });
        assert_eq!(seen(&marker), vec![Some(limit)]);
        assert_eq!(crate::open_vector(&path, &Default::default()).unwrap().layers[0].len(), 300);
    }

    #[cfg(all(feature = "osm", not(target_family = "wasm")))]
    for limit in [1, 2] {
        let marker = format!("osm-{limit}");
        // The file is not there: the thread ends with an error, after it took what the caller had.
        let mut source = OsmSource {
            path: dir.path().join("none.osm.pbf").to_string_lossy().into_owned(),
            layer: 1,
            state: OsmState::Idle,
            batch: 10,
            pending: Vec::new().into_iter(),
            sent: false,
            cancel: std::sync::Arc::default(),
        };
        crate::config::with_options(&[("TERRIO_TEST_HELPER", marker.as_str())], || {
            crate::par::with_thread_limit(limit, || assert!(source.next_batch().is_err()))
        });
        assert_eq!(seen(&marker), vec![Some(limit)]);
    }
}

/// GeoParquet row groups (of 65,536 rows) are those of the whole-layer writer whatever the size of
/// the chunks.
#[test]
fn geoparquet_row_groups_do_not_follow_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let mut layer = Layer::new("t").with_epsg(4326);
    layer.add_field(FieldDef::new("name", FieldType::Text));
    for k in 0..65_546 {
        layer.push(Feature { fid: k, geometry: Some(Geometry::point(k as f64, 0.0)), attributes: vec![FieldValue::Text(format!("f{k}"))] });
    }
    let whole = dir.path().join("whole.parquet").to_string_lossy().into_owned();
    crate::write_vector(std::slice::from_ref(&layer), &whole, &Default::default()).unwrap();
    let streamed = dir.path().join("stream.parquet").to_string_lossy().into_owned();
    let mut w = FeatureWriter::create(&streamed, &layer, None, &Default::default()).unwrap();
    for c in layer.features.chunks(1000) {
        let mut chunk = schema_of(&layer);
        chunk.features = c.to_vec();
        w.write_owned(chunk).unwrap();
    }
    w.finish().unwrap();
    let groups = |p: &str| geoparquet::row_groups(File::open(p).unwrap()).unwrap().len();
    assert_eq!(groups(&streamed), 2);
    assert_eq!(groups(&streamed), groups(&whole));
    let a = crate::open_vector(&whole, &Default::default()).unwrap().layers.remove(0);
    let b = crate::open_vector(&streamed, &Default::default()).unwrap().layers.remove(0);
    same_content(&a, &b);
}

#[test]
fn geopackage_multilayer_sink_uses_the_configured_key() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("out.gpkg");
    let dst = dst.to_str().unwrap();
    let mut layer = Layer::new("points").with_epsg(4326);
    layer.add_field(FieldDef::new("GPKG_FID", FieldType::Integer));
    assert!(GpkgLayersSink::create(dst, &[schema_of(&layer)], false, "gpkg_fid").unwrap().is_none());
    assert!(!std::path::Path::new(dst).exists());
    let mut layer = Layer::new("points").with_epsg(4326);
    layer.add_field(FieldDef::new("fid", FieldType::Integer));
    layer.push(Feature { fid: 0, geometry: Some(Geometry::point(1., 2.)), attributes: vec![FieldValue::Integer(7)] });
    let mut sink = GpkgLayersSink::create(dst, &[schema_of(&layer)], false, "gpkg_fid").unwrap().unwrap();
    sink.write(0, &layer).unwrap();
    sink.finish().unwrap();
    let back = crate::open_vector(dst, &Default::default()).unwrap();
    assert_eq!(back.layers[0].schema.fields()[0].name, "fid");
    assert_eq!(back.layers[0].features[0].attributes, [FieldValue::Integer(7)]);
}

#[test]
fn geopackage_streams_register_optional_measures_across_chunks() {
    let directory = tempfile::tempdir().unwrap();
    let mut layer = Layer::new("mixed").with_epsg(4326);
    layer.features = vec![
        Feature {
            fid: 1,
            attributes: vec![],
            geometry: Some(Geometry::Point(crate::vector::Coord { m: Some(3.), ..crate::vector::Coord::xy(1., 2.) })),
        },
        Feature { fid: 2, attributes: vec![], geometry: Some(Geometry::point(4., 5.)) },
    ];
    let check = |path: &str| {
        let db = crate::drivers::sqlite::Db::new(std::fs::read(path).unwrap()).unwrap();
        let table = db.table("gpkg_geometry_columns").unwrap();
        assert_eq!(table.get(&table.rows[0], "m").unwrap().as_i64(), Some(2));
        let back = crate::open_vector(path, &Default::default()).unwrap();
        for (a, b) in layer.features.iter().zip(&back.layers[0].features) {
            assert_eq!(a.geometry, b.geometry);
        }
    };
    let single = directory.path().join("single.gpkg").to_string_lossy().into_owned();
    let mut writer = FeatureWriter::create(&single, &layer, Some(&LayerProfile::of(&layer)), &Default::default()).unwrap();
    writer.write(&layer).unwrap();
    writer.finish().unwrap();
    check(&single);
    let multi = directory.path().join("multi.gpkg").to_string_lossy().into_owned();
    let mut sink = GpkgLayersSink::create(&multi, &[schema_of(&layer)], false, "fid").unwrap().unwrap();
    for feature in &layer.features {
        let mut chunk = schema_of(&layer);
        chunk.features.push(feature.clone());
        sink.write(0, &chunk).unwrap();
    }
    sink.finish().unwrap();
    check(&multi);
}

#[test]
fn geopackage_streams_register_optional_heights_across_chunks() {
    let directory = tempfile::tempdir().unwrap();
    let mut layer = Layer::new("mixed").with_epsg(4326);
    layer.features = vec![
        Feature {
            fid: 1,
            attributes: vec![],
            geometry: Some(Geometry::Point(crate::vector::Coord { z: Some(3.), ..crate::vector::Coord::xy(1., 2.) })),
        },
        Feature { fid: 2, attributes: vec![], geometry: Some(Geometry::point(4., 5.)) },
    ];
    layer.geom_type = Some(crate::vector::GeometryType::Point);
    let check = |path: &str| {
        let db = crate::drivers::sqlite::Db::new(std::fs::read(path).unwrap()).unwrap();
        let table = db.table("gpkg_geometry_columns").unwrap();
        assert_eq!(table.get(&table.rows[0], "z").unwrap().as_i64(), Some(2));
        let back = crate::open_vector(path, &Default::default()).unwrap();
        for (a, b) in layer.features.iter().zip(&back.layers[0].features) {
            assert_eq!(a.geometry, b.geometry);
        }
    };
    let single = directory.path().join("single.gpkg").to_string_lossy().into_owned();
    let mut writer = FeatureWriter::create(&single, &layer, Some(&LayerProfile::of(&layer)), &Default::default()).unwrap();
    writer.write(&layer).unwrap();
    writer.finish().unwrap();
    check(&single);
    let multi = directory.path().join("multi.gpkg").to_string_lossy().into_owned();
    let mut sink = GpkgLayersSink::create(&multi, &[schema_of(&layer)], false, "fid").unwrap().unwrap();
    for feature in &layer.features {
        let mut chunk = schema_of(&layer);
        chunk.features.push(feature.clone());
        sink.write(0, &chunk).unwrap();
    }
    sink.finish().unwrap();
    check(&multi);
}

/// A layer whose spatiality is known (a geometry type or a CRS) streams to a GeoPackage without a
/// profile, its declarations gathered as it is written: the same tables, declarations and
/// features as with the profile given, which a second read of the input gave.
#[test]
fn geopackage_streams_without_a_profile_declare_as_with_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut mixed = Layer::new("mixed").with_epsg(4326);
    mixed.add_field(FieldDef::new("n", FieldType::Integer));
    for k in 0..23u64 {
        let geometry = match k % 3 {
            0 => Some(Geometry::Point(crate::vector::Coord { m: Some(3.), ..crate::vector::Coord::xy(k as f64, 2.) })),
            1 => Some(Geometry::LineString(vec![crate::vector::Coord::xy(0., 0.), crate::vector::Coord::xy(1., k as f64)])),
            _ => None,
        };
        mixed.push(Feature { fid: k, geometry, attributes: vec![FieldValue::Integer(k as i64)] });
    }
    let mut no_geometry = Layer::new("declared");
    no_geometry.geom_type = Some(crate::vector::GeometryType::Polygon);
    no_geometry.add_field(FieldDef::new("n", FieldType::Integer));
    for k in 0..4 {
        no_geometry.push(Feature { fid: k, geometry: None, attributes: vec![FieldValue::Integer(1 << 40)] });
    }
    let mut late_z = Layer::new("late_z").with_epsg(4326);
    for k in 0..12u64 {
        let z = (k >= 10).then_some(k as f64);
        late_z.push(Feature {
            fid: k,
            geometry: Some(Geometry::Point(crate::vector::Coord { z, ..crate::vector::Coord::xy(k as f64, 1.) })),
            attributes: vec![],
        });
    }
    let mut no_geometries = Layer::new("no_geometries").with_epsg(3857);
    no_geometries.push(Feature { fid: 1, geometry: None, attributes: vec![] });
    for layer in [sample(53), polygons(41), mixed, no_geometry, late_z, no_geometries] {
        assert!(!needs_profile(VectorDriver::GPKG, &layer), "{}", layer.name);
        let write = |name: &str, profile: Option<&LayerProfile>| {
            let path = dir.path().join(format!("{name}-{}.gpkg", layer.name)).to_string_lossy().into_owned();
            let mut w = FeatureWriter::create(&path, &layer, profile, &Default::default()).unwrap();
            for c in layer.features.chunks(5) {
                let mut chunk = schema_of(&layer);
                chunk.features = c.to_vec();
                w.write(&chunk).unwrap();
            }
            w.finish().unwrap();
            path
        };
        let (given, gathered) = (write("given", Some(&LayerProfile::of(&layer))), write("gathered", None));
        assert_eq!(std::fs::metadata(&given).unwrap().len(), std::fs::metadata(&gathered).unwrap().len(), "{}", layer.name);
        let [a, b] = [&given, &gathered].map(|p| crate::drivers::sqlite::Db::new(std::fs::read(p).unwrap()).unwrap());
        assert_eq!(a.table_sql(&layer.name), b.table_sql(&layer.name), "{}", layer.name);
        for name in ["gpkg_geometry_columns", "gpkg_ogr_contents", "gpkg_contents", "gpkg_spatial_ref_sys", "gpkg_extensions"] {
            let (mut x, mut y) = (a.table(name).unwrap(), b.table(name).unwrap());
            if let Some(c) = x.column("last_change") {
                x.rows.iter_mut().chain(y.rows.iter_mut()).for_each(|r| r[c] = crate::drivers::sqlite::Value::Null);
            }
            assert_eq!(x.rows, y.rows, "{} {name}", layer.name);
        }
        let [x, y] = [&given, &gathered].map(|p| crate::open_vector(p, &Default::default()).unwrap().layers.remove(0));
        same_content(&x, &y);
    }
}

/// A GeoPackage that preserves its declared geometry type is profiled before it is created (as
/// `convert` does), so that a feature of another type leaves an existing output as it was:
/// refused by the streamed writer when it is created with the profile, and by the whole-layer
/// writer it falls back to without one.
#[test]
fn geopackage_writes_preserving_declared_types_keep_an_existing_output_on_a_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kept.gpkg").to_string_lossy().into_owned();
    std::fs::write(&path, b"existing").unwrap();
    let mut layer = polygons(3);
    layer.geom_type = Some(crate::vector::GeometryType::Point);
    let options = VectorWriteOptions { preserve_declared_geometry_type: true, ..Default::default() };
    assert!(profile_first(VectorDriver::GPKG, &layer, &options));
    let profile = LayerProfile::of(&layer);
    assert!(FeatureWriter::create(&path, &layer, Some(&profile), &options).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"existing");
    let written = FeatureWriter::create(&path, &layer, None, &options).and_then(|mut w| {
        w.write(&layer)?;
        w.finish()
    });
    assert!(written.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"existing");
}

/// A field renamed in a GeoPackage written without a profile is reported once.
#[test]
fn geopackage_streams_without_a_profile_report_a_renamed_field_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("renamed.gpkg").to_string_lossy().into_owned();
    let mut layer = Layer::new("renamed").with_epsg(4326);
    layer.add_field(FieldDef::new("a", FieldType::Text));
    layer.add_field(FieldDef::new("A", FieldType::Text));
    layer.push(Feature { fid: 1, geometry: Some(Geometry::point(1., 2.)), attributes: vec![FieldValue::Null, FieldValue::Null] });
    let _ = crate::warnings::take();
    let mut w = FeatureWriter::create(&path, &layer, None, &Default::default()).unwrap();
    w.write(&layer).unwrap();
    w.finish().unwrap();
    let warnings = crate::warnings::take();
    assert_eq!(warnings.iter().filter(|w| w.contains("is written as 'A_1'")).count(), 1, "{warnings:?}");
}

#[test]
fn geopackage_streams_register_z_found_after_the_first_coordinate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("late-z.gpkg").to_string_lossy().into_owned();
    let mut layer = Layer::new("late_z").with_epsg(4326);
    layer.features.push(Feature {
        fid: 1,
        attributes: vec![],
        geometry: Some(Geometry::LineString(vec![
            crate::vector::Coord::xy(0., 0.),
            crate::vector::Coord { z: Some(12.), ..crate::vector::Coord::xy(1., 1.) },
        ])),
    });
    let mut writer = FeatureWriter::create(&path, &layer, Some(&LayerProfile::of(&layer)), &Default::default()).unwrap();
    writer.write(&layer).unwrap();
    writer.finish().unwrap();
    let db = crate::drivers::sqlite::Db::new(std::fs::read(&path).unwrap()).unwrap();
    let table = db.table("gpkg_geometry_columns").unwrap();
    assert_eq!(table.get(&table.rows[0], "z").unwrap().as_i64(), Some(1));
    let back = crate::open_vector(&path, &Default::default()).unwrap();
    let coordinates = back.layers[0].features[0].geometry.as_ref().unwrap().all_coords();
    assert_eq!((coordinates[0].z, coordinates[1].z), (Some(0.), Some(12.)));
}

#[test]
fn geopackage_streams_preserve_measures_and_register_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut layer = polygons(3);
    for feature in &mut layer.features {
        crate::vector::map_coords(feature.geometry.as_mut().unwrap(), &mut |c| {
            c.m = Some(c.x + c.y);
            Ok(())
        })
        .unwrap();
    }
    for preserve in [false, true] {
        layer.geom_type = if preserve { None } else { Some(crate::vector::GeometryType::Polygon) };
        let check = |path: &str| {
            let back = crate::open_vector(path, &Default::default()).unwrap();
            same_content(&layer, &back.layers[0]);
            let db = crate::drivers::sqlite::Db::new(std::fs::read(path).unwrap()).unwrap();
            let t = db.table("gpkg_geometry_columns").unwrap();
            assert_eq!(t.get(&t.rows[0], "m").unwrap().as_i64(), Some(1));
            assert_eq!(t.get(&t.rows[0], "z").unwrap().as_i64(), Some(if preserve { 2 } else { 1 }));
            assert_eq!(t.get(&t.rows[0], "geometry_type_name").unwrap().as_str(), Some(if preserve { "GEOMETRY" } else { "POLYGON" }));
        };
        let single = dir.path().join(format!("single-{preserve}.gpkg")).to_string_lossy().into_owned();
        let options = VectorWriteOptions { preserve_declared_geometry_type: preserve, ..Default::default() };
        let mut writer = FeatureWriter::create(&single, &layer, Some(&LayerProfile::of(&layer)), &options).unwrap();
        writer.write(&layer).unwrap();
        writer.finish().unwrap();
        check(&single);
        let multi = dir.path().join(format!("multi-{preserve}.gpkg")).to_string_lossy().into_owned();
        let mut sink = GpkgLayersSink::create(&multi, &[schema_of(&layer)], preserve, "fid").unwrap().unwrap();
        sink.write(0, &layer).unwrap();
        sink.finish().unwrap();
        check(&multi);
    }
}

/// A GeoJSON collection without a `crs` member streams in the CRS GDAL gives it, as a whole read
/// does: EPSG:4979 when its geometry type has heights; a text sequence stays in WGS 84.
#[test]
fn geojson_streams_take_gdals_default_crs() {
    let dir = tempfile::tempdir().unwrap();
    for (coords, epsg) in [("[10,20,30]", 4979), ("[10,20]", 4326)] {
        let path = dir.path().join(format!("p{epsg}.geojson"));
        let feature = format!(r#"{{"type":"Feature","properties":{{"a":1}},"geometry":{{"type":"Point","coordinates":{coords}}}}}"#);
        std::fs::write(&path, format!(r#"{{"type":"FeatureCollection","features":[{feature}]}}"#)).unwrap();
        let path = path.to_string_lossy().into_owned();
        let readers = open_layers(&path, &Default::default(), 4).unwrap();
        assert_eq!(readers[0].layer().crs_epsg(), Some(epsg), "streamed {coords}");
        assert_eq!(crate::open_vector(&path, &Default::default()).unwrap().layers[0].crs_epsg(), Some(epsg), "whole {coords}");
    }
    let seq = dir.path().join("p.geojsonl");
    std::fs::write(&seq, "{\"type\":\"Feature\",\"properties\":{},\"geometry\":{\"type\":\"Point\",\"coordinates\":[10,20,30]}}\n")
        .unwrap();
    let readers = open_layers(&seq.to_string_lossy(), &Default::default(), 4).unwrap();
    assert_eq!(readers[0].layer().crs_epsg(), Some(4326), "sequence");
}

#[test]
fn geopackage_streams_reject_incompatible_preserved_types() {
    let directory = tempfile::tempdir().unwrap();
    let mut layer = polygons(1);
    layer.geom_type = Some(crate::vector::GeometryType::Point);
    let options = VectorWriteOptions { preserve_declared_geometry_type: true, ..Default::default() };
    let single = directory.path().join("bad.gpkg").to_string_lossy().into_owned();
    assert!(FeatureWriter::create(&single, &layer, Some(&LayerProfile::of(&layer)), &options).is_err());
    assert!(!std::path::Path::new(&single).exists());
    let multi = directory.path().join("bad-multi.gpkg").to_string_lossy().into_owned();
    let mut sink = GpkgLayersSink::create(&multi, &[schema_of(&layer)], true, "fid").unwrap().unwrap();
    assert!(sink.write(0, &layer).unwrap_err().to_string().contains("does not match declared"));
}

#[test]
fn converting_kml_keeps_shared_styles_in_kml_and_resolves_them_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let kml = r##"<kml><Document>
        <Style id="base"><LineStyle><color>ff0000ff</color></LineStyle></Style>
        <Placemark><styleUrl>#base</styleUrl><Point><coordinates>30,-2</coordinates></Point></Placemark>
        </Document></kml>"##;
    std::fs::write(path("a.kml"), kml).unwrap();
    convert(&path("a.kml"), &path("o.kml"), &Default::default()).unwrap();
    let written = std::fs::read_to_string(path("o.kml")).unwrap();
    assert!(written.contains(r#"<Style id="base">"#) && written.contains("<styleUrl>#base</styleUrl>"), "{written}");
    convert(&path("a.kml"), &path("o.geojson"), &Default::default()).unwrap();
    let written = std::fs::read_to_string(path("o.geojson")).unwrap();
    assert!(written.contains("PEN(c:#FF0000FF)") && !written.contains("@base"), "{written}");
}

#[test]
fn selected_fields_keep_their_order_and_struct_members() {
    let mut layer = Layer::new("t").with_epsg(4326);
    for name in ["id", "names.primary", "names.common", "namesake", "height"] {
        layer.add_field(FieldDef::new(name, FieldType::Text));
    }
    for k in 0..3u64 {
        let attributes = (0..5).map(|i| FieldValue::Text(format!("{k}-{i}"))).collect();
        layer.push(Feature { fid: k, geometry: Some(Geometry::point(k as f64, 0.0)), attributes });
    }
    let reader = |layer: &Layer| {
        let mut l = layer.clone();
        let source = MemorySource { features: std::mem::take(&mut l.features).into_iter(), batch: 2 };
        FeatureReader::new(l, Box::new(source))
    };
    // a struct column by its name, its members kept in the layer's order, names without case
    let mut r = reader(&layer).select_fields(&["HEIGHT".into(), "names".into()], 2).unwrap();
    let names: Vec<&str> = r.layer().schema.fields().iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["names.primary", "names.common", "height"]);
    let chunk = r.read_chunk(DEFAULT_CHUNK).unwrap().unwrap();
    assert_eq!(chunk.features.len(), 3);
    assert_eq!(chunk.features[2].attributes, ["2-1", "2-2", "2-4"].map(|v| FieldValue::Text(v.into())));
    assert_eq!(chunk.features[2].geometry, Some(Geometry::point(2.0, 0.0)));
    let error = reader(&layer).select_fields(&["nope".into()], 2).err().unwrap().to_string();
    assert!(error.contains("nope") && error.contains("namesake"), "{error}");
}

#[test]
fn selected_fields_read_the_batches_asked_for() {
    let mut layer = Layer::new("t").with_epsg(4326);
    layer.add_field(FieldDef::new("i", FieldType::Integer));
    layer.add_field(FieldDef::new("name", FieldType::Text));
    for k in 0..5u64 {
        let attributes = vec![FieldValue::Integer(k as i64), FieldValue::Text(format!("f{k}"))];
        layer.push(Feature { fid: k, geometry: Some(Geometry::point(k as f64, 0.0)), attributes });
    }
    let mut l = layer.clone();
    let source = MemorySource { features: std::mem::take(&mut l.features).into_iter(), batch: 2 };
    let mut r = FeatureReader::new(l, Box::new(source)).select_fields(&["name".into()], 2).unwrap();
    // a chunk of one feature reads one batch of two from the source, not all five
    let chunk = r.read_chunk(1).unwrap().unwrap();
    assert_eq!(chunk.features.len(), 1);
    assert_eq!(chunk.features[0].attributes, [FieldValue::Text("f0".into())]);
    assert_eq!(r.buffer.len(), 1);
}

/// A remote GeoPackage streams by range requests, with the features the local stream gives. A
/// bbox read fetches a small part of the file in a few requests (the open, then each level of
/// the R-tree and of the table a request at a time); a full read fetches the file once, in
/// requests no larger than the block cache. The overflow pages of rows longer than a page are
/// fetched with the pages holding the rows, not a request each. A URL with a query string is
/// read the same way.
#[cfg(all(remote, feature = "sqlite"))]
#[test]
fn remote_geopackages_stream_by_range() {
    let mut layer = Layer::new("points");
    layer.add_field(FieldDef::new("name", FieldType::Text));
    for i in 0..20_000 {
        // Every 97th row is longer than a page, to be read through its overflow pages.
        let pad = if i % 97 == 0 { 6000 } else { 100 };
        layer.push(Feature {
            fid: i,
            geometry: Some(Geometry::point(i as f64, 0.0)),
            attributes: vec![FieldValue::Text(format!("row {i} {}", "x".repeat(pad)))],
        });
    }
    let bytes = crate::drivers::vector::geopackage::to_bytes(&[layer]).unwrap();
    let size = bytes.len();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("points.gpkg").to_string_lossy().into_owned();
    std::fs::write(&local, &bytes).unwrap();
    let db = sqlite::FileDb::open(&local).unwrap();
    let (nodes, _) = db.table_root("rtree_points_geom_node").unwrap();
    let root_node = db.decode_record(&gpkg_read::Tables::lookup(&db, nodes, 1).unwrap().unwrap()).unwrap().remove(1);
    let crate::drivers::sqlite::Value::Blob(root_node) = root_node else { panic!("an R-tree node is a blob") };
    assert!(u16::from_be_bytes([root_node[0], root_node[1]]) >= 2, "the R-tree has two levels under its root");
    let (base, seen) = crate::http::test_server(bytes);
    let url = format!("{base}/points.gpkg");
    // (requests, bytes, largest request) since the last call.
    let fetched = || {
        let ranges: Vec<usize> = std::mem::take(&mut *seen.lock().unwrap())
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().expect("a range request").strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                b.parse::<usize>().unwrap().min(size - 1) + 1 - a.parse::<usize>().unwrap()
            })
            .collect();
        (ranges.len(), ranges.iter().sum::<usize>(), ranges.iter().copied().max().unwrap_or(0))
    };
    crate::config::with_options(&[("TERRIO_HTTP_CACHE_SIZE", "1048576")], || {
        let signed = format!("{url}?token=1");
        let bbox = Some((5000.0, -1.0, 6000.0, 1.0));
        for (source, bbox, rows) in [(&url, bbox, 1001), (&signed, bbox, 1001), (&url, None, 20_000)] {
            let options = VectorOpenOptions { spatial_filter: bbox, ..Default::default() };
            let want = open_layers(&local, &options, 1000).unwrap().remove(0).read_all().unwrap();
            let got = open_layers(source, &options, 1000).unwrap().remove(0).read_all().unwrap();
            assert_eq!(got.features.len(), rows);
            same_features(&want, &got);
            let (requests, bytes, largest) = fetched();
            if bbox.is_some() {
                assert!(bytes * 10 < size, "a bbox read fetched {bytes} of {size} bytes");
                assert!(requests <= 16, "a bbox read took {requests} requests");
            } else {
                assert!(bytes < size + size / 4, "a full read fetched {bytes} of {size} bytes");
                assert!(requests <= 40, "a full read took {requests} requests");
                assert!(largest <= 1 << 20, "a request of {largest} bytes, larger than the cache");
            }
        }
        // A conversion streams the file the same way.
        let (from_local, from_url) = (dir.path().join("local.geojson"), dir.path().join("url.geojson"));
        assert!(can_convert_stream(&url, from_url.to_str().unwrap(), &Default::default()));
        // Outputs that need a profile would read the file twice: converted whole, as before.
        for out in ["out.gpkg", "out.csv", "out.shp", "out.parquet"] {
            assert!(!can_convert_stream(&url, dir.path().join(out).to_str().unwrap(), &Default::default()), "{out}");
        }
        convert(&local, from_local.to_str().unwrap(), &Default::default()).unwrap();
        convert(&url, from_url.to_str().unwrap(), &Default::default()).unwrap();
        assert_eq!(std::fs::read(from_local).unwrap(), std::fs::read(from_url).unwrap());
        let (_, bytes, largest) = fetched();
        assert!(bytes < size + size / 4 && largest <= 1 << 20, "a conversion fetched {bytes} bytes, {largest} at most at once");
    });
    // Rows that all overflow, five pages each, after one of 245 pages, longer than a prefetch's
    // budget (64 pages): each prefetch holds the leaves whose overflow pages fit with them, the
    // leaves past them are fetched again with theirs, and the long row's read fetches the rest
    // of its pages a budget at a time.
    let mut big = Layer::new("big");
    big.add_field(FieldDef::new("name", FieldType::Text));
    for i in 0..400 {
        big.push(Feature {
            fid: i,
            geometry: Some(Geometry::point(i as f64, 0.0)),
            attributes: vec![FieldValue::Text(format!("row {i} {}", "x".repeat(if i == 0 { 1_000_000 } else { 20_000 })))],
        });
    }
    let bytes = crate::drivers::vector::geopackage::to_bytes(&[big]).unwrap();
    let big_local = dir.path().join("big.gpkg").to_string_lossy().into_owned();
    std::fs::write(&big_local, &bytes).unwrap();
    let (base, seen) = crate::http::test_server(bytes);
    crate::config::with_options(&[("TERRIO_HTTP_CACHE_SIZE", "1048576")], || {
        let want = open_layers(&big_local, &Default::default(), 100).unwrap().remove(0).read_all().unwrap();
        let got = open_layers(&format!("{base}/big.gpkg"), &Default::default(), 100).unwrap().remove(0).read_all().unwrap();
        same_features(&want, &got);
    });
    let requests = seen.lock().unwrap().len();
    assert!(requests <= 150, "a full read of overflowing rows took {requests} requests for {size} bytes");
}

/// `open_vector` with a bbox reads a remote GeoPackage by range requests where its R-trees find
/// few rows, and the features, fields and CRS of the local read: rows with overflow pages, two
/// layers, an empty result, one thread. What a download serves as well is downloaded (a bbox
/// holding the layers' extent or finding most rows, a table without an R-tree, a range of features,
/// a raster-only file), as before.
#[cfg(all(remote, feature = "sqlite"))]
#[test]
fn remote_geopackage_bbox_open_vector_reads_by_range() {
    let _guard = crate::http::cache_test_guard();
    let rows = |name: &str, n: i64, step: f64, pad: fn(i64) -> usize| {
        let mut layer = Layer::new(name);
        layer.add_field(FieldDef::new("name", FieldType::Text));
        for i in 0..n {
            layer.push(Feature {
                fid: i as u64,
                geometry: Some(Geometry::point(i as f64 * step, 0.0)),
                attributes: vec![FieldValue::Text(format!("row {i} {}", "x".repeat(pad(i))))],
            });
        }
        layer
    };
    // Every 97th row of the first layer is longer than a page.
    let layers = [rows("points", 20_000, 1.0, |i| if i % 97 == 0 { 6000 } else { 100 }), rows("other", 2000, 10.0, |_| 100)];
    let bytes = crate::drivers::vector::geopackage::to_bytes(&layers).unwrap();
    let size = bytes.len();
    // The same file with a table renamed (to a name of the same length): a layer without an R-tree,
    // and a file without feature counts.
    let renamed = |from: &[u8], to: &[u8]| {
        let mut bytes = bytes.clone();
        let mut renamed = 0;
        for at in 0..bytes.len() - from.len() {
            if &bytes[at..at + from.len()] == from {
                bytes[at..at + from.len()].copy_from_slice(to);
                renamed += 1;
            }
        }
        assert!(renamed > 0);
        bytes
    };
    let unindexed = renamed(b"rtree_points_geom_node", b"rtree_points_geom_nodx");
    let uncounted = renamed(b"gpkg_ogr_contents", b"gpkg_ogr_contentz");
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name).to_string_lossy().into_owned();
        std::fs::write(&path, bytes).unwrap();
        path
    };
    // (requests, bytes) the server saw since the last call: a request without a range is a download.
    let fetched = |seen: &std::sync::Mutex<Vec<Option<String>>>, size: usize| {
        let sizes: Vec<usize> = std::mem::take(&mut *seen.lock().unwrap())
            .iter()
            .map(|r| match r.as_deref() {
                None => size,
                Some(r) => {
                    let (a, b) = r.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    b.parse::<usize>().unwrap().min(size - 1) + 1 - a.parse::<usize>().unwrap()
                }
            })
            .collect();
        (sizes.len(), sizes.iter().sum::<usize>())
    };
    // Each file: its local copy, its URL and the requests its server saw.
    let mut files = Vec::new();
    for (name, bytes) in [("indexed", bytes), ("unindexed", unindexed), ("uncounted", uncounted)] {
        let local = write(&format!("{name}.gpkg"), &bytes);
        let (base, seen) = crate::http::test_server(bytes);
        files.push((format!("{base}/{name}.gpkg"), local, seen));
    }
    let [(indexed_url, indexed_local, _), (unindexed_url, unindexed_local, _), (uncounted_url, uncounted_local, _)] = &files[..] else {
        unreachable!()
    };
    let first_only = vec!["points".to_string()];
    let small = Some((5000.0, -1.0, 5400.0, 1.0));
    // (name, URL, local file, options, whether the read is by range).
    let cases: Vec<(&str, &str, &str, VectorOpenOptions, bool)> = vec![
        ("small box", indexed_url, indexed_local, VectorOpenOptions { spatial_filter: small, ..Default::default() }, true),
        (
            "one layer",
            indexed_url,
            indexed_local,
            VectorOpenOptions { spatial_filter: small, layers: first_only, ..Default::default() },
            true,
        ),
        (
            "empty box",
            indexed_url,
            indexed_local,
            VectorOpenOptions { spatial_filter: Some((1e6, 1e6, 1e6 + 1.0, 1e6 + 1.0)), ..Default::default() },
            true,
        ),
        (
            "box holding the extent",
            indexed_url,
            indexed_local,
            VectorOpenOptions { spatial_filter: Some((-1.0, -1.0, 30_000.0, 1.0)), ..Default::default() },
            false,
        ),
        (
            "box finding most rows",
            indexed_url,
            indexed_local,
            VectorOpenOptions { spatial_filter: Some((-1.0, -1.0, 15_000.0, 1.0)), ..Default::default() },
            false,
        ),
        ("no R-tree", unindexed_url, unindexed_local, VectorOpenOptions { spatial_filter: small, ..Default::default() }, false),
        ("no feature counts", uncounted_url, uncounted_local, VectorOpenOptions { spatial_filter: small, ..Default::default() }, false),
        (
            "a range of features",
            indexed_url,
            indexed_local,
            VectorOpenOptions { spatial_filter: small, skip_features: 1, max_features: Some(5), ..Default::default() },
            false,
        ),
        ("no box", indexed_url, indexed_local, VectorOpenOptions::default(), false),
    ];
    for threads in [8, 1] {
        crate::par::with_thread_limit(threads, || {
            for (name, url, local, options, by_range) in &cases {
                crate::http::clear_cache();
                let seen = &files.iter().find(|f| f.0 == **url).unwrap().2;
                let want = crate::open_vector(local, options).unwrap();
                let got = crate::open_vector(url, options).unwrap();
                let (requests, read) = fetched(seen, size);
                assert_eq!(want.layers.len(), got.layers.len(), "{name}");
                for (want, got) in want.layers.iter().zip(&got.layers) {
                    same_features(want, got);
                    assert_eq!(want.extent, got.extent, "{name}");
                }
                if *by_range {
                    assert!(read * 5 < size && requests <= 40, "{name}: {requests} requests, {read} of {size} bytes");
                } else {
                    // The whole file, once (some requests to open it first).
                    assert!(read < size + size / 2, "{name}: {read} of {size} bytes");
                    assert!(read >= size, "{name}: {read} of {size} bytes, fewer than the file holds");
                }
            }
        });
    }
    // The first case finds rows (the others check what is left out).
    let found = crate::open_vector(indexed_local, &cases[0].3).unwrap();
    assert_eq!(found.layers[0].features.len(), 401);
    assert_eq!(found.layers[1].features.len(), 41);
    // A GeoPackage of rasters only is read whole, not asked of itself again.
    let tiles = {
        let cfg = crate::RasterConfig { cols: 8, rows: 8, bands: 1, data_type: crate::DataType::U8, ..Default::default() };
        let mut ds = crate::RasterDataset::new(crate::Raster::from_data(cfg, vec![1.0; 64]).unwrap(), false);
        ds.set_geo_transform([0.0, 1.0, 0.0, 8.0, 0.0, -1.0]);
        let path = dir.path().join("tiles.gpkg").to_string_lossy().into_owned();
        crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
        std::fs::read(path).unwrap()
    };
    let (base, _) = crate::http::test_server(tiles);
    let options = VectorOpenOptions { spatial_filter: small, ..Default::default() };
    assert!(read_remote_gpkg_in(&format!("{base}/tiles.gpkg"), &options).unwrap().is_none());
    assert!(crate::open_vector(&format!("{base}/tiles.gpkg"), &options).is_err());
}

/// Catches a remote GeoPackage read by range from two versions of the file: its validator changes
/// at the last request of the read, and the read fails, as the download it replaces fails, instead
/// of reading one version's rows through another's R-tree. And a URL with a query selects its one
/// layer by the file's name, not by the query's last `/` segment, as the download does.
#[cfg(all(remote, feature = "sqlite"))]
#[test]
fn remote_geopackage_read_by_range_is_pinned_and_ignores_the_query() {
    use std::sync::atomic::Ordering;
    let _guard = crate::http::cache_test_guard();
    let mut layer = Layer::new("pts");
    layer.add_field(FieldDef::new("name", FieldType::Text));
    for i in 0..20_000i64 {
        layer.push(Feature {
            fid: i as u64,
            geometry: Some(Geometry::point(i as f64, 0.0)),
            attributes: vec![FieldValue::Text(format!("row {i} {}", "x".repeat(100)))],
        });
    }
    let bytes = crate::drivers::vector::geopackage::to_bytes(&[layer]).unwrap();
    let small = VectorOpenOptions { spatial_filter: Some((5000.0, -1.0, 5400.0, 1.0)), ..Default::default() };
    crate::par::with_thread_limit(1, || {
        // A weak validator, so that no `If-Range` turns the change into a whole file.
        let (base, served) = crate::http::tests::serve_versioned(bytes.clone(), "W/\"1\"");
        let url = format!("{base}/points.gpkg");
        let mut counts = Vec::new();
        for _ in 0..2 {
            crate::http::clear_cache();
            let before = served.requests.load(Ordering::SeqCst);
            assert_eq!(crate::open_vector(&url, &small).unwrap().layers[0].features.len(), 401);
            counts.push(served.requests.load(Ordering::SeqCst) - before);
        }
        assert_eq!(counts[0], counts[1], "the same read, the same requests");
        assert!(counts[0] > 2, "read by range: {counts:?}");
        crate::http::clear_cache();
        let before = served.requests.load(Ordering::SeqCst);
        *served.change_at.lock().unwrap() = Some((before + counts[0], "W/\"2\"".to_string()));
        let error = crate::open_vector(&url, &small).unwrap_err();
        assert!(error.to_string().contains("changed while it was being read"), "{error}");
        // The rows streamed in batches, as a conversion reads them.
        let streamed = || {
            let mut rows = 0;
            for reader in open_layers(&url, &Default::default(), 1000)? {
                rows += reader.read_all()?.features.len();
            }
            crate::Result::Ok(rows)
        };
        crate::http::clear_cache();
        let before = served.requests.load(Ordering::SeqCst);
        assert_eq!(streamed().unwrap(), 20_000);
        let count = served.requests.load(Ordering::SeqCst) - before;
        assert!(count > 2, "read by range: {count}");
        crate::http::clear_cache();
        let before = served.requests.load(Ordering::SeqCst);
        *served.change_at.lock().unwrap() = Some((before + count, "W/\"3\"".to_string()));
        let error = streamed().unwrap_err();
        assert!(error.to_string().contains("changed while it was being read"), "{error}");
        // Opened again after the change, as for the next layer: not a file of another format.
        crate::http::clear_cache();
        let (mut reader, http) = open_remote_gpkg(&crate::http::Remote::Url(url.clone())).unwrap();
        *served.change_at.lock().unwrap() = Some((0, "W/\"4\"".to_string()));
        std::io::Seek::seek(&mut reader, std::io::SeekFrom::End(-1)).unwrap();
        std::io::Read::read_exact(&mut reader, &mut [0]).unwrap();
        let error = sqlite::FileDb::open_remote_with(reader, &http, None, true).err().unwrap();
        assert!(error.to_string().contains("changed while it was being read"), "{error:?}");
    });
    let (base, seen) = crate::http::test_server(bytes);
    let url = format!("{base}/points.gpkg?sig=a/y");
    crate::http::clear_cache();
    let by_stem = VectorOpenOptions { layers: vec!["points".to_string()], ..small.clone() };
    assert_eq!(crate::open_vector(&url, &by_stem).unwrap().layers[0].features.len(), 401);
    let ranges = std::mem::take(&mut *seen.lock().unwrap());
    assert!(ranges.iter().all(Option::is_some) && ranges.len() <= 40, "read by range: {ranges:?}");
    let by_query = VectorOpenOptions { layers: vec!["y".to_string()], ..small };
    assert!(crate::open_vector(&url, &by_query).is_err(), "the query's last segment is not the file's name");
}

/// Moves each interior page that sits above leaves to the place of its last leaf (and the leaf to
/// its place), so that interior pages lie among the leaves, as a table written row by row has
/// them (the writer here puts them after all the leaves). The b-trees' pointers follow the pages.
#[cfg(all(remote, feature = "sqlite"))]
fn interleave_interior_pages(bytes: &mut [u8]) {
    const PAGE: usize = 4096;
    let pages = bytes.len() / PAGE;
    let children = |bytes: &[u8], n: usize| -> Vec<usize> {
        let page = &bytes[(n - 1) * PAGE..n * PAGE];
        let cells = u16::from_be_bytes([page[3], page[4]]) as usize;
        let mut out: Vec<usize> = (0..cells)
            .map(|c| {
                let at = u16::from_be_bytes([page[12 + 2 * c], page[13 + 2 * c]]) as usize;
                u32::from_be_bytes(page[at..at + 4].try_into().unwrap()) as usize
            })
            .collect();
        out.push(u32::from_be_bytes(page[8..12].try_into().unwrap()) as usize);
        out
    };
    let kind = |bytes: &[u8], n: usize| bytes[(n - 1) * PAGE + if n == 1 { 100 } else { 0 }];
    let interior: Vec<usize> = (2..=pages).filter(|&n| kind(bytes, n) == 0x05).collect();
    for p in interior {
        let below = children(bytes, p);
        let q = *below.last().unwrap();
        // Only an interior page above leaves moves; a root stays where the schema names it.
        if kind(bytes, q) != 0x0d || !(2..=pages).any(|n| n != p && kind(bytes, n) == 0x05 && children(bytes, n).contains(&p)) {
            continue;
        }
        let interiors: Vec<usize> = (2..=pages).filter(|&n| kind(bytes, n) == 0x05).collect();
        for n in interiors {
            let page = &mut bytes[(n - 1) * PAGE..n * PAGE];
            let cells = u16::from_be_bytes([page[3], page[4]]) as usize;
            let mut slots: Vec<usize> = (0..cells).map(|c| u16::from_be_bytes([page[12 + 2 * c], page[13 + 2 * c]]) as usize).collect();
            slots.push(8);
            for at in slots {
                let child = u32::from_be_bytes(page[at..at + 4].try_into().unwrap()) as usize;
                if child == p || child == q {
                    page[at..at + 4].copy_from_slice(&((p + q - child) as u32).to_be_bytes());
                }
            }
        }
        let (a, b) = ((p - 1) * PAGE, (q - 1) * PAGE);
        for i in 0..PAGE {
            bytes.swap(a + i, b + i);
        }
    }
}

/// Two layers, the first of many windows (a prefetch's pages at a time) under a root and interior
/// pages: a row to a page, some with overflow pages; and a third of rows that each take 5 pages,
/// with `long_rows`. Returns the file as the writer lays it out, and with its interior pages among
/// the leaves.
#[cfg(all(remote, feature = "sqlite"))]
fn windowed_geopackage(long_rows: bool) -> (Vec<u8>, Vec<u8>) {
    let rows = |name: &str, n: i64, pad: fn(i64) -> usize| {
        let mut layer = Layer::new(name);
        layer.add_field(FieldDef::new("name", FieldType::Text));
        for i in 0..n {
            layer.push(Feature {
                fid: i as u64,
                geometry: Some(Geometry::point(i as f64, 0.0)),
                attributes: vec![FieldValue::Text(format!("row {i} {}", "x".repeat(pad(i))))],
            });
        }
        layer
    };
    // The first layer has an overflowing row in 50.
    let mut layers = vec![rows("first", 3000, |i| if i % 50 == 0 { 9000 } else { 3000 }), rows("second", 10, |_| 3000)];
    if long_rows {
        layers.push(rows("third", 300, |_| 20_000));
    }
    let ordered = crate::drivers::vector::geopackage::to_bytes(&layers).unwrap();
    let mut interleaved = ordered.clone();
    interleave_interior_pages(&mut interleaved);
    (ordered, interleaved)
}

/// The sizes of the requests a test server saw since the last call.
#[cfg(all(remote, feature = "sqlite"))]
fn request_sizes(seen: &std::sync::Mutex<Vec<Option<String>>>, size: usize) -> Vec<usize> {
    std::mem::take(&mut *seen.lock().unwrap())
        .iter()
        .map(|r| {
            let (a, b) = r.as_deref().expect("a range request").strip_prefix("bytes=").unwrap().split_once('-').unwrap();
            b.parse::<usize>().unwrap().min(size - 1) + 1 - a.parse::<usize>().unwrap()
        })
        .collect()
}

/// A scan of a table of many windows with interior pages among its leaves reads the same rows as
/// the local read, with the default cache, a small one and one thread.
#[cfg(all(remote, feature = "sqlite"))]
#[test]
fn remote_geopackage_scan_of_many_windows_reads_the_rows_of_the_local_read() {
    let _guard = crate::http::cache_test_guard();
    let (ordered, interleaved) = windowed_geopackage(true);
    let size = interleaved.len();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("ordered.gpkg").to_string_lossy().into_owned();
    std::fs::write(&local, &ordered).unwrap();
    let (base, seen) = crate::http::test_server(interleaved);
    let url = format!("{base}/windows.gpkg");
    for (cache, threads) in [("1048576", 8), ("65536", 8), ("1048576", 1)] {
        crate::config::with_options(&[("TERRIO_HTTP_CACHE_SIZE", cache)], || {
            crate::par::with_thread_limit(threads, || {
                crate::http::clear_cache();
                let want = open_layers(&local, &Default::default(), 1000).unwrap();
                let got = open_layers(&url, &Default::default(), 1000).unwrap();
                request_sizes(&seen, size);
                for (want, got) in want.into_iter().zip(got) {
                    same_features(&want.read_all().unwrap(), &got.read_all().unwrap());
                }
                let bytes: usize = request_sizes(&seen, size).iter().sum();
                assert!(bytes < size + size / 4, "a scan with a cache of {cache} bytes fetched {bytes} of {size} bytes");
            });
        });
    }
}

/// A window that fails to download ahead of the rows being read ends the read with the error, as
/// reading it when its turn came does; a read that stops early fetches no more than its first
/// window, and stops cleanly.
#[cfg(all(remote, feature = "sqlite"))]
#[test]
fn remote_geopackage_scan_reports_a_failing_window_and_stops_early() {
    let _guard = crate::http::cache_test_guard();
    let (_, interleaved) = windowed_geopackage(false);
    let size = interleaved.len();
    crate::config::with_options(&[("TERRIO_HTTP_CACHE_SIZE", "1048576")], || {
        // The second half of the file fails once the file is open.
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fails = armed.clone();
        let (base, _) = crate::http::test_server_failing(interleaved.clone(), move |first, _| {
            fails.load(std::sync::atomic::Ordering::SeqCst) && first >= size / 2
        });
        crate::http::clear_cache();
        let mut layers = open_layers(&format!("{base}/windows.gpkg"), &Default::default(), 100).unwrap();
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let error = layers.remove(0).read_all().unwrap_err().to_string();
        assert!(error.contains("503"), "{error}");
        // Reading two rows and dropping the reader leaves the first window alone.
        let (base, seen) = crate::http::test_server(interleaved);
        crate::http::clear_cache();
        let mut layers = open_layers(&format!("{base}/windows.gpkg"), &Default::default(), 100).unwrap();
        request_sizes(&seen, size);
        let rows: Vec<_> = layers.remove(0).take(2).collect::<Result<_>>().unwrap();
        assert_eq!(rows.len(), 2);
        let bytes: usize = request_sizes(&seen, size).iter().sum();
        assert!(bytes <= 1 << 20, "two rows fetched {bytes} bytes");
    });
}

/// A page that fails to download ahead of the rows being read (past the page of the window being
/// read, in the pages fetched with it for the next window) does not hide the rows before it: they
/// are delivered, then the read ends with the error.
#[cfg(all(remote, feature = "sqlite"))]
#[test]
fn remote_geopackage_scan_delivers_the_rows_before_a_failing_page() {
    let _guard = crate::http::cache_test_guard();
    let (_, interleaved) = windowed_geopackage(false);
    let size = interleaved.len();
    let fail_from = size * 2 / 3;
    crate::config::with_options(&[("TERRIO_HTTP_CACHE_SIZE", "1048576")], || {
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fails = armed.clone();
        // A request that reaches the last third of the file fails, but for the end of the file,
        // where the tables' root pages lie.
        let (base, _) = crate::http::test_server_failing(interleaved, move |first, last| {
            fails.load(std::sync::atomic::Ordering::SeqCst) && last >= fail_from && first < size - size / 32
        });
        crate::http::clear_cache();
        let mut layers = open_layers(&format!("{base}/windows.gpkg"), &Default::default(), 100).unwrap();
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let (mut rows, mut error) = (0, String::new());
        for feature in layers.remove(0) {
            match feature {
                Ok(_) => rows += 1,
                Err(e) => {
                    error = e.to_string();
                    break;
                }
            }
        }
        assert!(error.contains("503"), "{error}");
        // Before the failing page of the third window: as many rows as the leaves before the
        // page that the pages fetched ahead start at (1501 here).
        assert!(rows >= 1400, "{rows} rows delivered before the error");
    });
}

/// Zeroes every `YYYY-MM-DDTHH:MM:SS.000Z` in `bytes`, such as a GeoPackage's `last_change`, and
/// counts them. The text keeps its length, so the files' layouts still compare byte for byte. The
/// shape is what `geopackage::now` writes: whole seconds, `.000Z`.
pub(crate) fn blank_timestamps(bytes: &mut [u8]) -> usize {
    const SHAPE: &[u8; 24] = b"dddd-dd-ddTdd:dd:dd.000Z";
    let fits = |w: &[u8]| w.iter().zip(SHAPE).all(|(b, s)| if *s == b'd' { b.is_ascii_digit() } else { b == s });
    let (mut i, mut found) = (0, 0);
    while i + SHAPE.len() <= bytes.len() {
        if fits(&bytes[i..i + SHAPE.len()]) {
            bytes[i..i + SHAPE.len()].fill(0);
            i += SHAPE.len();
            found += 1;
        } else {
            i += 1;
        }
    }
    found
}

/// A remote FlatGeobuf converts as a stream from one local copy of its header and features, to
/// outputs that profile the layer first (a second pass over the copy) and to those that do not:
/// its first bytes, then its features in one request, never its spatial index; the output is the
/// local file's.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_converts_as_a_stream_without_its_index() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    // Indexed: every feature has a geometry.
    let mut layer = sample(4000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    let data_start = fgb::header_len(&bytes).unwrap() as u64 + header.index_size;
    assert!(header.index_size > 0 && data_start > 16_384, "an index past the first request: {data_start}");
    let (base, seen) = crate::http::test_server(bytes.clone());
    // GeoPackage output needs `sqlite`; a query string after the file name keeps the route.
    let outputs = ["gpkg", "csv", "geojsonl", "fgb"].into_iter().filter(|&e| e != "gpkg" || cfg!(feature = "sqlite"));
    for (k, ext) in outputs.enumerate() {
        let url = if k % 2 == 1 { format!("{base}/{k}/cut.fgb?token=a%2Fb") } else { format!("{base}/{k}/cut.fgb") };
        let (want, got) = (dir.path().join(format!("local.{ext}")), dir.path().join(format!("url.{ext}")));
        assert!(can_convert_stream(&url, got.to_str().unwrap(), &Default::default()), "{ext}");
        convert(&local, want.to_str().unwrap(), &Default::default()).unwrap();
        convert(&url, got.to_str().unwrap(), &Default::default()).unwrap();
        // A GeoPackage records when it was written (`last_change`, to the second): two
        // conversions on either side of a second differ there and nowhere else.
        let read = |path: &std::path::Path| {
            let mut data = std::fs::read(path).unwrap();
            if ext == "gpkg" {
                assert!(blank_timestamps(&mut data) > 0, "no last_change in {}", path.display());
            }
            data
        };
        assert_eq!(read(&want), read(&got), "{ext}");
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(ranges, [Some("bytes=0-16383".to_string()), Some(format!("bytes={data_start}-{}", bytes.len() - 1))], "{ext}");
    }
    // A spatial filter keeps the route that reads the index nodes and the features found.
    let filtered = ConvertOptions {
        open: VectorOpenOptions { spatial_filter: Some((-100.0, -20.0, -90.0, 50.0)), ..Default::default() },
        ..Default::default()
    };
    assert!(!can_convert_stream(&format!("{base}/cut.fgb"), dir.path().join("f.geojsonl").to_str().unwrap(), &filtered));
    // `--spat` (the translator's filter, as the CLI and Python set it for FlatGeobuf) on a file with
    // an index reads the index nodes on the way and the features found, not the file: the local
    // file's filtered output, from fewer bytes than the file and none of its data section at once.
    let fetched = |ranges: &[Option<String>], len: usize| -> usize {
        ranges
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                b.parse::<usize>().unwrap().min(len - 1) + 1 - a.parse::<usize>().unwrap()
            })
            .sum()
    };
    let spat = ConvertOptions {
        translate: VectorTranslateOptions { spatial_filter: Some((-100.0, -20.0, -90.0, 50.0)), ..Default::default() },
        ..Default::default()
    };
    let url = format!("{base}/spat/cut.fgb");
    for ext in ["geojsonl", "fgb"] {
        let (want, got) = (dir.path().join(format!("spat-local.{ext}")), dir.path().join(format!("spat-url.{ext}")));
        assert!(can_convert_stream(&url, got.to_str().unwrap(), &spat));
        convert(&local, want.to_str().unwrap(), &spat).unwrap();
        convert(&url, got.to_str().unwrap(), &spat).unwrap();
        let (want, got) = (std::fs::read(want).unwrap(), std::fs::read(got).unwrap());
        assert_eq!(want, got, "{ext}");
        if ext == "geojsonl" {
            let kept = want.iter().filter(|&&b| b == b'\n').count();
            assert!(kept > 0 && kept < 4000, "the filter kept {kept} features");
        }
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        let read = fetched(&ranges, bytes.len());
        assert!(read * 4 < bytes.len() * 3, "{ext}: a filtered conversion fetched {read} of {} bytes", bytes.len());
        assert!(ranges.len() <= 12, "{ext}: {} requests", ranges.len());
        assert!(!ranges.contains(&Some(format!("bytes={data_start}-{}", bytes.len() - 1))), "{ext}: the data section was copied");
    }
    // Without an index the filter is applied to the streamed copy, as to a conversion that is not
    // filtered: the file in full, and the local file's filtered output.
    let plain = dir.path().join("plain.fgb").to_string_lossy().into_owned();
    let mut layer = sample(4000);
    layer.features.last_mut().unwrap().geometry = None;
    crate::write_vector(&[layer], &plain, &Default::default()).unwrap();
    let plain_bytes = std::fs::read(&plain).unwrap();
    assert_eq!(fgb::parse_header(&plain_bytes).unwrap().1.index_size, 0);
    let (plain_base, plain_seen) = crate::http::test_server(plain_bytes.clone());
    let (want, got) = (dir.path().join("plain-local.geojsonl"), dir.path().join("plain-url.geojsonl"));
    convert(&plain, want.to_str().unwrap(), &spat).unwrap();
    convert(&format!("{plain_base}/plain.fgb"), got.to_str().unwrap(), &spat).unwrap();
    assert_eq!(std::fs::read(want).unwrap(), std::fs::read(got).unwrap());
    let ranges = std::mem::take(&mut *plain_seen.lock().unwrap());
    assert!(ranges.len() <= 4 && fetched(&ranges, plain_bytes.len()) <= plain_bytes.len() + 16_384, "{ranges:?}");
    // A file the allowed drivers refuse is not downloaded.
    crate::config::push_scope(std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()))]));
    let refused = convert(&format!("{base}/refused/cut.fgb"), dir.path().join("refused.geojsonl").to_str().unwrap(), &Default::default());
    crate::config::pop_scope();
    let err = refused.unwrap_err().to_string();
    assert!(err.to_lowercase().contains("flatgeobuf driver is not allowed"), "{err}");
    assert!(seen.lock().unwrap().is_empty(), "the refused file was requested");
    // Nor is it when the conversion is filtered, which would read its index: a file named for no
    // driver costs the requests of its unfiltered conversion (the bytes that show it is
    // FlatGeobuf), and a `.fgb` URL none.
    for (name, options, requests) in
        [("refused-spat/cut.fgb", &spat, 0), ("refused-spat/key", &spat, 1), ("refused-plain/key", &Default::default(), 1)]
    {
        crate::config::push_scope(std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()))]));
        let refused = convert(&format!("{base}/{name}"), dir.path().join("refused-spat.geojsonl").to_str().unwrap(), options);
        crate::config::pop_scope();
        let err = refused.unwrap_err().to_string();
        assert!(err.to_lowercase().contains("flatgeobuf driver is not allowed"), "{name}: {err}");
        let seen_now = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(seen_now.len(), requests, "{name}: {seen_now:?}");
    }
}

/// A filter over a dense cluster of a file whose extent is large selects a small share of its area
/// and most of its features: the index route is taken only when the features found, by their sizes
/// in the file, fit the limit (lowered here); otherwise the streamed copy is read. The output is the
/// local file's either way.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_convert_reads_a_dense_cluster_from_the_copy_over_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("dense.fgb").to_string_lossy().into_owned();
    let mut layer = sample(12_000);
    layer.features.retain(|f| f.geometry.is_some());
    let n = layer.features.len();
    for (k, f) in layer.features.iter_mut().enumerate() {
        f.geometry = Some(if k + 1 == n { Geometry::point(1.0e6, 1.0e6) } else { Geometry::point(k as f64 * 1e-4, 40.0) });
    }
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    let data_start = fgb::header_len(&bytes).unwrap() as u64 + header.index_size;
    let (base, seen) = crate::http::test_server(bytes.clone());
    let options = ConvertOptions {
        translate: VectorTranslateOptions { spatial_filter: Some((-1.0, 39.0, 2.0, 41.0)), ..Default::default() },
        ..Default::default()
    };
    let want = dir.path().join("dense-local.geojsonl");
    convert(&local, want.to_str().unwrap(), &options).unwrap();
    let want = std::fs::read(want).unwrap();
    assert!(want.iter().filter(|&&b| b == b'\n').count() > 1000);
    let copy = Some(format!("bytes={data_start}-{}", bytes.len() - 1));
    for (limit, copied) in [(None, false), (Some(20_000), true)] {
        crate::drivers::vector::flatgeobuf::INDEX_READ_LIMIT.set(limit);
        let got = dir.path().join(format!("dense-url-{copied}.geojsonl"));
        let url = format!("{base}/{copied}/dense.fgb");
        let done = convert(&url, got.to_str().unwrap(), &options);
        crate::drivers::vector::flatgeobuf::INDEX_READ_LIMIT.set(None);
        done.unwrap();
        assert_eq!(want, std::fs::read(got).unwrap(), "{copied}");
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(ranges.contains(&copy), copied, "{limit:?}: {ranges:?}");
        // Over the limit the search stops before it has read the cluster's leaf nodes, so what it
        // holds does not grow with the cluster; under it, the leaf nodes are read whole.
        let index_bytes: u64 = ranges
            .iter()
            .flatten()
            .filter(|r| Some(*r) != copy.as_ref())
            .filter_map(|r| {
                let (from, to) = r.strip_prefix("bytes=")?.split_once('-')?;
                Some(to.parse::<u64>().ok()? + 1 - from.parse::<u64>().ok()?)
            })
            .sum();
        assert_eq!(index_bytes >= header.features_count * 40, !copied, "{limit:?}: {index_bytes} bytes requested besides the copy");
    }
}

/// A reader's spatial filter and a wider translator's filter on a remote FlatGeobuf both apply, as
/// they do to the local file: the narrower one decides.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_convert_applies_the_readers_filter_inside_the_translators() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(4000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let (base, _) = crate::http::test_server(std::fs::read(&local).unwrap());
    let options = ConvertOptions {
        open: VectorOpenOptions { spatial_filter: Some((-100.0, -20.0, -95.0, 50.0)), ..Default::default() },
        translate: VectorTranslateOptions { spatial_filter: Some((-100.0, -20.0, -50.0, 50.0)), ..Default::default() },
        ..Default::default()
    };
    let (want, got) = (dir.path().join("both-local.geojsonl"), dir.path().join("both-url.geojsonl"));
    convert(&local, want.to_str().unwrap(), &options).unwrap();
    convert(&format!("{base}/cut.fgb"), got.to_str().unwrap(), &options).unwrap();
    let (want, got) = (std::fs::read(want).unwrap(), std::fs::read(got).unwrap());
    assert!(!want.is_empty());
    assert_eq!(want, got);
}

/// A FlatGeobuf whose header names its layer `layer` (the placeholder its file's stem replaces) is
/// selected by that name or by the stem, read as a stream from a URL as from a local file, as
/// `open_vector` selects it.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn a_placeholder_layer_name_selects_a_streamed_flatgeobuf() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(10);
    layer.name = "layer".into();
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let (base, _) = crate::http::test_server(std::fs::read(&local).unwrap());
    for path in [local.clone(), format!("{base}/cut.fgb")] {
        for name in ["layer", "cut"] {
            let options = VectorOpenOptions { layers: vec![name.into()], ..Default::default() };
            let eager = crate::open_vector(&path, &options).unwrap();
            let streamed = open_layers(&path, &options, 100).unwrap_or_else(|e| panic!("{path} {name}: {e}"));
            assert_eq!(streamed[0].layer().name, eager.layers[0].name, "{path} {name}");
        }
    }
}

/// A feature service's URL whose path ends in `.fgb` (OGC API - Features, WFS, an ArcGIS query) is
/// left to its service driver, not copied as a FlatGeobuf file.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn feature_service_urls_named_fgb_are_not_copied() {
    let open = VectorOpenOptions::default();
    assert!(remote_flatgeobuf("https://example.invalid/data/cut.fgb", &open));
    for url in [
        "OAPIF:https://example.invalid/collections/cut.fgb",
        "WFS:https://example.invalid/wfs/cut.fgb",
        "https://example.invalid/wfs/cut.fgb?service=WFS&request=GetCapabilities",
        "https://example.invalid/wfs/cut.fgb?request=GetFeature&typeName=cut",
        "https://example.invalid/FeatureServer/0/cut.fgb?f=json",
        "https://example.invalid/FeatureServer/0/cut.fgb?resultRecordCount=10",
    ] {
        assert!(!remote_flatgeobuf(url, &open), "{url}");
    }
}

/// A remote FlatGeobuf opened as a stream without a spatial filter is read from one local copy of
/// its header and features, never its spatial index, and gives the local file's features, layer
/// name and skip/max. With a spatial filter it keeps the route that reads the index nodes and the
/// features found. A file the allowed drivers refuse is not requested.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_opens_as_a_stream_without_its_index() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(4000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    let data_start = fgb::header_len(&bytes).unwrap() as u64 + header.index_size;
    assert!(header.index_size > 0 && data_start > 16_384, "an index past the first request: {data_start}");
    let (base, seen) = crate::http::test_server(bytes.clone());
    let read = |path: &str, options: &VectorOpenOptions| {
        let readers = open_layers(path, options, 100).unwrap();
        assert_eq!(readers.len(), 1);
        readers.into_iter().next().unwrap().read_all().unwrap()
    };
    let ranged = VectorOpenOptions { skip_features: 10, max_features: Some(500), ..Default::default() };
    for (k, options) in [VectorOpenOptions::default(), ranged].iter().enumerate() {
        let want = read(&local, options);
        let got = read(&format!("{base}/{k}/cut.fgb?token=a%2Fb"), options);
        assert_eq!((got.name.as_str(), got.features.len()), (want.name.as_str(), want.features.len()), "{k}");
        same_content(&got, &want);
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(ranges, [Some("bytes=0-16383".to_string()), Some(format!("bytes={data_start}-{}", bytes.len() - 1))], "{k}");
    }
    // A spatial filter reads the index by range: no request for the whole data section.
    let filtered = VectorOpenOptions { spatial_filter: Some((-100.0, -20.0, -90.0, 50.0)), ..Default::default() };
    let want = read(&local, &filtered);
    let got = read(&format!("{base}/f/cut.fgb"), &filtered);
    same_content(&got, &want);
    assert!(!want.features.is_empty() && want.features.len() < 4000, "the filter kept {}", want.features.len());
    let ranges = std::mem::take(&mut *seen.lock().unwrap());
    assert!(!ranges.contains(&Some(format!("bytes={data_start}-{}", bytes.len() - 1))), "{ranges:?}");
    // A file the allowed drivers refuse is not downloaded.
    crate::config::push_scope(std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()))]));
    let refused = open_layers(&format!("{base}/refused/cut.fgb"), &Default::default(), 100).map(|_| ());
    crate::config::pop_scope();
    let err = refused.unwrap_err().to_string();
    assert!(err.to_lowercase().contains("flatgeobuf driver is not allowed"), "{err}");
    assert!(seen.lock().unwrap().is_empty(), "the refused file was requested");
}

/// A spatial filter that contains the extent in a remote FlatGeobuf's header keeps every feature
/// that has a geometry, so the file is read from one copy of its features, never its index, and
/// gives the local file's features as `open_vector`, a stream and a conversion; a filter just
/// inside the extent still reads through the index.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_filter_containing_the_extent_skips_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(4000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    let data_start = fgb::header_len(&bytes).unwrap() as u64 + header.index_size;
    assert!(header.index_size > 0 && data_start > 16_384, "an index past the first request: {data_start}");
    let [x0, y0, x1, y1] = fgb::PreparedIndex::open(&mut std::io::Cursor::new(&bytes), bytes.len() as u64).unwrap().info.extent.unwrap();
    let (base, seen) = crate::http::test_server(bytes.clone());
    let stream = |path: &str, options: &VectorOpenOptions| {
        let readers = open_layers(path, options, 100).unwrap();
        assert_eq!(readers.len(), 1);
        readers.into_iter().next().unwrap().read_all().unwrap()
    };
    let covering = VectorOpenOptions { spatial_filter: Some((x0, y0, x1, y1)), ..Default::default() };
    let larger = VectorOpenOptions { spatial_filter: Some((x1 + 1.0, y1 + 1.0, x0 - 1.0, y0 - 1.0)), ..Default::default() };
    let inside = VectorOpenOptions { spatial_filter: Some((x0 + 1e-6, y0, x1, y1)), ..Default::default() };
    let whole = crate::open_vector(&local, &Default::default()).unwrap().layers.remove(0);
    assert_eq!(whole.features.len(), 3000);
    // Whether a request, other than the first one for the header's bytes, touches the index.
    let header_len = fgb::header_len(&bytes).unwrap() as u64;
    let first_index_read = |ranges: &[Option<String>]| {
        ranges.iter().flatten().filter(|r| *r != "bytes=0-16383").any(|r| {
            let Some((a, b)) = r.strip_prefix("bytes=").and_then(|r| r.split_once('-')) else { return false };
            let (a, b) = (a.parse::<u64>().unwrap(), b.parse::<u64>().unwrap());
            a < data_start && b >= header_len
        })
    };
    for (k, options) in [covering.clone(), larger].iter().enumerate() {
        let want = crate::open_vector(&local, options).unwrap().layers.remove(0);
        same_content(&want, &whole);
        let url = format!("{base}/{k}/cut.fgb");
        seen.lock().unwrap().clear();
        same_content(&crate::open_vector(&url, options).unwrap().layers[0], &want);
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        assert!(!first_index_read(&ranges), "open_vector read the index: {ranges:?}");
        assert!(ranges.contains(&Some(format!("bytes={data_start}-{}", bytes.len() - 1))), "{ranges:?}");
        same_content(&stream(&url, options), &want);
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        assert!(!first_index_read(&ranges), "the stream read the index: {ranges:?}");
        let (expected, converted) = (dir.path().join("want.geojsonl"), dir.path().join("got.geojsonl"));
        let convert_options = ConvertOptions { open: options.clone(), ..Default::default() };
        convert(&local, expected.to_str().unwrap(), &convert_options).unwrap();
        convert(&url, converted.to_str().unwrap(), &convert_options).unwrap();
        assert_eq!(std::fs::read(expected).unwrap(), std::fs::read(converted).unwrap());
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        assert!(!first_index_read(&ranges), "the conversion read the index: {ranges:?}");
    }
    // A filter just inside the extent does not contain it: the index selects, and finds one
    // feature fewer.
    let want = crate::open_vector(&local, &inside).unwrap().layers.remove(0);
    assert_eq!(want.features.len(), whole.features.len() - 1);
    seen.lock().unwrap().clear();
    same_content(&crate::open_vector(&format!("{base}/inside/cut.fgb"), &inside).unwrap().layers[0], &want);
    let ranges = std::mem::take(&mut *seen.lock().unwrap());
    assert!(first_index_read(&ranges), "the index was not read: {ranges:?}");
    // The check that the filter does not contain the extent costs no request: the header is
    // fetched once, for the read that follows.
    assert_eq!(ranges.iter().filter(|r| r.as_deref() == Some("bytes=0-16383")).count(), 1, "{ranges:?}");
    seen.lock().unwrap().clear();
    same_content(&stream(&format!("{base}/inside/cut.fgb"), &inside), &want);
    let ranges = std::mem::take(&mut *seen.lock().unwrap());
    assert!(ranges.iter().filter(|r| r.as_deref() == Some("bytes=0-16383")).count() <= 1, "{ranges:?}");
    // Deciding the route leaves no header behind in the Z and M flags a caller collects.
    let declared = |options: &VectorOpenOptions| {
        crate::drivers::vector::flatgeobuf::with_declared_dims(|| stream(&format!("{base}/dims/cut.fgb"), options)).1
    };
    assert_eq!(declared(&covering), declared(&VectorOpenOptions::default()));
}

/// A remote FlatGeobuf at a URL named for no driver (an object key, or a signed URL without an
/// extension) is read as one named `.fgb` is: the same features, as a stream and as a conversion,
/// from the same requests, and by its index with a spatial filter. A file named for no driver that
/// is not FlatGeobuf is left to the readers that judged it before, and a refused driver is not
/// downloaded.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_without_an_extension_reads_as_one_named_fgb() {
    // Its requests count the cache's hits: other tests' small budgets must not evict its entries.
    let _cache = crate::http::cache_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(4000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (base, seen) = crate::http::test_server(bytes.clone());
    let read = |path: &str, options: &VectorOpenOptions| {
        let readers = open_layers(path, options, 100).unwrap();
        assert_eq!(readers.len(), 1);
        readers.into_iter().next().unwrap().read_all().unwrap()
    };
    let filtered = VectorOpenOptions { spatial_filter: Some((-100.0, -20.0, -90.0, 50.0)), ..Default::default() };
    for (k, options) in [VectorOpenOptions::default(), filtered.clone()].iter().enumerate() {
        let named = read(&format!("{base}/{k}/cut.fgb?token=a"), options);
        let named_ranges = std::mem::take(&mut *seen.lock().unwrap());
        for url in [format!("{base}/{k}/cut"), format!("{base}/{k}/cut?token=a"), format!("{base}/{k}/key.v2")] {
            let got = read(&url, options);
            assert_eq!(got.features.len(), named.features.len(), "{url}");
            same_content(&got, &named);
            let ranges = std::mem::take(&mut *seen.lock().unwrap());
            assert_eq!(ranges, named_ranges, "{url}");
        }
    }
    // Opened whole, and converted as a stream, as a file named `.fgb` is.
    let want = crate::open_vector(&local, &Default::default()).unwrap();
    for url in [format!("{base}/whole/cut"), format!("{base}/whole/cut?token=a")] {
        let got = crate::open_vector(&url, &Default::default()).unwrap();
        assert_eq!(got.layers[0].features.len(), want.layers[0].features.len(), "{url}");
        same_content(&got.layers[0], &want.layers[0]);
        let (expected, converted) = (dir.path().join("want.geojsonl"), dir.path().join("got.geojsonl"));
        assert!(can_convert_stream(&url, converted.to_str().unwrap(), &Default::default()), "{url}");
        convert(&local, expected.to_str().unwrap(), &Default::default()).unwrap();
        convert(&url, converted.to_str().unwrap(), &Default::default()).unwrap();
        assert_eq!(std::fs::read(expected).unwrap(), std::fs::read(converted).unwrap(), "{url}");
    }
    // Appending `.fgb` to `/key.v2` preserves the original `key` source-stem alias for layer selection.
    let by_stem = VectorOpenOptions { layers: vec!["key".into()], ..Default::default() };
    let stem_url = format!("{base}/stem/key.v2");
    assert_eq!(crate::open_vector(&stem_url, &by_stem).unwrap().layers[0].features.len(), want.layers[0].features.len());
    assert_eq!(read(&stem_url, &by_stem).features.len(), want.layers[0].features.len());
    let stem_out = dir.path().join("stem.geojsonl");
    let stem_convert = ConvertOptions { open: by_stem, ..Default::default() };
    convert(&stem_url, stem_out.to_str().unwrap(), &stem_convert).unwrap();
    assert!(!std::fs::read(&stem_out).unwrap().is_empty());

    // An unindexed unnamed remote FlatGeobuf still supports bbox reads via open_vector and open_layers.
    let unindexed_local = dir.path().join("unindexed.fgb").to_string_lossy().into_owned();
    let mut unindexed_layer = sample(200);
    unindexed_layer.features.last_mut().unwrap().geometry = None;
    crate::write_vector(&[unindexed_layer], &unindexed_local, &Default::default()).unwrap();
    let unindexed_bytes = std::fs::read(&unindexed_local).unwrap();
    assert_eq!(fgb::parse_header(&unindexed_bytes).unwrap().1.index_size, 0);
    let (unindexed_base, _) = crate::http::test_server(unindexed_bytes);
    let unindexed_want = crate::open_vector(&unindexed_local, &filtered).unwrap().layers.remove(0);
    let unindexed_url = format!("{unindexed_base}/no-ext");
    same_content(&crate::open_vector(&unindexed_url, &filtered).unwrap().layers[0], &unindexed_want);
    same_content(&read(&unindexed_url, &filtered), &unindexed_want);

    seen.lock().unwrap().clear();
    // A file that is not FlatGeobuf keeps the route its name gave it.
    let (other, _) = crate::http::test_server(b"not a vector format".to_vec());
    assert!(!remote_flatgeobuf(&format!("{other}/cut"), &Default::default()));
    // A file the allowed drivers refuse is requested for its first bytes only.
    crate::config::push_scope(std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()))]));
    let refused = open_layers(&format!("{base}/refused/cut"), &Default::default(), 100).map(|_| ());
    crate::config::pop_scope();
    let err = refused.unwrap_err().to_string();
    assert!(err.to_lowercase().contains("flatgeobuf driver is not allowed"), "{err}");
    let ranges = std::mem::take(&mut *seen.lock().unwrap());
    assert!(ranges.len() <= 1 && ranges.iter().all(|r| r.as_deref() == Some("bytes=0-16383")), "{ranges:?}");
}

/// A remote FlatGeobuf whose Arrow schema depends on the values (a date field, or GeoArrow
/// geometries) is downloaded once for the pass that chooses the schema and the stream, as the
/// requests of a plain one: its header, then its features, never its index; the batches are those
/// of the local file. A reader reopened for a profile reads the same copy.
#[cfg(all(remote, feature = "flatgeobuf", feature = "parquet"))]
#[test]
fn remote_flatgeobuf_arrow_stream_with_a_profile_downloads_once() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(4000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    let data_start = fgb::header_len(&bytes).unwrap() as u64 + header.index_size;
    assert!(header.index_size > 0 && data_start > 16_384, "an index past the first request: {data_start}");
    let (base, seen) = crate::http::test_server(bytes.clone());
    let once = [Some("bytes=0-16383".to_string()), Some(format!("bytes={data_start}-{}", bytes.len() - 1))];
    for (k, encoding) in [crate::arrow::GeometryEncoding::Wkb, crate::arrow::GeometryEncoding::GeoArrow].into_iter().enumerate() {
        let options = crate::arrow::ArrowWriteOptions { geometry_encoding: encoding, batch_size: 500, ..Default::default() };
        assert!(crate::arrow::ArrowEncoder::needs_profile(&sample(1), &options));
        let want = ArrowStream::open(&local, None, &Default::default(), &options).unwrap();
        let got = ArrowStream::open(&format!("{base}/{k}/cut.fgb"), None, &Default::default(), &options).unwrap();
        assert_eq!(got.schema(), want.schema(), "{k}");
        let (want, got): (Vec<_>, Vec<_>) = (want.map(|b| b.unwrap()).collect(), got.map(|b| b.unwrap()).collect());
        assert_eq!(got, want, "{k}");
        assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), once, "{k}");
    }
    // A reader reopened reads the copy again, from its first feature, without another request.
    let first = open_layers(&format!("{base}/r/cut.fgb"), &Default::default(), 100).unwrap().remove(0);
    let again = first.reopen().expect("a FlatGeobuf reader reopens").unwrap();
    assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), once);
    // And again from the reopened reader, still the same copy.
    let third = again.reopen().expect("a reader reading a copy reopens").unwrap();
    same_content(&again.read_all().unwrap(), &first.read_all().unwrap());
    same_content(&third.read_all().unwrap(), &open_layers(&local, &Default::default(), 100).unwrap().remove(0).read_all().unwrap());
    assert!(seen.lock().unwrap().is_empty());

    // Reopening a ranged reader even after consuming it still yields the original range. The
    // stream reads in place, so the reopened reader reads a copy: one more download, and none after.
    let ranged_opts = VectorOpenOptions { skip_features: 5, max_features: Some(20), ..Default::default() };
    let mut ranged = open_layers(&format!("{base}/range/cut.fgb"), &ranged_opts, 10).unwrap().remove(0);
    let first_pass = ranged.read_chunk(10).unwrap().unwrap();
    assert_eq!(first_pass.features.len(), 10);
    let reopened = ranged.reopen().expect("a ranged FlatGeobuf reader reopens").unwrap();
    let expected = open_layers(&local, &ranged_opts, 10).unwrap().remove(0).read_all().unwrap();
    same_content(&reopened.read_all().unwrap(), &expected);
    let ranges = std::mem::take(&mut *seen.lock().unwrap());
    let data = Some(format!("bytes={data_start}-{}", bytes.len() - 1));
    assert_eq!(ranges.iter().filter(|r| **r == data).count(), 2, "{ranges:?}");
    assert_eq!(ranges.len(), 3, "{ranges:?}");
}

/// A remote FlatGeobuf whose connection is reset partway through its features fails a conversion
/// (to outputs written as streams and to those written whole) with the transfer's error and leaves
/// no partial output behind, as the download that preceded the stream did; a stream fails with the
/// error too, whatever it had given.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_reset_mid_stream_fails_and_leaves_no_output() {
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(30_000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    let data_start = fgb::header_len(&bytes).unwrap() + header.index_size as usize;
    let cut = data_start + (600 << 10);
    assert!(bytes.len() > cut + (600 << 10));
    // Every request for the features is answered with their start, then the connection is closed.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range = v.trim().to_string();
                }
            }
            let (a, b) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
            let (a, b) = (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap().min(bytes.len() - 1));
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                b - a + 1,
                bytes.len()
            );
            let end = if a == data_start { cut } else { b + 1 };
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&bytes[a..end]);
        }
    });
    let options = [("GDAL_HTTP_MAX_RETRY", "1"), ("GDAL_HTTP_RETRY_DELAY", "0.001")];
    crate::config::with_options(&options, || {
        let outputs = ["gpkg", "csv", "geojsonl", "fgb", "shp"].into_iter().filter(|&e| e != "gpkg" || cfg!(feature = "sqlite"));
        for (k, ext) in outputs.enumerate() {
            let url = format!("{base}/{k}/cut.fgb");
            let dst = dir.path().join(format!("out.{ext}"));
            let converted = convert(&url, dst.to_str().unwrap(), &Default::default());
            assert!(converted.is_err(), "{ext}: a reset response converted");
            assert!(!dst.exists(), "{ext}: a partial output was left");
        }
        let url = format!("{base}/stream/cut.fgb");
        let mut reader = open_layers(&url, &Default::default(), 100).unwrap().remove(0);
        let failed = std::iter::from_fn(|| reader.read_chunk(100).transpose()).find_map(Result::err);
        assert!(failed.is_some(), "a reset response streamed to its end");
    });
}

/// A remote FlatGeobuf cut short, within its index or right after it, is an error, not an empty or
/// short layer: the header declares an index the file does not hold, or features it does not.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_cut_short_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(4000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    let data_start = fgb::header_len(&bytes).unwrap() + header.index_size as usize;
    assert!(header.index_size > 0 && header.features_count > 0);
    for (k, len) in [data_start - 100, data_start, data_start + 1000].into_iter().enumerate() {
        let (base, _) = crate::http::test_server(bytes[..len].to_vec());
        let read = open_layers(&format!("{base}/{k}/cut.fgb"), &Default::default(), 100).and_then(|mut r| r.remove(0).read_all());
        assert!(read.is_err(), "{len} of {} bytes read without an error", bytes.len());
    }
}

/// A remote FlatGeobuf read without a bbox gives its first batch while its features are still
/// arriving: a server that holds the rest of the response back until the batch is read is not
/// waited for, the batch is the local file's, and the stream then ends with the same features. The
/// requests are the header's first bytes, then one for the features, made with the first batch.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_stream_gives_its_first_batch_before_the_download_ends() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("cut.fgb").to_string_lossy().into_owned();
    let mut layer = sample(30_000);
    layer.features.retain(|f| f.geometry.is_some());
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    let data_start = fgb::header_len(&bytes).unwrap() + header.index_size as usize;
    let sent_at_pause = 512 << 10;
    assert!(bytes.len() > data_start + 2 * sent_at_pause, "{} bytes", bytes.len());

    // Answers ranges; the one for the features stops after `sent_at_pause` bytes until `release`.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (release, timed_out, sent) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let (served, flags, count, log) = (bytes.clone(), (release.clone(), timed_out.clone()), sent.clone(), requests.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range = v.trim().to_string();
                }
            }
            log.lock().unwrap().push(range.clone());
            let (a, b) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
            let (a, b) = (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap().min(served.len() - 1));
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                b - a + 1,
                served.len()
            );
            let body = served[a..=b].to_vec();
            let (flags, count) = (flags.clone(), count.clone());
            std::thread::spawn(move || {
                let _ = stream.write_all(head.as_bytes());
                let first = if a == data_start { body.len().min(sent_at_pause) } else { body.len() };
                // Counted before it is sent, so that a client that has the bytes sees the count.
                if a == data_start {
                    count.fetch_add(first, Ordering::SeqCst);
                }
                let _ = stream.write_all(&body[..first]);
                if a == data_start {
                    let waited = std::time::Instant::now();
                    while !flags.0.load(Ordering::SeqCst) && waited.elapsed() < Duration::from_secs(10) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    flags.1.store(!flags.0.load(Ordering::SeqCst), Ordering::SeqCst);
                    count.fetch_add(body.len() - first, Ordering::SeqCst);
                    let _ = stream.write_all(&body[first..]);
                }
            });
        }
    });

    // Opened and dropped unread: the first bytes only, no request for the features.
    drop(open_layers(&format!("{base}/unread.fgb"), &Default::default(), 100).unwrap());
    assert_eq!(std::mem::take(&mut *requests.lock().unwrap()), ["bytes=0-16383".to_string()]);

    let url = format!("{base}/cut.fgb");
    let mut reader = open_layers(&url, &Default::default(), 100).unwrap().remove(0);
    let first = reader.read_chunk(100).unwrap().unwrap();
    assert!(!release.load(Ordering::SeqCst) && !timed_out.load(Ordering::SeqCst), "the first batch waited for the download");
    assert_eq!(sent.load(Ordering::SeqCst), sent_at_pause, "the server held the rest back");
    let want = open_layers(&local, &Default::default(), 100).unwrap().remove(0).read_all().unwrap();
    assert_eq!(first.features.len(), 100);
    for (x, y) in first.features.iter().zip(&want.features) {
        assert_eq!((x.fid, &x.attributes, &x.geometry), (y.fid, &y.attributes, &y.geometry));
    }
    release.store(true, Ordering::SeqCst);
    let mut got = first;
    while let Some(chunk) = reader.read_chunk(100).unwrap() {
        got.features.extend(chunk.features);
    }
    same_content(&got, &want);
    assert_eq!(sent.load(Ordering::SeqCst), bytes.len() - data_start);
    assert_eq!(*requests.lock().unwrap(), ["bytes=0-16383".to_string(), format!("bytes={data_start}-{}", bytes.len() - 1)]);
}

/// A remote FlatGeobuf read for a bbox, through its index, whose Arrow schema depends on the values
/// is fetched once, even when the features found outgrow the block cache: the pass that chooses the
/// schema profiles the layer already read, as the stream's batches are those of the local file.
#[cfg(all(remote, feature = "flatgeobuf", feature = "parquet"))]
#[test]
fn remote_flatgeobuf_arrow_stream_with_a_bbox_and_a_profile_fetches_its_features_once() {
    // The cache must drop the blocks of the first read, as it does when the features outgrow it.
    let _cache = crate::http::cache_eviction_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("wide.fgb").to_string_lossy().into_owned();
    let mut layer = sample(3000);
    layer.features.retain(|f| f.geometry.is_some());
    for f in &mut layer.features {
        f.attributes[0] = FieldValue::Text("x".repeat(2000));
    }
    crate::write_vector(&[layer], &local, &Default::default()).unwrap();
    let bytes = std::fs::read(&local).unwrap();
    let size = bytes.len();
    let (base, seen) = crate::http::test_server(bytes);
    let options = VectorOpenOptions { spatial_filter: Some((-1000.0, -1000.0, 1000.0, 1000.0)), ..Default::default() };
    let arrow = crate::arrow::ArrowWriteOptions { batch_size: 500, ..Default::default() };
    assert!(crate::arrow::ArrowEncoder::needs_profile(&sample(1), &arrow));
    let want = ArrowStream::open(&local, None, &options, &arrow).unwrap();
    // The features found are over twice the cache, so a second read would fetch them again.
    let got = crate::config::with_options(&[("TERRIO_HTTP_CACHE_SIZE", "1048576")], || {
        ArrowStream::open(&format!("{base}/wide.fgb"), None, &options, &arrow).unwrap()
    });
    assert_eq!(got.schema(), want.schema());
    let (want, got): (Vec<_>, Vec<_>) = (want.map(|b| b.unwrap()).collect(), got.map(|b| b.unwrap()).collect());
    assert_eq!(got, want);
    let fetched: usize = seen
        .lock()
        .unwrap()
        .iter()
        .map(|r| {
            let (a, b) = r.as_deref().expect("a range request").strip_prefix("bytes=").unwrap().split_once('-').unwrap();
            b.parse::<usize>().unwrap().min(size - 1) + 1 - a.parse::<usize>().unwrap()
        })
        .sum();
    assert!(size > 4 << 20, "features over the cache: {size}");
    assert!(fetched < size + size / 4, "{fetched} bytes fetched for a {size}-byte file read once");
}

/// A remote FlatGeobuf whose header is longer than the first request, without an index, and one
/// that the first request holds whole, convert as streams, each byte fetched once.
#[cfg(all(remote, feature = "flatgeobuf"))]
#[test]
fn remote_flatgeobuf_streams_long_headers_and_small_files() {
    use crate::vector::schema::{DeclaredGeometry, DeclaredSchema};
    let dir = tempfile::tempdir().unwrap();
    let long = dir.path().join("long.fgb");
    let schema = DeclaredSchema {
        name: Some("long".into()),
        description: Some("d".repeat(40_000)),
        geometry: Some(DeclaredGeometry { kind: Some(crate::vector::GeometryType::Point), ..Default::default() }),
        ..Default::default()
    };
    let options = FlatGeobufWriteOptions { index: FlatGeobufIndex::Disabled, ..Default::default() };
    let mut w = FeatureWriter::create_flatgeobuf(long.to_str().unwrap(), &schema, &options).unwrap();
    let points: Vec<Feature> =
        (0..3000).map(|k| Feature { fid: k, geometry: Some(Geometry::point(k as f64, 1.0)), attributes: vec![] }).collect();
    w.write_features(&points).unwrap();
    w.finish().unwrap();
    let small = dir.path().join("small.fgb");
    crate::write_vector(&[sample(10)], small.to_str().unwrap(), &Default::default()).unwrap();
    for (path, header_longer, requests) in [(long, true, 3), (small, false, 1)] {
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(fgb::header_len(&bytes).unwrap() > 16_384, header_longer);
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let (base, seen) = crate::http::test_server(bytes.clone());
        let (want, got) = (dir.path().join(format!("{name}.local.geojsonl")), dir.path().join(format!("{name}.url.geojsonl")));
        let url = format!("{base}/{name}");
        assert!(can_convert_stream(&url, got.to_str().unwrap(), &Default::default()), "{name}");
        convert(path.to_str().unwrap(), want.to_str().unwrap(), &Default::default()).unwrap();
        convert(&url, got.to_str().unwrap(), &Default::default()).unwrap();
        assert_eq!(std::fs::read(want).unwrap(), std::fs::read(got).unwrap(), "{name}");
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        let fetched: usize = ranges
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                b.parse::<usize>().unwrap().min(bytes.len() - 1) + 1 - a.parse::<usize>().unwrap()
            })
            .sum();
        assert_eq!((ranges.len(), fetched), (requests, bytes.len()), "{name}: {ranges:?}");
    }
}

/// A GeoJSON, GeoJSON text sequence or CSV file at a URL is downloaded once, to a local copy that
/// its stream then reads, one pass for its fields and one for its features, whatever the output
/// (those that profile the layer read the copy a third time): the streams and the conversions
/// equal the local file's, and the file is downloaded once, in two requests at most (its first
/// bytes, then the rest; the first may come from the cache of an earlier read).
#[cfg(remote)]
#[test]
fn remote_text_files_stream_from_one_download() {
    let dir = tempfile::tempdir().unwrap();
    let mut layer = sample(4000);
    layer.features.retain(|f| f.geometry.is_some());
    let outputs = ["geojsonl", "csv", "fgb", "gpkg"].into_iter().filter(|&e| e != "gpkg" || cfg!(feature = "sqlite"));
    for (k, name) in ["pts.geojson", "pts.geojsonl", "pts.csv"].into_iter().enumerate() {
        let local = dir.path().join(name).to_string_lossy().into_owned();
        crate::write_vector(std::slice::from_ref(&layer), &local, &Default::default()).unwrap();
        let bytes = std::fs::read(&local).unwrap();
        let (base, seen) = crate::http::test_server(bytes.clone());
        // Requests and bytes since the last call.
        let fetched = || {
            let ranges = std::mem::take(&mut *seen.lock().unwrap());
            let total: usize = ranges
                .iter()
                .map(|r| {
                    let (a, b) = r.as_deref().expect("a range request").strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    b.parse::<usize>().unwrap().min(bytes.len() - 1) + 1 - a.parse::<usize>().unwrap()
                })
                .sum();
            (ranges.len(), total)
        };
        let want = open_layers(&local, &Default::default(), 700).unwrap().remove(0).read_all().unwrap();
        for (j, url) in [format!("{base}/{k}/{name}"), format!("{base}/{k}/signed/{name}?token=a%2Fb")].into_iter().enumerate() {
            let mut reader = open_layers(&url, &Default::default(), 700).unwrap().remove(0);
            assert_eq!(reader.layer().name, want.name);
            let mut got = schema_of(reader.layer());
            while let Some(chunk) = reader.read_chunk(300).unwrap() {
                assert!(chunk.features.len() <= 300);
                got.features.extend(chunk.features);
            }
            drop(reader);
            same_features(&want, &got);
            let (requests, total) = fetched();
            assert!(requests <= 2 && total <= bytes.len(), "{name}: {requests} requests for {total} of {} bytes", bytes.len());
            for ext in outputs.clone() {
                let (a, b) = (dir.path().join(format!("{name}.{j}.local.{ext}")), dir.path().join(format!("{name}.{j}.url.{ext}")));
                assert!(can_convert_stream(&url, b.to_str().unwrap(), &Default::default()), "{name} to {ext}");
                convert(&local, a.to_str().unwrap(), &Default::default()).unwrap();
                convert(&url, b.to_str().unwrap(), &Default::default()).unwrap();
                let read = |path: &std::path::Path| {
                    let mut data = std::fs::read(path).unwrap();
                    if ext == "gpkg" {
                        blank_timestamps(&mut data);
                    }
                    data
                };
                assert_eq!(read(&a), read(&b), "{name} to {ext}");
                let (requests, total) = fetched();
                assert!(requests <= 2 && total <= bytes.len(), "{name} to {ext}: {requests} requests for {total} of {} bytes", bytes.len());
            }
        }
    }
}

/// A `.geojson` URL whose document is a STAC item is read as before, as the footprints of its
/// items, not streamed as plain GeoJSON; so is one mentioning `stac_version` in a property.
#[cfg(remote)]
#[test]
fn remote_stac_documents_are_not_streamed_as_plain_geojson() {
    let item = |id: &str| {
        format!(
            r#"{{"type":"Feature","stac_version":"1.0.0","id":"{id}","geometry":{{"type":"Point","coordinates":[1,2]}},"bbox":[1,2,1,2],"properties":{{"datetime":"2024-01-01T00:00:00Z"}},"links":[],"assets":{{}}}}"#
        )
    };
    let collection = format!(r#"{{"type":"FeatureCollection","features":[{},{}]}}"#, item("a"), item("b"));
    let (base, _) = crate::http::test_server(collection.into_bytes());
    let url = format!("{base}/stac/items.geojson");
    let want = crate::open_vector(&url, &Default::default()).unwrap().into_resolved_layers().remove(0);
    let got = open_layers(&url, &Default::default(), 10).unwrap().remove(0).read_all().unwrap();
    assert_eq!(want.features.len(), 2);
    same_features(&want, &got);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.geojsonl").to_string_lossy().into_owned();
    convert(&url, &out, &Default::default()).unwrap();
    let converted = crate::open_vector(&out, &Default::default()).unwrap().into_resolved_layers().remove(0);
    let names = |l: &Layer| l.schema.fields().iter().map(|f| f.name.clone()).collect::<Vec<_>>();
    assert_eq!((converted.features.len(), names(&converted)), (2, names(&want)));

    // A collection has no features: its footprints are an empty layer, where plain GeoJSON reads
    // the document as one feature.
    let collection = r#"{"type":"Collection","stac_version":"1.0.0","id":"c","description":"d","license":"MIT","extent":{},"links":[]}"#;
    let (base, _) = crate::http::test_server(collection.as_bytes().to_vec());
    let url = format!("{base}/stac/collection.geojson");
    let want = crate::open_vector(&url, &Default::default()).unwrap().into_resolved_layers().remove(0);
    let got = open_layers(&url, &Default::default(), 10).unwrap().remove(0).read_all().unwrap();
    assert_eq!(want.features.len(), 0);
    same_features(&want, &got);

    // A root `stac_version` past the first request's bytes is found after the download.
    let plain = |i: usize| {
        format!(
            r#"{{"type":"Feature","geometry":{{"type":"Point","coordinates":[{i},2]}},"properties":{{"i":{i},"note":"{}"}}}}"#,
            "x".repeat(200)
        )
    };
    let late: Vec<String> = (0..200).map(plain).collect();
    let late = format!(r#"{{"type":"FeatureCollection","features":[{}],"stac_version":"1.0.0"}}"#, late.join(","));
    assert!(late.find("stac_version").unwrap() > 2 * crate::http::FIRST_READ as usize);
    let (base, _) = crate::http::test_server(late.into_bytes());
    let url = format!("{base}/late/items.geojson");
    let want = crate::open_vector(&url, &Default::default()).unwrap().into_resolved_layers().remove(0);
    let got = open_layers(&url, &Default::default(), 10).unwrap().remove(0).read_all().unwrap();
    assert_eq!(want.features.len(), 200);
    same_features(&want, &got);

    // So is one that names a STAC member with an escape.
    let escaped = r#"{"type":"Collection","stac\u005fversion":"1.0.0","id":"c","description":"d","license":"MIT","extent":{},"links":[]}"#;
    let (base, _) = crate::http::test_server(escaped.as_bytes().to_vec());
    let url = format!("{base}/escaped/collection.geojson");
    let want = crate::open_vector(&url, &Default::default()).unwrap().into_resolved_layers().remove(0);
    let got = open_layers(&url, &Default::default(), 10).unwrap().remove(0).read_all().unwrap();
    assert_eq!(want.features.len(), 0);
    same_features(&want, &got);

    // A document that names `stac_version` only in a value is read whole too, with the features a
    // stream gives.
    let plain = r#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},"properties":{"note":"stac_version"}}]}"#;
    let (base, _) = crate::http::test_server(plain.as_bytes().to_vec());
    let url = format!("{base}/plain/note.geojson");
    let want = crate::open_vector(&url, &Default::default()).unwrap().into_resolved_layers().remove(0);
    let got = open_layers(&url, &Default::default(), 10).unwrap().remove(0).read_all().unwrap();
    same_features(&want, &got);
}

/// A STAC `.geojson` URL costs one download, as it does for `open_vector`, whether it is read as a
/// stream or converted: the document is not fetched whole for a stream and again for its fallback.
#[cfg(remote)]
#[test]
fn remote_stac_documents_are_downloaded_once() {
    let item = |i: usize| {
        format!(
            r#"{{"type":"Feature","stac_version":"1.0.0","id":"item-{i}","geometry":{{"type":"Point","coordinates":[{i},2]}},"bbox":[{i},2,{i},2],"properties":{{"datetime":"2024-01-01T00:00:00Z","note":"{}"}},"links":[],"assets":{{}}}}"#,
            "x".repeat(200)
        )
    };
    let items: Vec<String> = (0..300).map(item).collect();
    let doc = format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, items.join(",")).into_bytes();
    assert!(doc.len() > 4 * crate::http::FIRST_READ as usize);
    let (base, seen) = crate::http::test_server(doc.clone());
    let fetched = || {
        let ranges = std::mem::take(&mut *seen.lock().unwrap());
        let total: usize = ranges
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().expect("a range request").strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                b.parse::<usize>().unwrap().min(doc.len() - 1) + 1 - a.parse::<usize>().unwrap()
            })
            .sum();
        (ranges.len(), total)
    };
    let dir = tempfile::tempdir().unwrap();
    // As `open_vector` reads it.
    let url = format!("{base}/open/items.geojson");
    let want = crate::open_vector(&url, &Default::default()).unwrap().into_resolved_layers().remove(0);
    let (requests, bytes) = fetched();
    assert_eq!(want.features.len(), 300);
    assert!(bytes <= doc.len(), "open_vector: {requests} requests, {bytes} of {} bytes", doc.len());
    let url = format!("{base}/stream/items.geojson");
    let got = open_layers(&url, &Default::default(), 100).unwrap().remove(0).read_all().unwrap();
    same_features(&want, &got);
    let (requests, bytes) = fetched();
    assert!(bytes <= doc.len(), "open_layers: {requests} requests, {bytes} of {} bytes", doc.len());
    let url = format!("{base}/convert/items.geojson");
    let out = dir.path().join("out.geojsonl").to_string_lossy().into_owned();
    convert(&url, &out, &Default::default()).unwrap();
    let (requests, bytes) = fetched();
    assert!(bytes <= doc.len(), "convert: {requests} requests, {bytes} of {} bytes", doc.len());
    assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 300);
}

/// An error that a streamed file gives after it is opened names the URL, not the temporary copy.
#[cfg(remote)]
#[test]
fn errors_while_reading_a_remote_stream_name_the_url() {
    // A coordinate out of range passes the scan of the fields, which skips coordinates, and fails
    // when the feature is decoded, in the second batch.
    let point = |i: usize| format!(r#"{{"type":"Feature","geometry":{{"type":"Point","coordinates":[{i},2]}},"properties":{{"i":{i}}}}}"#);
    let bad = r#"{"type":"Feature","geometry":{"type":"LineString","coordinates":[[0,0],[1e999,1]]},"properties":{"i":250}}"#;
    let mut features: Vec<String> = (0..300).map(point).collect();
    features[250] = bad.to_string();
    let doc = format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, features.join(","));
    let (base, _) = crate::http::test_server(doc.into_bytes());
    let url = format!("{base}/bad.geojson?token=secret");
    let mut reader = open_layers(&url, &Default::default(), 100).unwrap().remove(0);
    let error = loop {
        match reader.read_chunk(100) {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the bad feature was read"),
            Err(e) => break e.to_string(),
        }
    };
    assert!(error.contains(&format!("{base}/bad.geojson")), "{error}");
    assert!(!error.contains("terrio-") && !error.contains("secret"), "{error}");
}

/// A `.geojson` URL streams the layer `open_vector` reads from it, or fails where that read fails
/// (naming the URL): for integers past the 64-bit range, members of `features` that are no
/// feature, missing or extra commas, text after the document and a repeated `features` member.
/// Not with GDAL, whose whole read of a URL accepts some of these documents (a trailing comma, a
/// trailing form feed).
#[cfg(all(remote, not(feature = "gdal")))]
#[test]
fn remote_geojson_streams_what_the_whole_read_reads() {
    let feature = |props: &str| format!(r#"{{"type":"Feature","geometry":{{"type":"Point","coordinates":[1,2]}},"properties":{props}}}"#);
    let (a, b) = (feature(r#"{"a":1}"#), feature(r#"{"a":2}"#));
    let docs = [
        format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, feature(r#"{"a":9223372036854775808}"#)),
        format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, feature(r#"{"a":-9223372036854775808,"b":9223372036854775807}"#)),
        format!(r#"{{"type":"FeatureCollection","big":18446744073709551616,"features":[{a}]}}"#),
        format!(r#"{{"type":"FeatureCollection","features":[{a},{{"type":"Point","coordinates":[3,4]}}]}}"#),
        format!(r#"{{"type":"FeatureCollection","features":[{a},{{"type":"LineString","coordinates":[[3,4],[5,6]]}}]}}"#),
        format!(r#"{{"type":"FeatureCollection","features":[{a},null]}}"#),
        format!(r#"{{"type":"FeatureCollection" "features":[{a}]}}"#),
        format!(r#"{{"type":"FeatureCollection","features":[{a} {b}]}}"#),
        format!(r#"{{"type":"FeatureCollection","features":[{a},]}}"#),
        format!(r#"{{"type":"FeatureCollection","features":[{a}],}}"#),
        format!(r#"{{"type":"FeatureCollection","features":[,{a}]}}"#),
        format!("{{\"type\":\"FeatureCollection\",\"features\":[{a}]}}\u{c}"),
        format!("{{\"type\":\"FeatureCollection\",\"features\":[{a}]}}\u{feff}"),
        format!("{{\"type\":\"FeatureCollection\",\"features\":[{a},\u{feff}{b}]}}"),
        format!(r#"{{"type":"FeatureCollection","features":[{a}],"features":[{b}]}}"#),
        format!(r#"{{"type":"FeatureCollection","features":[{a}],"features":null}}"#),
        format!(r#"{{"type":"FeatureCollection","features":null,"features":[{b}]}}"#),
    ];
    let outcome = |layer: Result<Layer>| {
        layer.map(|l| format!("{:?} {:?} {:?}", l.geom_type, l.schema.fields(), l.features)).map_err(|e| e.to_string())
    };
    let mut differ = Vec::new();
    for (k, doc) in docs.iter().enumerate() {
        let (base, _) = crate::http::test_server(doc.clone().into_bytes());
        let url = format!("{base}/{k}/doc.geojson");
        let want = outcome(crate::open_vector(&url, &Default::default()).map(|d| d.into_resolved_layers().remove(0)));
        let got = outcome(open_layers(&url, &Default::default(), 10).and_then(|mut r| r.remove(0).read_all()));
        let same = match (&want, &got) {
            (Err(_), Err(e)) => e.contains(&url),
            _ => got == want,
        };
        if !same {
            differ.push(format!("document {k}: {doc}\n  whole read: {want:?}\n  stream: {got:?}"));
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// A query on a GeoPackage on disk filters the rows of the streamed table, reading no other
/// table, and gives what the same query gives on the layer read whole, also when the reader
/// cannot evaluate the clause and at a URL (read whole). With a write-ahead log, it is refused.
#[cfg(feature = "sqlite")]
#[test]
fn sql_on_a_geopackage_matches_the_query_on_the_whole_layer() {
    let mut t = Layer::new("t");
    t.crs = Some(crate::vector::Crs::new().with_epsg(4326));
    t.add_field(FieldDef::new("id", FieldType::Integer));
    t.add_field(FieldDef::new("name", FieldType::Text));
    // A field named as `id` qualified by the table's name: `t.id` in a query is `id`.
    t.add_field(FieldDef::new("t.id", FieldType::Integer));
    for i in 0..50 {
        t.push(Feature {
            fid: i + 1,
            geometry: Some(Geometry::point(i as f64, 0.0)),
            attributes: vec![
                FieldValue::Integer(i as i64),
                if i % 9 == 0 { FieldValue::Null } else { FieldValue::Text(format!("n{i}")) },
                FieldValue::Integer(100 - i as i64),
            ],
        });
    }
    let mut other = Layer::new("other");
    other.add_field(FieldDef::new("name", FieldType::Text));
    for i in 0..20 {
        other.push(Feature {
            fid: i + 1,
            geometry: Some(Geometry::point(0.0, i as f64)),
            attributes: vec![FieldValue::Text("x".repeat(1000))],
        });
    }
    let bytes = crate::drivers::vector::geopackage::to_bytes(&[t, other]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("t.gpkg").to_string_lossy().into_owned();
    std::fs::write(&local, &bytes).unwrap();
    #[allow(unused_mut)]
    let mut sources = vec![local.clone()];
    #[cfg(remote)]
    let (base, _) = crate::http::test_server(bytes.clone());
    #[cfg(remote)]
    sources.push(format!("{base}/t.gpkg"));
    let whole = crate::open_vector(&local, &Default::default()).unwrap().into_resolved_layers();
    let rows =
        |l: &Layer| l.features.iter().map(|f| (f.fid, f.geometry.as_ref().map(Geometry::to_wkb), f.attributes.clone())).collect::<Vec<_>>();
    let fields = |l: &Layer| l.schema.fields().iter().map(|f| (f.name.clone(), f.field_type, f.width)).collect::<Vec<_>>();
    let check = |source: &str| {
        for statement in [
            "SELECT * FROM t WHERE id < 7",
            "SELECT name FROM t WHERE id IN (3, 40, 99) ORDER BY id DESC",
            "SELECT * FROM t WHERE id BETWEEN 10 AND 12 OR name = 'N45' LIMIT 2",
            "SELECT * FROM t WHERE name IS NULL",
            "SELECT * FROM t WHERE FID >= 47",
            "SELECT COUNT(*) FROM t WHERE id > 20",
            "SELECT * FROM t WHERE missing > 1 OR id = 1",
            "SELECT * FROM t WHERE ST_Area(geom) = 0 AND id < 3",
            "SELECT * FROM T WHERE id = 5",
            "SELECT * FROM t WHERE name LIKE 'n1%'",
            "SELECT * FROM t WHERE name NOT IN ('n1', 'n2') AND id < 12",
            "SELECT * FROM t WHERE name <> 'n3' AND id < 6",
            "SELECT * FROM t WHERE id = '5'",
            "SELECT * FROM t WHERE id > 47.5",
            "SELECT * FROM t WHERE t.id = 5",
        ] {
            let expected = crate::ops::sql::query(&whole, statement);
            match (crate::ops::sql::query_path(source, statement, &Default::default()), expected) {
                (Ok(got), Ok(expected)) => {
                    assert!(!expected.features.is_empty(), "{statement}");
                    assert_eq!(rows(&got), rows(&expected), "{source}: {statement}");
                    assert_eq!(got.crs_epsg(), expected.crs_epsg(), "{source}: {statement}");
                    assert_eq!(got.geom_type, expected.geom_type, "{source}: {statement}");
                    assert_eq!((&got.name, fields(&got)), (&expected.name, fields(&expected)), "{source}: {statement}");
                }
                (Err(got), Err(expected)) => assert_eq!(got.to_string(), expected.to_string(), "{source}: {statement}"),
                (got, expected) => panic!(
                    "{source}: {statement}: got {:?}, expected {:?}",
                    got.map(|l| l.features.len()),
                    expected.map(|l| l.features.len())
                ),
            }
        }
    };
    for source in &sources {
        check(source);
    }
    // A range applies to the table's rows before the WHERE clause, as in the whole read; so does a
    // spatial filter.
    let ranged = crate::VectorOpenOptions { skip_features: 1, max_features: Some(8), ..Default::default() };
    let boxed = crate::VectorOpenOptions { spatial_filter: Some((10.0, -1.0, 30.0, 1.0)), ..Default::default() };
    for (options, statement, n) in [(ranged, "SELECT * FROM t WHERE id > 5", 3), (boxed, "SELECT * FROM t WHERE id > 13", 17)] {
        let expected = crate::ops::sql::query(&crate::open_vector(&local, &options).unwrap().into_resolved_layers(), statement).unwrap();
        assert_eq!(expected.features.len(), n);
        assert_eq!(rows(&crate::ops::sql::query_path(&local, statement, &options).unwrap()), rows(&expected));
    }
    // The other table's root page broken: the query reads only its own table, where the whole
    // read of every layer fails (including with GDAL, which reports the read failure on `other`).
    let (root, _) = sqlite::FileDb::open(&local).unwrap().table_root("other").unwrap();
    let page = u16::from_be_bytes([bytes[16], bytes[17]]) as usize;
    let mut broken = bytes.clone();
    broken[(root as usize - 1) * page..root as usize * page].fill(0xff);
    let broken_path = dir.path().join("broken.gpkg").to_string_lossy().into_owned();
    std::fs::write(&broken_path, broken).unwrap();
    assert!(crate::open_vector(&broken_path, &Default::default()).is_err());
    let statement = "SELECT * FROM t WHERE id < 7";
    let got = crate::ops::sql::query_path(&broken_path, statement, &Default::default()).unwrap();
    assert_eq!(rows(&got), rows(&crate::ops::sql::query(&whole, statement).unwrap()));
    // With a write-ahead log or a hot journal beside it, the query fails as the whole read does.
    let journal = {
        let mut j = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7, 0, 0, 0, 0, 0, 0, 0, 0];
        j.extend([(bytes.len() / page) as u32, 512, page as u32].iter().flat_map(|v| v.to_be_bytes()));
        j.resize(512, 0);
        j
    };
    for (suffix, sidecar) in [("-wal", b"frames".to_vec()), ("-journal", journal)] {
        let path = format!("{broken_path}{suffix}");
        std::fs::write(&path, &sidecar).unwrap();
        let whole = crate::open_vector(&broken_path, &Default::default()).map(drop).map_err(|e| e.to_string());
        // GDAL's SQLite, opening the file, may have recovered and removed the sidecar; restore it
        // so `query_path` sees the same state.
        std::fs::write(&path, &sidecar).unwrap();
        let got = crate::ops::sql::query_path(&broken_path, statement, &Default::default()).map(drop).map_err(|e| e.to_string());
        assert!(whole.is_err(), "{suffix}");
        assert_eq!(got, whole, "{suffix}");
        // GDAL's SQLite, opening the file, may have recovered and removed it.
        let _ = std::fs::remove_file(&path);
    }
    // The rows a write-ahead log holds are not in the file: refused, without GDAL to read them.
    #[cfg(not(feature = "gdal"))]
    {
        std::fs::write(format!("{local}-wal"), b"frames").unwrap();
        let error = crate::ops::sql::query_path(&local, statement, &Default::default()).unwrap_err().to_string();
        assert!(error.contains("write-ahead log"), "{error}");
    }
}

/// A GML layer streams as the whole document reads it: its OGR types (a wide integer included),
/// its features, and the file a streamed conversion (read twice for the CSV profile) writes.
#[test]
fn gml_layers_stream_as_the_whole_document_reads_them() {
    let dir = tempfile::tempdir().unwrap();
    let member = |i: usize| {
        let kind = if i.is_multiple_of(3) { "building" } else { "parcel" };
        let big = if i == 7 { 5_000_000_000 } else { i as i64 };
        format!(
            r#"<wfs:member><t:{kind} gml:id="{kind}.{i}"><t:code>{i:04}</t:code><t:big>{big}</t:big><t:tag>a</t:tag><t:tag>{i}</t:tag><t:g><gml:Point srsName="urn:ogc:def:crs:EPSG::2180"><gml:pos>{y} {x}</gml:pos></gml:Point></t:g></t:{kind}></wfs:member>"#,
            y = 600000 + i,
            x = 500000 + i
        )
    };
    let members: String = (0..50).map(member).collect();
    let src = dir.path().join("egib.gml");
    std::fs::write(
        &src,
        format!(
            r#"<wfs:FeatureCollection xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:t="urn:t">{members}</wfs:FeatureCollection>"#
        ),
    )
    .unwrap();
    let src = src.to_str().unwrap();
    let (layers, lists) = geojson::with_list_types(|| gml::read_with_options(src, &Default::default()));
    let whole = crate::dataset::finish_vector(layers.unwrap(), src, VectorDriver::GML).with_list_types(lists);
    let readers = open_layers(src, &Default::default(), 4).unwrap();
    assert_eq!(readers.iter().map(|r| r.layer().name.as_str()).collect::<Vec<_>>(), ["building", "parcel"]);
    for (reader, layer) in readers.into_iter().zip(&whole.layers) {
        let types: Vec<_> = (0..layer.schema.len()).map(|i| whole.ogr_type(layer, i)).collect();
        assert_eq!((0..types.len()).map(|i| reader.ogr_type(i)).collect::<Vec<_>>(), types);
        assert_eq!(reader.list_types(), whole.list_types.get(&layer.name).unwrap());
        assert_eq!(format!("{:?}", reader.read_all().unwrap().features), format!("{:?}", layer.features));
    }
    assert_eq!(whole.ogr_type(&whole.layers[1], 2).field_type.name(), "Integer64");
    let options = ConvertOptions { open: VectorOpenOptions { layers: vec!["parcel".into()], ..Default::default() }, ..Default::default() };
    let streamed = dir.path().join("streamed.csv");
    let streamed = streamed.to_str().unwrap();
    assert!(can_convert_stream(src, streamed, &options));
    convert(src, streamed, &options).unwrap();
    let expected = dir.path().join("expected.csv");
    let parcel = whole.into_resolved_layers().remove(1);
    crate::write_vector(&[parcel], expected.to_str().unwrap(), &options.write).unwrap();
    assert_eq!(std::fs::read_to_string(streamed).unwrap(), std::fs::read_to_string(expected).unwrap());
}

/// A stream of an OpenStreetMap PBF layer hands out the chunks its thread sends in batches of the
/// size asked for, and stops that thread when it is dropped.
#[test]
#[cfg(all(feature = "osm", not(target_family = "wasm")))]
fn osm_relation_stream_honours_its_batch_and_cancels_the_thread_when_dropped() {
    let features = (0..5).map(|id| Feature { fid: id, geometry: None, attributes: Vec::new() }).collect::<Vec<_>>();
    let mut source = OsmSource {
        path: String::new(),
        layer: 3,
        state: OsmState::Done,
        batch: 2,
        pending: features.into_iter(),
        sent: false,
        cancel: std::sync::Arc::default(),
    };
    let cancel = source.cancel.clone();
    let sizes: Vec<usize> = std::iter::from_fn(|| source.next_batch().unwrap().map(|b| b.len())).collect();
    assert_eq!(sizes, [2, 2, 1]);
    assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
    drop(source);
    assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
}

/// A GeoParquet output sorted by bounding box holds every feature, so it is refused, as a
/// resource limit, once they would not fit the memory the process can use; other outputs written
/// whole, and unsorted GeoParquet, are not counted.
#[test]
fn sorting_by_bbox_refuses_more_features_than_memory_holds() {
    let feature = |i: u64| Feature {
        fid: i,
        geometry: Some(Geometry::point(i as f64, 0.0)),
        attributes: vec![FieldValue::Integer(i as i64), FieldValue::Text("zone".into())],
    };
    let features: Vec<Feature> = (0..100).map(feature).collect();
    // A point with an integer and a 4-byte text (counted twice for held + row-group copy):
    // 256 + 96 + 40 + (40 + 8) = 440 bytes.
    assert_eq!(held_bytes(&features[0]), 440);
    let sink = |sorted: bool, driver| {
        let mut options = VectorWriteOptions { driver: Some(driver), ..Default::default() };
        options.parquet.sort_by_bbox = sorted;
        WholeSink { layer: Layer::new("t"), path: String::new(), options, held: 0 }
    };
    let mut sorted = sink(true, VectorDriver::Parquet);
    // The limit is half the usable memory: 100 features of 440 bytes fit 88,000 exactly.
    sorted.hold(&features, Some(88_000)).unwrap();
    sorted.layer.features.extend(features.iter().cloned());
    let err = sorted.hold(&features[..1], Some(88_000)).unwrap_err();
    assert!(matches!(err, Error::ResourceLimit(ref m) if m.contains("SORT_BY_BBOX") && m.contains("101") && m.contains("half")), "{err}");
    // A refused chunk is not counted: a small one that fits is still accepted afterwards.
    let mut sink_after = sink(true, VectorDriver::Parquet);
    assert!(sink_after.hold(&features, Some(1_000)).is_err());
    sink_after.hold(&features[..1], Some(1_000)).unwrap();
    assert_eq!(sink_after.held, held_bytes(&features[0]));
    // Held bytes between half and all of the usable memory are refused.
    assert!(check_held(60_000, 1, Some(100_000)).is_err());
    assert!(check_held(50_000, 1, Some(100_000)).is_ok());
    // Large payloads count their row-group copy: 1500 rows with a 1 MiB blob exceed a 2 GiB limit.
    let big_blob = Feature { fid: 0, geometry: None, attributes: vec![FieldValue::Blob(vec![0u8; 1 << 20])] };
    assert!(check_held(held_bytes(&big_blob).saturating_mul(1500), 1500, Some(2 << 30)).is_err());
    // Memory of an unknown size is not a limit.
    sink(true, VectorDriver::Parquet).hold(&features, None).unwrap();
    sink(false, VectorDriver::Parquet).hold(&features, Some(1)).unwrap();
    sink(true, VectorDriver::GeoJSON).hold(&features, Some(1)).unwrap();
}

/// GeoParquet files written to an object store.
#[cfg(all(remote, feature = "zarr", feature = "parquet"))]
mod remote_write {
    use super::*;
    use crate::drivers::vector::parquet_options::{ParquetCompression, ParquetGeometryEncoding};
    use crate::drivers::zarr::remote_tests::{Bucket, with_bucket};
    use std::sync::Mutex;

    /// The ways to write a file: whole, in a stream (with the profile of its features, as the options
    /// need), by a conversion (a stream, or the features held to sort them).
    const WAYS: [&str; 3] = ["write_vector", "FeatureWriter", "convert"];

    fn write(way: &str, layer: &Layer, source: &str, path: &str, options: &VectorWriteOptions) -> Result<()> {
        match way {
            "write_vector" => crate::write_vector(std::slice::from_ref(layer), path, options),
            "FeatureWriter" => {
                let profile = LayerProfile::of(layer);
                let mut w = FeatureWriter::create(path, layer, Some(&profile), options)?;
                for c in layer.features.chunks(6) {
                    let mut chunk = schema_of(layer);
                    chunk.features = c.to_vec();
                    w.write(&chunk)?;
                }
                w.finish()
            }
            _ => convert(source, path, &ConvertOptions { write: options.clone(), chunk_size: 6, ..Default::default() }),
        }
    }

    fn options(
        compression: ParquetCompression,
        row_group_size: usize,
        sorted: bool,
        encoding: ParquetGeometryEncoding,
    ) -> VectorWriteOptions {
        let mut options = VectorWriteOptions::default();
        options.parquet.compression = compression;
        options.parquet.row_group_size = row_group_size;
        options.parquet.sort_by_bbox = sorted;
        options.parquet.geometry_encoding = encoding;
        options
    }

    /// The object holds the bytes of the local file, over the ways to write, compressions, row groups,
    /// sorting and geometry encodings, whether or not an object is there, in S3 and Azure; it is sent in
    /// one request, no temporary file stays, and it reads back.
    #[test]
    fn an_object_holds_the_bytes_of_the_local_file() {
        with_bucket(|bucket| {
            let endpoint = crate::config::get("AWS_S3_ENDPOINT").unwrap();
            let (dir, tmp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let layer = sample(53);
            let source = dir.path().join("in.geojson");
            let source = source.to_str().unwrap();
            crate::write_vector(std::slice::from_ref(&layer), source, &Default::default()).unwrap();
            let local = dir.path().join("out.parquet");
            let local = local.to_str().unwrap();
            let azure = [("CPL_AZURE_ENDPOINT", endpoint.as_str()), ("AZURE_STORAGE_ACCOUNT", "account")];
            crate::config::with_options(&[("TERRIO_TMPDIR", tmp.path().to_str().unwrap())], || {
                for way in WAYS {
                    for (compression, row_group, sorted, encoding) in [
                        (ParquetCompression::Snappy, 65_536, false, ParquetGeometryEncoding::Wkb),
                        (ParquetCompression::None, 10, false, ParquetGeometryEncoding::Wkb),
                        (ParquetCompression::Gzip, 10, true, ParquetGeometryEncoding::Wkb),
                        (ParquetCompression::Snappy, 20, false, ParquetGeometryEncoding::GeoArrow),
                    ] {
                        for (store, url) in [("s3", "s3://bucket/dir/out.parquet"), ("az", "az://container/dir/out.parquet")] {
                            let what = format!("{way} {compression:?} {row_group} {sorted} {encoding:?} {store}");
                            let options = options(compression, row_group, sorted, encoding);
                            let _ = std::fs::remove_file(local);
                            write(way, &layer, source, local, &options).unwrap();
                            let send = || {
                                bucket.lock().unwrap().requests.clear();
                                write(way, &layer, source, url, &options).unwrap();
                            };
                            let check = |replaced: bool| {
                                let b = bucket.lock().unwrap();
                                assert_eq!(b.requests.iter().filter(|(method, _)| method == "PUT").count(), 1, "{what} {replaced}");
                                assert_eq!(b.objects.len(), 1, "{what} {replaced}");
                                let (path, object) = b.objects.first_key_value().unwrap();
                                assert!(
                                    path.ends_with("/dir/out.parquet") || path.ends_with("/container/dir/out.parquet"),
                                    "{what}: {path}"
                                );
                                assert!(*object == std::fs::read(local).unwrap(), "{what} {replaced}");
                                assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "{what} {replaced}");
                            };
                            let run = |bucket: &Mutex<Bucket>| {
                                bucket.lock().unwrap().objects.clear();
                                send();
                                check(false);
                                // An object that is there is replaced.
                                let path = bucket.lock().unwrap().objects.keys().next().unwrap().clone();
                                bucket.lock().unwrap().objects.insert(path, b"old".to_vec());
                                send();
                                check(true);
                            };
                            if store == "s3" {
                                run(bucket);
                                let read = crate::open_vector("s3://bucket/dir/out.parquet", &Default::default()).unwrap();
                                assert_eq!(read.layers[0].len(), layer.len(), "{what}");
                            } else {
                                crate::config::with_options(&azure, || run(bucket));
                            }
                        }
                    }
                }
            });
        });
    }

    /// A writer whose encoder failed (its file is full) stays failed: a later chunk or `finish` is an error
    /// too, so that no object is replaced by a file that lacks rows, and a local file is not reported
    /// complete.
    // /dev/full is Linux's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_writer_that_failed_never_sends() {
        with_bucket(|bucket| {
            let tmp = tempfile::tempdir().unwrap();
            crate::config::with_options(&[("TERRIO_TMPDIR", tmp.path().to_str().unwrap())], || {
                let layer = sample(400);
                let mut options = VectorWriteOptions { driver: Some(VectorDriver::Parquet), ..Default::default() };
                options.parquet.row_group_size = 4;
                let profile = LayerProfile::of(&layer);
                let old = b"old".to_vec();
                bucket.lock().unwrap().objects.insert("/bucket/out.parquet".into(), old.clone());
                // A local file that is full, and the file of an object whose encoder writes to a full file.
                let local = FeatureWriter::create("/dev/full", &layer, Some(&profile), &options).unwrap();
                let enc = geoparquet::ParquetEncoder::new(&layer, &profile).with_options(&options.parquet, &layer, &profile).unwrap();
                let full = BufWriter::new(File::create("/dev/full").unwrap());
                let remote = crate::vsi::RemoteFile::create("s3://bucket/out.parquet").unwrap();
                let object = FeatureWriter { sink: Box::new(ParquetSink::new(enc.writer(full).unwrap(), enc, remote)) };
                for (what, mut w) in [("local", local), ("object", object)] {
                    let mut failed = false;
                    for _ in 0..400 {
                        failed = w.write(&layer).is_err();
                        if failed {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    assert!(failed, "{what}: a full file is an error");
                    // The failure is kept, whatever follows.
                    let later = w.write(&layer);
                    let finished = w.finish();
                    assert!(later.is_err() && finished.is_err(), "{what}: {later:?} {finished:?}");
                }
                let b = bucket.lock().unwrap();
                assert_eq!(b.objects["/bucket/out.parquet"], old);
                assert!(b.requests.iter().all(|(method, _)| method != "PUT"), "{:?}", b.requests);
                assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
            });
        });
    }

    /// Writers that refuse an existing output unless told to replace it, as for a local file (`create`, a
    /// pipeline), keep an object that is there, also one that appears after they looked, or that the
    /// credentials cannot read.
    #[test]
    fn an_object_is_replaced_only_when_asked() {
        use crate::ops::pipeline::Pipeline;
        use crate::ops::vector_schema::{CreateOptions, CreatedLayer, create};
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("in.geojson");
        let source = source.to_str().unwrap();
        crate::write_vector(std::slice::from_ref(&sample(5)), source, &Default::default()).unwrap();
        let url = "s3://bucket/out.parquet";
        let created = |overwrite| {
            let layer = CreatedLayer { layer: Layer::new("sites"), spatial: false, z: false, m: false, fid: None };
            create(&[layer], url, &CreateOptions { overwrite, ..Default::default() })
        };
        let piped = |overwrite: bool| {
            let mut tokens = vec!["read", source, "!", "write", url];
            tokens.extend(overwrite.then_some("--overwrite"));
            Pipeline::from_tokens(&tokens.into_iter().map(String::from).collect::<Vec<_>>())?.run().map(drop)
        };
        type Writer<'a> = &'a dyn Fn(bool) -> Result<()>;
        let writers: [(&str, Writer); 2] = [("create", &created), ("pipeline", &piped)];
        for (name, write) in writers {
            with_bucket(|bucket| {
                let old = b"old".to_vec();
                let key = "/bucket/out.parquet";
                bucket.lock().unwrap().objects.insert(key.into(), old.clone());
                // It is there when asked.
                let error = write(false).unwrap_err().to_string();
                assert!(error.contains("exists"), "{name}: {error}");
                assert_eq!(bucket.lock().unwrap().objects[key], old, "{name}");
                // It appears after the look: the store refuses to replace it.
                bucket.lock().unwrap().unreadable = Some("404 Not Found");
                let error = write(false).unwrap_err().to_string();
                assert!(error.contains("exists"), "{name}: {error}");
                assert_eq!(bucket.lock().unwrap().objects[key], old, "{name}");
                bucket.lock().unwrap().unreadable = None;
            });
        }
        // `create` replaces the object it is allowed to.
        with_bucket(|bucket| {
            bucket.lock().unwrap().objects.insert("/bucket/out.parquet".into(), b"old".to_vec());
            created(true).unwrap();
            assert_ne!(bucket.lock().unwrap().objects["/bucket/out.parquet"], b"old");
        });
        // Also with credentials that cannot read: an object that is replaced is not looked for.
        with_bucket(|bucket| {
            let mut b = bucket.lock().unwrap();
            b.objects.insert("/bucket/out.parquet".into(), b"old".to_vec());
            b.unreadable = Some("403 Forbidden");
            drop(b);
            created(true).unwrap();
            assert_ne!(bucket.lock().unwrap().objects["/bucket/out.parquet"], b"old");
            assert!(created(false).unwrap_err().to_string().contains("cannot tell whether the file exists"));
        });
    }

    /// An object is the exact key: objects below `out.parquet/` do not make a free key exist.
    #[test]
    fn a_key_with_objects_below_it_is_free_for_a_file() {
        with_bucket(|bucket| {
            bucket.lock().unwrap().objects.insert("/bucket/out.parquet/part-0".into(), b"x".to_vec());
            assert!(!crate::vsi::file_output_exists("s3://bucket/out.parquet").unwrap());
            let layer = sample(5);
            let options = VectorWriteOptions { driver: Some(VectorDriver::Parquet), ..Default::default() };
            crate::write_vector(std::slice::from_ref(&layer), "s3://bucket/out.parquet", &options).unwrap();
            assert!(crate::vsi::file_output_exists("s3://bucket/out.parquet").unwrap());
        });
    }

    /// A raster output with objects below its key (`out.tif/x`) exists, as does a Zarr store (a prefix with no
    /// object at its key): a raster writer refuses both without overwriting.
    #[test]
    fn a_raster_output_that_is_a_prefix_exists() {
        use crate::ops::create::{CreateOptions, create_raster_file};
        with_bucket(|bucket| {
            for (name, below) in [("out.tif", "/bucket/out.tif/x"), ("out.zarr", "/bucket/out.zarr/.zgroup")] {
                bucket.lock().unwrap().objects.insert(below.into(), b"x".to_vec());
                let url = format!("s3://bucket/{name}");
                assert!(crate::vsi::output_exists(&url, None).unwrap(), "{name}");
                let o = CreateOptions { size: Some((4, 4)), ..Default::default() };
                let error = create_raster_file(&url, None, &o, &Default::default()).unwrap_err().to_string();
                assert!(error.contains("exists"), "{name}: {error}");
                assert!(
                    bucket.lock().unwrap().requests.iter().all(|(method, _)| method != "PUT"),
                    "{name}: {:?}",
                    bucket.lock().unwrap().requests
                );
            }
        });
    }

    /// A pipeline refuses to append to an object before it writes any output.
    #[test]
    fn a_pipeline_refuses_an_update_of_an_object_before_writing() {
        use crate::ops::pipeline::Pipeline;
        with_bucket(|bucket| {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("in.geojson");
            let source = source.to_str().unwrap();
            crate::write_vector(std::slice::from_ref(&sample(5)), source, &Default::default()).unwrap();
            let tokens = [
                "read",
                source,
                "!",
                "materialize",
                "--output",
                "s3://bucket/a.parquet",
                "!",
                "write",
                "s3://bucket/b.parquet",
                "--append",
            ];
            let error = Pipeline::from_tokens(&tokens.map(String::from)).unwrap().run().map(drop).unwrap_err().to_string();
            assert!(error.contains("replaced whole"), "{error}");
            let b = bucket.lock().unwrap();
            assert!(b.objects.is_empty() && b.requests.iter().all(|(method, _)| method != "PUT"), "{:?}", b.requests);
        });
    }

    /// The refusals of writers name the output without the userinfo, query or fragment that may hold its
    /// credentials: a signed query, or a password.
    #[test]
    fn refusals_do_not_name_the_credentials_of_an_output() {
        use crate::ops::pipeline::Pipeline;
        use crate::ops::vector_schema::{CreateOptions, CreatedLayer, create};
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("in.geojson");
        let source = source.to_str().unwrap();
        crate::write_vector(std::slice::from_ref(&sample(5)), source, &Default::default()).unwrap();
        let layer = || CreatedLayer { layer: Layer::new("sites"), spatial: false, z: false, m: false, fid: None };
        with_bucket(|bucket| {
            let endpoint = crate::config::get("AWS_S3_ENDPOINT").unwrap();
            let azure = [("CPL_AZURE_ENDPOINT", endpoint.as_str()), ("AZURE_STORAGE_ACCOUNT", "account")];
            let mut errors = Vec::new();
            // An object that is there, named by a signed URL: it is found by the look of the writer.
            crate::config::with_options(&azure, || {
                crate::write_vector(std::slice::from_ref(&sample(2)), "az://container/seen.parquet", &Default::default()).unwrap();
                assert_eq!(bucket.lock().unwrap().objects.len(), 1);
                let signed = "az://container/seen.parquet?sv=1&sig=SECRET";
                let tokens = ["read", source, "!", "write", signed].map(String::from);
                errors.push(("pipeline", Pipeline::from_tokens(&tokens).unwrap().run().map(drop).unwrap_err().to_string()));
                // A signed name is not one a writer writes to: refused, and not looked for.
                assert!(!errors[0].1.contains("exists"), "{errors:?}");
            });
            // Names the writers refuse before they look.
            for name in [
                "https://user:PASSWORD@account.blob.core.windows.net/c/x.parquet?sv=1&sig=SECRET",
                "https://account.blob.core.windows.net/c/x.parquet?sv=1&sig=SECRET#SECRET",
                "s3://bucket/x.parquet?sv=1&sig=SECRET",
            ] {
                let append = crate::ops::vector_filter::WriteMode::Append;
                let options = VectorWriteOptions { driver: Some(VectorDriver::Parquet), ..Default::default() };
                let tokens = ["read", source, "!", "write", name, "--append"].map(String::from);
                errors.extend([
                    ("write_vector", crate::write_vector(std::slice::from_ref(&sample(2)), name, &options).unwrap_err().to_string()),
                    (
                        "write_vector_with_mode",
                        crate::ops::vector_filter::write_vector_with_mode(&[sample(2)], name, &options, append).unwrap_err().to_string(),
                    ),
                    ("create", create(&[layer()], name, &CreateOptions::default()).unwrap_err().to_string()),
                    (
                        "create (update)",
                        create(&[layer()], name, &CreateOptions { update: true, ..Default::default() }).unwrap_err().to_string(),
                    ),
                    ("pipeline", Pipeline::from_tokens(&tokens).unwrap().run().map(drop).unwrap_err().to_string()),
                    ("convert", convert(source, name, &Default::default()).unwrap_err().to_string()),
                ]);
            }
            // A name no writer writes to (plain HTTP with a signed query) is not looked for: its writer refuses it.
            bucket.lock().unwrap().requests.clear();
            let plain = format!("{endpoint}/x.parquet?sv=1&sig=SECRET");
            let tokens = ["read", source, "!", "write", plain.as_str()].map(String::from);
            assert!(!crate::vsi::file_output_exists(&plain).unwrap());
            assert!(!crate::vsi::output_exists(&plain, None).unwrap());
            errors.push(("pipeline (http)", Pipeline::from_tokens(&tokens).unwrap().run().map(drop).unwrap_err().to_string()));
            assert!(bucket.lock().unwrap().requests.is_empty(), "{:?}", bucket.lock().unwrap().requests);
            // An object named as a Zarr store is one file for a vector output.
            bucket.lock().unwrap().objects.insert("/bucket/seen.zarr".into(), b"old".to_vec());
            assert!(crate::vsi::file_output_exists("s3://bucket/seen.zarr").unwrap());
            let tokens = ["read", source, "!", "write", "s3://bucket/seen.zarr", "--format", "Parquet"].map(String::from);
            let error = Pipeline::from_tokens(&tokens).unwrap().run().map(drop).unwrap_err().to_string();
            assert!(error.contains("exists"), "{error}");
            let options = CreateOptions { ..Default::default() };
            assert!(create(&[layer()], "s3://bucket/seen.zarr", &options).unwrap_err().to_string().contains("already exists"));
            assert_eq!(bucket.lock().unwrap().objects["/bucket/seen.zarr"], b"old");
            // A local name that reads as a location is not looked for in a store.
            bucket.lock().unwrap().requests.clear();
            for name in ["s3://user:PASSWORD@bucket/x.parquet", "s3://bucket:80/x.parquet?sig=SECRET"] {
                let _ = crate::vsi::output_exists(name, None);
            }
            assert!(bucket.lock().unwrap().requests.is_empty(), "{:?}", bucket.lock().unwrap().requests);
            for (writer, error) in &errors {
                assert!(!error.contains("SECRET") && !error.contains("PASSWORD"), "{writer}: {error}");
            }
        });
    }

    /// A write that fails, or is abandoned, leaves the object that was there, and no temporary file. A
    /// name that is no file, or an update in place, is refused before anything is sent, as is another
    /// format; a busy store is asked again.
    #[test]
    fn a_failed_write_keeps_the_object() {
        with_bucket(|bucket| {
            let (dir, tmp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let layer = sample(53);
            let source = dir.path().join("in.geojson");
            let source = source.to_str().unwrap();
            crate::write_vector(std::slice::from_ref(&layer), source, &Default::default()).unwrap();
            crate::config::with_options(&[("TERRIO_TMPDIR", tmp.path().to_str().unwrap())], || {
                let (old, url) = (b"old".to_vec(), "s3://bucket/out.parquet");
                let options = VectorWriteOptions::default();
                for way in WAYS {
                    {
                        let mut b = bucket.lock().unwrap();
                        b.objects.insert("/bucket/out.parquet".into(), old.clone());
                        b.refused.insert("/bucket/out.parquet".into());
                    }
                    let error = write(way, &layer, source, url, &options).unwrap_err().to_string();
                    assert!(error.contains("403"), "{way}: {error}");
                    bucket.lock().unwrap().requests.clear();
                    for name in ["s3://bucket", "s3://bucket/", "s3://bucket/dir/"] {
                        let error = write(
                            way,
                            &layer,
                            source,
                            name,
                            &VectorWriteOptions { driver: Some(VectorDriver::Parquet), ..options.clone() },
                        );
                        assert!(error.unwrap_err().to_string().contains("does not name a file"), "{way} {name}");
                    }
                    let error = write(way, &layer, source, "s3://bucket/out.fgb", &options).unwrap_err().to_string();
                    assert!(error.contains("only local outputs"), "{way}: {error}");
                    // Abandoned before it is finished.
                    let profile = LayerProfile::of(&layer);
                    let mut abandoned = FeatureWriter::create(url, &layer, Some(&profile), &options).unwrap();
                    let mut chunk = schema_of(&layer);
                    chunk.features = layer.features[..6].to_vec();
                    abandoned.write(&chunk).unwrap();
                    drop(abandoned);
                    {
                        let mut b = bucket.lock().unwrap();
                        assert_eq!(b.requests, [], "{way}");
                        assert_eq!(b.objects["/bucket/out.parquet"], old, "{way}");
                        b.refused.clear();
                        b.busy.insert("/bucket/out.parquet".into());
                    }
                    write(way, &layer, source, url, &options).unwrap();
                    assert_ne!(bucket.lock().unwrap().objects["/bucket/out.parquet"], old, "{way}");
                    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "{way}");
                }
                // An object is replaced whole, not appended to.
                bucket.lock().unwrap().objects.insert("/bucket/out.parquet".into(), old.clone());
                let mode = crate::ops::vector_filter::WriteMode::Append;
                let error = crate::ops::vector_filter::write_vector_with_mode(std::slice::from_ref(&layer), url, &options, mode);
                assert!(error.unwrap_err().to_string().contains("replaced whole"));
                assert_eq!(bucket.lock().unwrap().objects["/bucket/out.parquet"], old);
            });
        });
    }
}

/// A layer is chosen by the file's name, or by its table's, whatever query or fragment the URL
/// carries (a signed URL may hold a `/`): the same layers come back, whole, in a bounding-box read
/// and as a stream, as from the file read locally. A name that no layer has is refused without
/// showing the query.
#[cfg(all(remote, feature = "sqlite", feature = "flatgeobuf"))]
#[test]
fn remote_layer_is_chosen_by_name_whatever_the_urls_query() {
    let _guard = crate::http::cache_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let points = |rows: i64| {
        let mut layer = Layer::new("pts");
        layer.add_field(FieldDef::new("name", FieldType::Text));
        for i in 0..rows {
            layer.push(Feature {
                fid: i as u64,
                geometry: Some(Geometry::point(i as f64, 0.0)),
                attributes: vec![FieldValue::Text(format!("row {i} {}", "x".repeat(100)))],
            });
        }
        layer
    };
    let suffixes = ["", "?v=1.2", "?sig=a/y", "?sig=a%2Fy", "#part", "?sig=a/y#part"];
    let mut wrong = Vec::new();
    for (ext, rows, near) in [("gpkg", 20_000, (5000.0, -1.0, 5400.0, 1.0)), ("fgb", 4_000, (1000.0, -1.0, 1400.0, 1.0))] {
        let local = dir.path().join(format!("points.{ext}")).to_string_lossy().into_owned();
        crate::write_vector(&[points(rows)], &local, &Default::default()).unwrap();
        let (base, seen) = crate::http::test_server(std::fs::read(&local).unwrap());
        // What a read gives: its feature count, or its error.
        let outcomes = |path: &str, options: &VectorOpenOptions, k: usize| -> Vec<std::result::Result<usize, String>> {
            crate::http::clear_cache();
            let out = dir.path().join(format!("out{k}.geojsonl"));
            let converted = convert(path, out.to_str().unwrap(), &ConvertOptions { open: options.clone(), ..Default::default() })
                .map(|_| std::fs::read_to_string(&out).unwrap().lines().count());
            let _ = std::fs::remove_file(&out);
            crate::http::clear_cache();
            let streamed = open_layers(path, options, 100).and_then(|readers| {
                readers.into_iter().map(|r| r.read_all().map(|l| l.features.len())).sum::<crate::error::Result<usize>>()
            });
            crate::http::clear_cache();
            let opened = crate::open_vector(path, options).map(|d| d.layers.iter().map(|l| l.features.len()).sum());
            [converted, streamed, opened].map(|r| r.map_err(|e| e.to_string())).to_vec()
        };
        for (i, name) in [None, Some("points"), Some("pts"), Some("nope")].into_iter().enumerate() {
            for bbox in [None, Some(near)] {
                let options = VectorOpenOptions {
                    layers: name.map(|n| vec![n.to_string()]).unwrap_or_default(),
                    spatial_filter: bbox,
                    ..Default::default()
                };
                let want = outcomes(&local, &options, 0);
                for (j, suffix) in suffixes.iter().enumerate() {
                    let url = format!("{base}/{i}{}/points.{ext}{suffix}", bbox.is_some() as u8);
                    for (op, (got, want)) in outcomes(&url, &options, j + 1).iter().zip(&want).enumerate() {
                        let same = match (got, want) {
                            (Ok(a), Ok(b)) => a == b,
                            (Err(a), Err(b)) => a.contains("no layer named") == b.contains("no layer named"),
                            _ => false,
                        };
                        let shows_query = matches!(got, Err(e) if e.contains("sig=") || e.contains("v=1.2") || e.contains("#part"));
                        if !same || shows_query {
                            let op = ["convert", "open_layers", "open_vector"][op];
                            wrong.push(format!("{ext} {op} layer {name:?} bbox {} {suffix:?}: {got:?}, not {want:?}", bbox.is_some()));
                        }
                    }
                }
            }
        }
        // The requests are those of the same read without a query.
        let options = VectorOpenOptions { layers: vec!["points".into()], spatial_filter: Some(near), ..Default::default() };
        let mut counts = Vec::new();
        for suffix in ["", "?sig=a/y"] {
            crate::http::clear_cache();
            seen.lock().unwrap().clear();
            crate::open_vector(&format!("{base}/count{ext}/points.{ext}{suffix}"), &options).unwrap();
            counts.push(seen.lock().unwrap().len());
        }
        if counts[0] != counts[1] {
            wrong.push(format!("{ext} requests differ with a query: {counts:?}"));
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

#[cfg(all(feature = "flatgeobuf", feature = "parquet"))]
#[test]
fn fgb_direct_arrow_handles_zero_batch_bytes_and_io_error_prefix() {
    use std::io::{Cursor, ErrorKind};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pts.fgb").to_string_lossy().into_owned();
    let mut layer = Layer::new("pts");
    layer.geom_type = Some(crate::vector::GeometryType::Point);
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    for i in 0..25 {
        layer.push(Feature { fid: i as u64, geometry: Some(Geometry::point(i as f64, 0.0)), attributes: vec![FieldValue::Integer(i)] });
    }
    let bytes =
        fgb::to_bytes(&layer, &crate::drivers::vector::flatgeobuf::FlatGeobufOptions { spatial_index: false, ..Default::default() })
            .unwrap();
    std::fs::write(&path, &bytes).unwrap();

    // `batch_bytes == 0` must clamp the piece size to at least 1 byte instead of ending early,
    // and `batch_size == 1` slices decoded pieces into single-row batches.
    let mut reader = open_layers(&path, &Default::default(), 1).unwrap().remove(0);
    reader.set_chunk_bytes(0);
    let options = crate::arrow::ArrowWriteOptions { batch_size: 1, ..Default::default() };
    let mut stream = ArrowStream::new(reader, None, &options).unwrap();
    let mut rows = 0;
    while let Some(batch) = stream.next_batch().unwrap() {
        assert_eq!(batch.num_rows(), 1);
        rows += 1;
    }
    assert_eq!(rows, 25);

    // An I/O error mid-piece still delivers complete features already read, then fails once and
    // does not emit a spurious empty batch on subsequent polls.
    struct FailAfter {
        inner: Cursor<Vec<u8>>,
        limit: usize,
    }
    impl Read for FailAfter {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let pos = self.inner.position() as usize;
            if pos >= self.limit {
                return Err(std::io::Error::new(ErrorKind::ConnectionReset, "simulated reset"));
            }
            let max = (self.limit - pos).min(buf.len());
            self.inner.read(&mut buf[..max])
        }
    }
    let header_end = fgb::header_len(&bytes).unwrap();
    let data = bytes[header_end..].to_vec();
    let (_, header) = fgb::parse_header(&bytes).unwrap();
    // Allow at least 5 complete features before failing mid-feature.
    let mut off = 0usize;
    for _ in 0..5 {
        let len = u32::from_le_bytes(data[off..off + 4].try_into().unwrap()) as usize;
        off += 4 + len;
    }
    let reader = FailAfter { inner: Cursor::new(data), limit: off + 2 };
    let source = FgbSource::new(&path, BufReader::with_capacity(64, Box::new(reader) as Box<dyn Read + Send>), header, 2, None);
    let mut stream = ArrowStream::new(
        FeatureReader::new(layer, Box::new(source)),
        None,
        &crate::arrow::ArrowWriteOptions { batch_size: 2, ..Default::default() },
    )
    .unwrap();
    let mut delivered = 0;
    let err = loop {
        match stream.next_batch() {
            Ok(Some(batch)) => delivered += batch.num_rows(),
            Ok(None) => panic!("expected I/O error after {delivered} rows"),
            Err(e) => break e.to_string(),
        }
    };
    assert_eq!(delivered, 5);
    assert!(err.contains("simulated reset"), "{err}");
    assert!(stream.next_batch().unwrap().is_none());
}

#[cfg(feature = "parquet")]
#[test]
fn geoparquet_reopen_preserves_selected_fields_and_profile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sel.parquet").to_string_lossy().into_owned();
    crate::write_vector(&[sample(20)], &path, &Default::default()).unwrap();

    let reader = open_layers(&path, &Default::default(), 8).unwrap().remove(0).select_fields(&["name".into(), "i".into()], 8).unwrap();
    let reopened = reader.reopen().unwrap().unwrap();
    assert_eq!(reopened.layer().schema.len(), 2);

    let profile = reader.profile(8, || unreachable!("ParquetSource::reopen should avoid fallback")).unwrap();
    let original = reader.read_all().unwrap();
    let again = reopened.read_all().unwrap();
    assert_eq!(original.features.len(), 20);
    assert_eq!(again.features.len(), 20);
    for (a, b) in original.features.iter().zip(&again.features) {
        assert_eq!(a.attributes.len(), 2);
        assert_eq!(a.attributes, b.attributes);
    }
    assert_eq!(profile, LayerProfile::of(&original));
}

/// The open options a stream's driver does not read are warned of once, for the driver the content
/// gives rather than the extension.
#[test]
fn streams_warn_once_of_open_options_for_the_driver_that_opened() {
    let dir = tempfile::tempdir().unwrap();
    let esri = dir.path().join("esri.json").to_string_lossy().into_owned();
    std::fs::write(
        &esri,
        r#"{"geometryType":"esriGeometryPoint","spatialReference":{"wkid":4326},"fields":[{"name":"a","type":"esriFieldTypeInteger"}],"features":[{"attributes":{"a":1},"geometry":{"x":1,"y":2}}]}"#,
    )
    .unwrap();
    let geojson = dir.path().join("plain.json").to_string_lossy().into_owned();
    std::fs::write(
        &geojson,
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#,
    )
    .unwrap();
    let mut paths = vec![(esri, "ESRIJSON"), (geojson.clone(), "GeoJSON")];
    #[cfg(feature = "sqlite")]
    {
        let gpkg = dir.path().join("p.gpkg").to_string_lossy().into_owned();
        let layers = crate::open_vector(&geojson, &Default::default()).unwrap().layers;
        crate::write_vector(&layers, &gpkg, &Default::default()).unwrap();
        paths.push((gpkg, "GPKG"));
    }
    let mut options = VectorOpenOptions::default();
    options.set_open_options([("ENCODING", "UTF-8")]).unwrap();
    for (path, driver) in paths {
        let _ = crate::warnings::take();
        assert_eq!(open_layers(&path, &options, 10).unwrap().len(), 1);
        assert_eq!(crate::warnings::take(), [format!("driver {driver} ignores unsupported Shapefile open option")], "{path}");
    }
}
