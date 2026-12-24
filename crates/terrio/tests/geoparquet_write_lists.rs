//! List fields written to GeoParquet as list columns, of the types GDAL 3.13.3 writes, by every way
//! of writing a file. The source is `tests/data/geojson_lists`, whose types and values are GDAL's.
#![cfg(feature = "parquet")]

use std::collections::BTreeMap;
use terrio::arrow::arrow_schema::DataType;
use terrio::ops::vector_filter::WriteMode;
use terrio::ops::vector_schema::{OgrFieldSubType, OgrFieldType, OgrType};
use terrio::stream::{ConvertOptions, convert};
use terrio::{FieldDef, FieldType, FieldValue, Geometry, Layer, VectorDataset, VectorWriteOptions};

fn data(name: &str) -> String {
    format!("{}/tests/data/geojson_lists/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &str) -> VectorDataset {
    let mut ds = terrio::open_vector(path, &Default::default()).unwrap();
    // The points are on a diagonal: a sorted file gives them back in the order of the source.
    ds.layers[0].features.sort_by_key(|f| match &f.geometry {
        Some(Geometry::Point(c)) => c.x as i64,
        _ => i64::MAX,
    });
    ds
}

/// The list fields of a file, each with its type and values.
fn lists(ds: &VectorDataset) -> BTreeMap<String, (OgrType, Vec<FieldValue>)> {
    let layer = &ds.layers[0];
    let fields = layer.schema.fields().iter().enumerate().map(|(i, f)| (f, ds.ogr_type(layer, i), i));
    fields
        .filter(|(_, t, _)| t.field_type.is_list())
        .map(|(f, t, i)| (f.name.clone(), (t, layer.features.iter().map(|x| x.attributes[i].clone()).collect())))
        .collect()
}

/// The Arrow types of a file's columns.
fn columns(path: &str) -> BTreeMap<String, DataType> {
    let reader = terrio::arrow::open_geoparquet(path, &Default::default()).unwrap();
    use terrio::arrow::arrow_array::RecordBatchReader;
    reader.schema().fields().iter().map(|f| (f.name().clone(), f.data_type().clone())).collect()
}

fn options(set: impl FnOnce(&mut ConvertOptions)) -> ConvertOptions {
    let mut o = ConvertOptions::default();
    set(&mut o);
    o
}

#[test]
fn every_way_of_writing_keeps_the_lists() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("o.parquet");
    let out = out.to_str().unwrap();
    for file in ["cases.geojson", "cases.geojsonl", "cases.topojson"] {
        let source = read(&data(file));
        let want = lists(&source);
        assert!(want.len() > 15, "{file}: {} lists", want.len());
        for (way, o) in [
            ("streamed", options(|_| ())),
            ("a feature at a time", options(|o| o.chunk_size = 1)),
            ("two rows a group", options(|o| o.write.parquet.row_group_size = 2)),
            ("sorted", options(|o| o.write.parquet.sort_by_bbox = true)),
            ("over a file", options(|o| o.mode = WriteMode::Overwrite)),
            ("reprojected", options(|o| o.translate.dst_srs = Some(terrio::crs::SpatialRef::from_epsg(4326).unwrap()))),
        ] {
            if o.mode == WriteMode::Create {
                let _ = std::fs::remove_file(out);
            }
            convert(&data(file), out, &o).unwrap();
            assert_eq!(lists(&read(out)), want, "{file} {way}");
        }
        // Some of the fields, renamed layer, and a filter.
        std::fs::remove_file(out).unwrap();
        let some = options(|o| {
            o.translate.select = Some(vec!["strings".into(), "mixed".into(), "ints".into()]);
            o.translate.layer_name = Some("other".into());
            o.translate.where_clause = Some("ints IS NOT NULL".into());
        });
        convert(&data(file), out, &some).unwrap();
        let got = lists(&read(out));
        assert_eq!(got.keys().collect::<Vec<_>>(), ["ints", "strings"], "{file}");
        assert_eq!(got["ints"], (want["ints"].0, want["ints"].1[..2].to_vec()), "{file}");
        // From memory, with the types of the dataset.
        let mut write = VectorWriteOptions::default();
        write.parquet.list_types = source.list_types.values().next().unwrap().clone();
        let bytes = terrio::memory::write_vector_bytes(&source.layers, "o.parquet", &write).unwrap();
        std::fs::write(out, bytes).unwrap();
        assert_eq!(lists(&read(out)), want, "{file} in memory");
        // And from GeoParquet, its columns written from the features.
        let again = dir.path().join("again.parquet");
        convert(out, again.to_str().unwrap(), &options(|o| o.write.parquet.sort_by_bbox = true)).unwrap();
        assert_eq!(lists(&read(again.to_str().unwrap())), want, "{file} from GeoParquet");
        std::fs::remove_file(&again).unwrap();
        std::fs::remove_file(out).unwrap();
    }
}

#[test]
fn the_lists_of_a_gml_file_are_lists() {
    let dir = tempfile::tempdir().unwrap();
    let mut seen = 0;
    for entry in std::fs::read_dir(format!("{}/tests/data/gml_lists", env!("CARGO_MANIFEST_DIR"))).unwrap() {
        let src = entry.unwrap().path();
        if src.extension().is_none_or(|e| e != "gml") {
            continue;
        }
        let src = src.to_str().unwrap();
        let source = terrio::open_vector(src, &Default::default()).unwrap();
        let [_] = &source.layers[..] else { continue };
        let want = lists(&source);
        for sorted in [false, true] {
            let out = dir.path().join(format!("{seen}{sorted}.parquet"));
            let out = out.to_str().unwrap();
            convert(src, out, &options(|o| o.write.parquet.sort_by_bbox = sorted)).unwrap();
            let got = lists(&terrio::open_vector(out, &Default::default()).unwrap());
            assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>(), "{src}");
            for (name, (t, values)) in &want {
                assert_eq!(got[name].0, *t, "{src} {name}");
                if !sorted {
                    assert_eq!(got[name].1, *values, "{src} {name}");
                }
            }
        }
        seen += want.len();
    }
    assert!(seen > 0);
}

#[cfg(all(feature = "sqlite", feature = "flatgeobuf"))]
#[test]
fn a_file_with_lists_is_written_to_other_formats() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["o.geojson", "o.geojsonl", "o.csv", "o.gml", "o.fgb", "o.gpkg", "o.shp"] {
        let out = dir.path().join(name);
        let out = out.to_str().unwrap();
        for mode in [WriteMode::Create, WriteMode::Overwrite] {
            convert(&data("cases.geojson"), out, &options(|o| o.mode = mode)).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert_eq!(read(out).layers[0].features.len(), 4, "{name}");
    }
    // The other options of the GeoParquet writer are still refused there.
    let group = options(|o| o.write.parquet.row_group_size = 2);
    assert!(convert(&data("cases.geojson"), dir.path().join("p.gpkg").to_str().unwrap(), &group).is_err());
}

fn list(field_type: OgrFieldType, subtype: OgrFieldSubType) -> OgrType {
    OgrType { field_type, subtype }
}

/// A layer of one field `v` of JSON text.
fn layer(values: &[Option<&str>]) -> Layer {
    let mut layer = Layer::new("a");
    layer.add_field(FieldDef::new("v", FieldType::Json));
    for (i, v) in values.iter().enumerate() {
        layer.push(terrio::Feature {
            fid: i as u64,
            geometry: Some(Geometry::point(i as f64, 0.0)),
            attributes: vec![v.map_or(FieldValue::Null, |v| FieldValue::Text(v.into()))],
        });
    }
    layer
}

#[test]
fn the_columns_have_the_types_gdal_writes() {
    use OgrFieldSubType::{Boolean, Float32, Int16, None as Plain};
    use OgrFieldType::{Integer64List, IntegerList, RealList, StringList};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("o.parquet");
    let path = path.to_str().unwrap();
    for (t, element, value) in [
        (list(IntegerList, Boolean), DataType::Boolean, "[true,false]"),
        (list(IntegerList, Int16), DataType::Int16, "[-32768,32767]"),
        (list(IntegerList, Plain), DataType::Int32, "[-2147483648,2147483647]"),
        (list(Integer64List, Plain), DataType::Int64, "[-9223372036854775808,9223372036854775807]"),
        (list(RealList, Float32), DataType::Float32, "[0.1,3.4028235e38]"),
        (list(RealList, Plain), DataType::Float64, "[0.1,1.7976931348623157e308,null]"),
        (list(StringList, Plain), DataType::Utf8, r#"["é \"q\" \u0001",""]"#),
    ] {
        let mut write = VectorWriteOptions::default();
        write.parquet.list_types.insert("v".into(), t);
        terrio::write_vector(&[layer(&[Some(value), Some("[]"), None])], path, &write).unwrap();
        let DataType::List(field) = &columns(path)["v"] else { panic!("{t:?}") };
        assert_eq!((field.name().as_str(), field.data_type()), ("element", &element));
        let back = read(path);
        // A 16-bit list is an integer list to GDAL's Parquet driver.
        let kept = if t.subtype == Int16 { list(IntegerList, Plain) } else { t };
        let (read_type, values) = &lists(&back)["v"];
        assert_eq!(*read_type, kept);
        let json = |v: &FieldValue| v.as_str().map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap());
        let [first, empty, null] = &values[..] else { panic!() };
        if t.subtype == Float32 {
            let got: Vec<f32> = serde_json::from_str(first.as_str().unwrap()).unwrap();
            assert_eq!(got, [0.1, f32::MAX]);
        } else {
            assert_eq!(json(first), serde_json::from_str(value).unwrap());
        }
        assert_eq!((json(empty), null), (Some(serde_json::json!([])), &FieldValue::Null));
    }
    // Without a type, or with one that is no list, the field stays text.
    for t in [None, Some(OgrType::new(OgrFieldType::String))] {
        let mut write = VectorWriteOptions::default();
        write.parquet.list_types.extend(t.map(|t| ("v".to_string(), t)));
        terrio::write_vector(&[layer(&[Some("[1]")])], path, &write).unwrap();
        assert_eq!(columns(path)["v"], DataType::Utf8);
    }
}

#[test]
fn a_value_that_is_no_such_list_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("o.parquet");
    let mut write = VectorWriteOptions::default();
    write.parquet.list_types.insert("v".into(), OgrType::new(OgrFieldType::IntegerList));
    for value in ["1", "[1.5]", "[2147483648]", "[\"a\"]", "{}", "x"] {
        assert!(terrio::write_vector(&[layer(&[Some("[1]"), Some(value)])], path.to_str().unwrap(), &write).is_err(), "{value}");
        assert!(!path.exists());
    }
}

#[test]
fn appended_features_keep_the_lists_of_the_same_type() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, properties: &str| {
        let path = dir.path().join(name);
        let text = format!(
            r#"{{"type":"FeatureCollection","features":[{{"type":"Feature","properties":{{{properties}}},"geometry":{{"type":"Point","coordinates":[0,0]}}}}]}}"#
        );
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    };
    let first = file("a.geojson", r#""same":[1],"other":[1],"scalar":["a"],"absent":[0.5],"null":[1],"empty":["a"]"#);
    let second = file("b.geojson", r#""same":[2,3],"other":["b"],"scalar":"b","null":null,"empty":[ ]"#);
    let out = dir.path().join("o.parquet");
    let out = out.to_str().unwrap();
    convert(&first, out, &Default::default()).unwrap();
    convert(&second, out, &options(|o| o.mode = WriteMode::Append)).unwrap();
    let ds = read(out);
    let got = lists(&ds);
    assert_eq!(got.keys().collect::<Vec<_>>(), ["absent", "empty", "null", "same"]);
    let text = |s: &str| FieldValue::Text(s.into());
    assert_eq!(got["same"].1, [text("[1]"), text("[2,3]")]);
    assert_eq!(got["absent"].1, [text("[0.5]"), FieldValue::Null]);
    assert_eq!(got["null"].1, [text("[1]"), FieldValue::Null]);
    assert_eq!(got["empty"].1, [text("[\"a\"]"), text("[]")]);
    // Values of two types are text, as they are for a field that is no list.
    let i = ds.layers[0].schema.field_index("other").unwrap();
    let values: Vec<_> = ds.layers[0].features.iter().map(|f| f.attributes[i].clone()).collect();
    assert_eq!(values, [text("[1]"), text("[\"b\"]")]);
}

#[test]
fn appending_int16_subtype_and_spaced_empty_arrays_keeps_lists() {
    use terrio::ops::vector_filter::write_vector_with_mode;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("o.parquet");
    let path = path.to_str().unwrap();

    // Write a list<int16> column, then append a source with the same Int16 subtype.
    let mut write = VectorWriteOptions::default();
    write.parquet.list_types.insert("v".into(), list(OgrFieldType::IntegerList, OgrFieldSubType::Int16));
    terrio::write_vector(&[layer(&[Some("[1,2]")])], path, &write).unwrap();
    write_vector_with_mode(&[layer(&[Some("[3,4]")])], path, &write, WriteMode::Append).unwrap();
    let DataType::List(field) = &columns(path)["v"] else { panic!("expected list column") };
    assert_eq!(field.data_type(), &DataType::Int32);
    assert_eq!(lists(&read(path))["v"].1, [FieldValue::Text("[1,2]".into()), FieldValue::Text("[3,4]".into())]);

    // Whitespace-padded empty JSON arrays without incoming list metadata keep the list column.
    let empty_opts = VectorWriteOptions::default();
    write_vector_with_mode(&[layer(&[Some("[ ]"), Some(" [ \n\t ] ")])], path, &empty_opts, WriteMode::Append).unwrap();
    assert!(matches!(columns(path)["v"], DataType::List(_)));
    let ds = read(path);
    assert_eq!(ds.layers[0].features.len(), 4);
    assert_eq!(lists(&ds)["v"].1[2..], [FieldValue::Text("[]".into()), FieldValue::Text("[]".into())]);

    // A non-empty value without matching list metadata still falls back to text.
    write_vector_with_mode(&[layer(&[Some("[5]")])], path, &empty_opts, WriteMode::Append).unwrap();
    assert_eq!(columns(path)["v"], DataType::Utf8);
}

#[test]
fn appending_multilayer_gml_checks_every_layer() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("o.parquet");
    let dst = dst.to_str().unwrap();
    let seed = dir.path().join("seed.geojson");
    std::fs::write(
        &seed,
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"v":[1,2]},"geometry":{"type":"Point","coordinates":[0,0]}}]}"#,
    )
    .unwrap();

    // Multi-layer GML where layer A has integer lists and layer B has string lists for `v`.
    let mixed_gml = dir.path().join("mixed.gml");
    std::fs::write(
        &mixed_gml,
        r#"<?xml version="1.0" encoding="utf-8"?>
<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml/3.2" gml:id="fc">
  <ogr:featureMember>
    <ogr:LayerA gml:id="a.0">
      <ogr:geometryProperty><gml:Point gml:id="ga.0"><gml:pos>1 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:v>3</ogr:v><ogr:v>4</ogr:v>
    </ogr:LayerA>
  </ogr:featureMember>
  <ogr:featureMember>
    <ogr:LayerB gml:id="b.0">
      <ogr:geometryProperty><gml:Point gml:id="gb.0"><gml:pos>2 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:v>x</ogr:v><ogr:v>y</ogr:v>
    </ogr:LayerB>
  </ogr:featureMember>
</ogr:FeatureCollection>"#,
    )
    .unwrap();
    convert(seed.to_str().unwrap(), dst, &Default::default()).unwrap();
    convert(mixed_gml.to_str().unwrap(), dst, &options(|o| o.mode = WriteMode::Append)).unwrap();
    assert_eq!(columns(dst)["v"], DataType::Utf8);
    assert_eq!(read(dst).layers[0].features.len(), 3);

    // Multi-layer GML where every layer carrying `v` has integer lists keeps `v` as list<int32>.
    let compat_gml = dir.path().join("compat.gml");
    std::fs::write(
        &compat_gml,
        r#"<?xml version="1.0" encoding="utf-8"?>
<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml/3.2" gml:id="fc">
  <ogr:featureMember>
    <ogr:LayerA gml:id="a.0">
      <ogr:geometryProperty><gml:Point gml:id="ga.0"><gml:pos>1 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:v>3</ogr:v><ogr:v>4</ogr:v>
    </ogr:LayerA>
  </ogr:featureMember>
  <ogr:featureMember>
    <ogr:LayerB gml:id="b.0">
      <ogr:geometryProperty><gml:Point gml:id="gb.0"><gml:pos>2 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:v>5</ogr:v><ogr:v>6</ogr:v>
    </ogr:LayerB>
  </ogr:featureMember>
  <ogr:featureMember>
    <ogr:LayerC gml:id="c.0">
      <ogr:geometryProperty><gml:Point gml:id="gc.0"><gml:pos>3 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:other>ok</ogr:other>
    </ogr:LayerC>
  </ogr:featureMember>
</ogr:FeatureCollection>"#,
    )
    .unwrap();
    std::fs::remove_file(dst).unwrap();
    convert(seed.to_str().unwrap(), dst, &Default::default()).unwrap();
    convert(compat_gml.to_str().unwrap(), dst, &options(|o| o.mode = WriteMode::Append)).unwrap();
    let DataType::List(field) = &columns(dst)["v"] else { panic!("expected list column") };
    assert_eq!(field.data_type(), &DataType::Int32);
    assert_eq!(read(dst).layers[0].features.len(), 4);

    // Filtering out the conflicting layer with `--where` keeps `v` as a native list column.
    let filtered_gml = dir.path().join("filtered.gml");
    std::fs::write(
        &filtered_gml,
        r#"<?xml version="1.0" encoding="utf-8"?>
<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml/3.2" gml:id="fc">
  <ogr:featureMember>
    <ogr:LayerA gml:id="a.0">
      <ogr:geometryProperty><gml:Point gml:id="ga.0"><gml:pos>1 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:keep>1</ogr:keep>
      <ogr:v>3</ogr:v><ogr:v>4</ogr:v>
    </ogr:LayerA>
  </ogr:featureMember>
  <ogr:featureMember>
    <ogr:LayerB gml:id="b.0">
      <ogr:geometryProperty><gml:Point gml:id="gb.0"><gml:pos>2 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:keep>0</ogr:keep>
      <ogr:v>x</ogr:v><ogr:v>y</ogr:v>
    </ogr:LayerB>
  </ogr:featureMember>
</ogr:FeatureCollection>"#,
    )
    .unwrap();
    std::fs::remove_file(dst).unwrap();
    convert(seed.to_str().unwrap(), dst, &Default::default()).unwrap();
    convert(
        filtered_gml.to_str().unwrap(),
        dst,
        &options(|o| {
            o.mode = WriteMode::Append;
            o.translate.where_clause = Some("keep = 1".into());
        }),
    )
    .unwrap();
    let DataType::List(field) = &columns(dst)["v"] else { panic!("expected list column after filtering conflicting layer") };
    assert_eq!(field.data_type(), &DataType::Int32);
    assert_eq!(read(dst).layers[0].features.len(), 2);

    // Case-distinct fields (`V` as integer list, `v` as string list in layer B) do not leak `V`'s
    // type onto `v`: append falls back to JSON text instead of failing encoding.
    let cased_gml = dir.path().join("cased.gml");
    std::fs::write(
        &cased_gml,
        r#"<?xml version="1.0" encoding="utf-8"?>
<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml/3.2" gml:id="fc">
  <ogr:featureMember>
    <ogr:LayerA gml:id="a.0">
      <ogr:geometryProperty><gml:Point gml:id="ga.0"><gml:pos>1 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:V>3</ogr:V><ogr:V>4</ogr:V>
    </ogr:LayerA>
  </ogr:featureMember>
  <ogr:featureMember>
    <ogr:LayerB gml:id="b.0">
      <ogr:geometryProperty><gml:Point gml:id="gb.0"><gml:pos>2 0</gml:pos></gml:Point></ogr:geometryProperty>
      <ogr:V>5</ogr:V><ogr:V>6</ogr:V>
      <ogr:v>x</ogr:v><ogr:v>y</ogr:v>
    </ogr:LayerB>
  </ogr:featureMember>
</ogr:FeatureCollection>"#,
    )
    .unwrap();
    std::fs::remove_file(dst).unwrap();
    convert(seed.to_str().unwrap(), dst, &Default::default()).unwrap();
    convert(cased_gml.to_str().unwrap(), dst, &options(|o| o.mode = WriteMode::Append)).unwrap();
    assert_eq!(columns(dst)["v"], DataType::Utf8);
    assert_eq!(read(dst).layers[0].features.len(), 3);
}

#[test]
fn sql_conversion_writes_lists_as_json_text() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("sql.parquet");
    let out = out.to_str().unwrap();
    convert(&data("cases.geojson"), out, &options(|o| o.translate.sql = Some("SELECT ints, strings FROM cases".into()))).unwrap();
    let cols = columns(out);
    assert_eq!(cols["ints"], DataType::Utf8);
    assert_eq!(cols["strings"], DataType::Utf8);
}
