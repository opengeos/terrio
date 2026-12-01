//! Incremental NetCDF-4 behavior, independently of the optional raster drivers.
//! The external reference is netCDF-C 4.10.1 / HDF5 2.0.0; native comparison is documented
//! in docs/testing.md. These portable regressions run without those libraries.
use serde_json::json;
use terrio::DataType;
use terrio::multidim::{self, Array, ArrayAppend, ArrayInfo, Buffer, Dataset, Dimension, Group, NetcdfOptions, NetcdfWriter};

fn dim(name: &str, size: usize, unlimited: bool, coordinate: bool) -> Dimension {
    Dimension { name: name.into(), path: format!("/{name}"), size, unlimited, indexing_variable: coordinate.then(|| format!("/{name}")) }
}
fn declared(path: &str, data_type: DataType, dimensions: Vec<Dimension>, chunks: Vec<usize>, attributes: serde_json::Value) -> Array {
    Array::declare(ArrayInfo {
        name: path.rsplit('/').next().unwrap().into(),
        path: path.into(),
        data_type,
        dimensions,
        chunks: (!chunks.is_empty()).then_some(chunks),
        attributes,
        coordinates: vec![],
    })
    .unwrap()
}
fn schema(size: usize) -> Dataset {
    let time = dim("time", size, true, true);
    let x = dim("x", 5, false, true);
    let bounds = dim("bounds", 2, false, false);
    let mut root = Group::new("/");
    root.dimensions = vec![time.clone(), x.clone(), bounds.clone()];
    root.attributes = json!({"exact": 9007199254741001i64, "zero": 0});
    root.set_attribute_type("zero", DataType::I32).unwrap();
    root.arrays = vec![
        declared("/time", DataType::I64, vec![time.clone()], vec![3], json!({"units":"seconds since 1970-01-01"})),
        declared("/x", DataType::F64, vec![x.clone()], vec![3], json!({})),
        declared("/value", DataType::F32, vec![time.clone(), x.clone()], vec![3, 3], json!({"_FillValue":"NaN", "valid_range":[-1, 5]})),
        declared("/mask", DataType::U8, vec![time.clone(), x.clone()], vec![3, 3], json!({"_FillValue":255})),
        declared("/time_bounds", DataType::I64, vec![time.clone(), bounds], vec![3, 2], json!({})),
        declared("/crs", DataType::I32, vec![], vec![], json!({"epsg_code":4326})),
        declared("/covariance", DataType::I32, vec![x.clone(), x.clone()], vec![3, 3], json!({})),
    ];
    root.arrays[2].set_attribute_type("valid_range", DataType::F32).unwrap();
    let mut child = Group::new("/science");
    child.arrays.push(declared("/science/extra", DataType::I64, vec![time, x], vec![3, 3], json!({"_FillValue":-1})));
    root.groups.push(child);
    Dataset { driver: "Memory".into(), root }
}
fn i64s(shape: Vec<usize>, values: &[i64]) -> Buffer {
    Buffer { data_type: DataType::I64, shape, bytes: values.iter().flat_map(|v| v.to_le_bytes()).collect() }
}
fn batch(writer: &mut NetcdfWriter, count: usize, base: i64) {
    let time = i64s(vec![count], &(0..count).map(|i| base + i as i64).collect::<Vec<_>>());
    let value = Buffer {
        data_type: DataType::F32,
        shape: vec![count, 5],
        bytes: (0..count * 5).flat_map(|i| (i as f32 - 1.).to_le_bytes()).collect(),
    };
    let mask = Buffer { data_type: DataType::U8, shape: vec![count, 5], bytes: vec![0; count * 5] };
    let bounds = i64s(vec![count, 2], &vec![base; count * 2]);
    let extra = i64s(vec![count, 5], &vec![9007199254741001; count * 5]);
    writer
        .append(
            "time",
            &[
                ArrayAppend { array: "time", data: &time },
                ArrayAppend { array: "value", data: &value },
                ArrayAppend { array: "mask", data: &mask },
                ArrayAppend { array: "time_bounds", data: &bounds },
                ArrayAppend { array: "science/extra", data: &extra },
            ],
        )
        .unwrap();
}
#[test]
fn compressed_windows_are_order_independent_with_typed_fill_and_scalar() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("windows.nc");
    let schema = schema(4);
    assert!(schema.array("value").unwrap().read().is_err());
    let mut writer = NetcdfWriter::create_with_options(&path, &schema, NetcdfOptions { deflate: Some(1) }).unwrap();
    assert!(!path.exists());
    writer.write_window("mask", &[3, 4], &Buffer { data_type: DataType::U8, shape: vec![1, 1], bytes: vec![1] }).unwrap();
    writer
        .write_window("mask", &[1, 2], &Buffer { data_type: DataType::U8, shape: vec![3, 3], bytes: vec![0, 1, 0, 1, 0, 1, 0, 1, 0] })
        .unwrap();
    writer.write_window("mask", &[2, 3], &Buffer { data_type: DataType::U8, shape: vec![1, 2], bytes: vec![8, 9] }).unwrap();
    writer.write_window("crs", &[], &Buffer { data_type: DataType::I32, shape: vec![], bytes: 4326i32.to_le_bytes().to_vec() }).unwrap();
    assert!(writer.write_window("mask", &[4, 0], &Buffer { data_type: DataType::U8, shape: vec![1, 1], bytes: vec![0] }).is_err());
    assert!(writer.write_window("mask", &[0, 0], &i64s(vec![1, 1], &[5])).is_err());
    writer.close().unwrap();
    let ds = multidim::open(path.to_str().unwrap()).unwrap();
    assert_eq!(
        ds.array("mask").unwrap().read().unwrap().values().unwrap(),
        json!([255, 255, 255, 255, 255, 255, 255, 0, 1, 0, 255, 255, 1, 8, 9, 255, 255, 0, 1, 0])
    );
    assert_eq!(ds.array("crs").unwrap().read().unwrap().values().unwrap(), json!([4326]));
    assert!(
        matches!(ds.array("value").unwrap().read().unwrap().data().unwrap(), wbraster::raster::RasterData::F32(v) if v.iter().all(|v| v.is_nan()))
    );
    assert_eq!(ds.root.attribute_type("zero"), Some(DataType::I32));
    assert_eq!(ds.root.attributes["exact"], json!(9007199254741001i64));
    assert_eq!(ds.array("value").unwrap().attribute_type("valid_range"), Some(DataType::F32));
    assert_eq!(ds.array("science/extra").unwrap().info.dimensions[0].path, "/time");
    assert_eq!(ds.array("covariance").unwrap().info.dimensions.iter().map(|d| d.path.as_str()).collect::<Vec<_>>(), ["/x", "/x"]);
    assert!(NetcdfWriter::create(&path, &schema).is_err());
}
#[test]
fn append_reopens_empty_and_nonempty_files_and_preserves_prefixes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("records.nc");
    let mut writer = NetcdfWriter::create_with_options(&path, &schema(0), NetcdfOptions { deflate: Some(1) }).unwrap();
    batch(&mut writer, 2, 100);
    writer.close().unwrap();
    for (count, base) in [(2, 200), (1, 300)] {
        let mut writer = NetcdfWriter::open_update(&path).unwrap();
        batch(&mut writer, count, base);
        writer.close().unwrap();
    }
    let ds = multidim::open(path.to_str().unwrap()).unwrap();
    assert_eq!(ds.array("time").unwrap().read().unwrap().values().unwrap(), json!([100, 101, 200, 201, 300]));
    assert_eq!(ds.array("science/extra").unwrap().shape(), [5, 5]);
    assert_eq!(ds.array("science/extra").unwrap().read().unwrap().values().unwrap(), json!(vec![9007199254741001i64; 25]));
    assert_eq!(ds.array("value").unwrap().shape(), [5, 5]);
}
#[test]
fn rejected_batches_and_windows_do_not_mutate_extents_or_values() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("validation.nc");
    let mut writer = NetcdfWriter::create(&path, &schema(0)).unwrap();
    batch(&mut writer, 1, 100);
    writer.close().unwrap();
    let before = multidim::open(path.to_str().unwrap()).unwrap().array("time").unwrap().read().unwrap().bytes;
    let mut writer = NetcdfWriter::open_update(&path).unwrap();
    assert!(writer.append("time", &[ArrayAppend { array: "time", data: &i64s(vec![1], &[200]) }]).is_err());
    assert!(writer.append("x", &[]).is_err());
    assert!(writer.write_window("time", &[1], &i64s(vec![1], &[200])).is_err());
    batch(&mut writer, 1, 200);
    writer.close().unwrap();
    let time = multidim::open(path.to_str().unwrap()).unwrap().array("time").unwrap().read().unwrap();
    assert_eq!(&time.bytes[..before.len()], &before);
    assert_eq!(time.values().unwrap(), json!([100, 200]));
}
#[test]
fn new_writers_discard_unclosed_output_and_refuse_racing_destinations() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("staged.nc");
    drop(NetcdfWriter::create(&path, &schema(0)).unwrap());
    assert!(!path.exists());
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    let writer = NetcdfWriter::create(&path, &schema(0)).unwrap();
    std::fs::write(&path, b"existing").unwrap();
    assert!(writer.close().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"existing");
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}
#[test]
fn prior_byte_encoder_files_keep_v1_chunk_prefixes_on_append() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("prior.nc");
    let mut ds = schema(2);
    fn fill(g: &mut Group) {
        for array in &mut g.arrays {
            let info = array.info.clone();
            let n = info.dimensions.iter().map(|d| d.size).product::<usize>() * info.data_type.size_bytes();
            *array = Array::from_bytes(info, vec![0; n]).unwrap();
        }
        for child in &mut g.groups {
            fill(child);
        }
    }
    fill(&mut ds.root);
    std::fs::write(&path, ds.to_netcdf_bytes().unwrap()).unwrap();
    let mut writer = NetcdfWriter::open_update(&path).unwrap();
    batch(&mut writer, 2, 200);
    writer.close().unwrap();
    let mut writer = NetcdfWriter::open_update(&path).unwrap();
    batch(&mut writer, 1, 300);
    writer.close().unwrap();
    assert_eq!(
        multidim::open(path.to_str().unwrap()).unwrap().array("time").unwrap().read().unwrap().values().unwrap(),
        json!([0, 0, 200, 201, 300])
    );
}

#[test]
fn rejected_only_sessions_and_empty_windows_preserve_the_original_file_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("no-op.nc");
    let writer = NetcdfWriter::create(&path, &schema(1)).unwrap();
    writer.close().unwrap();
    let before = std::fs::read(&path).unwrap();
    let mut writer = NetcdfWriter::open_update(&path).unwrap();
    assert!(writer.append("time", &[ArrayAppend { array: "time", data: &i64s(vec![1], &[500]) }]).is_err());
    assert!(writer.write_window("mask", &[0, 0], &i64s(vec![1, 1], &[0])).is_err());
    writer.write_window("mask", &[1, 0], &Buffer { data_type: DataType::U8, shape: vec![0, 5], bytes: vec![] }).unwrap();
    writer.close().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn record_append_extends_dimension_only_scales() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("dimension-only.nc");
    let mut root = Group::new("/");
    let time = dim("time", 0, true, false);
    root.dimensions.push(time.clone());
    root.arrays.push(declared("/value", DataType::I64, vec![time], vec![3], json!({})));
    let mut writer = NetcdfWriter::create(&path, &Dataset { driver: "Memory".into(), root }).unwrap();
    writer.append("time", &[ArrayAppend { array: "value", data: &i64s(vec![2], &[-1, 9007199254741001]) }]).unwrap();
    writer.close().unwrap();
    let mut writer = NetcdfWriter::open_update(&path).unwrap();
    writer.append("time", &[ArrayAppend { array: "value", data: &i64s(vec![1], &[0]) }]).unwrap();
    writer.close().unwrap();
    let ds = multidim::open(path.to_str().unwrap()).unwrap();
    assert_eq!(ds.root.dimensions[0].size, 3);
    assert_eq!(ds.array("value").unwrap().read().unwrap().values().unwrap(), json!([-1, 9007199254741001i64, 0]));
}

#[test]
fn shared_json_schema_declares_no_payload_and_rejects_mistyped_attributes() {
    let ds = Dataset::from_schema_json(
        r#"{"dimensions":[{"name":"n","size":1099511627776}],"arrays":[{"name":"v","data_type":"Int64","dimensions":["n"],"attributes":{"exact":9007199254741001},"attribute_types":{"exact":"Int64"}}]}"#,
    )
    .unwrap();
    assert_eq!(ds.array("v").unwrap().shape(), [1099511627776]);
    assert!(ds.array("v").unwrap().read().is_err());
    assert!(
        Dataset::from_schema_json(
            r#"{"arrays":[{"name":"v","data_type":"Byte","attributes":{"range":256},"attribute_types":{"range":"Byte"}}]}"#
        )
        .is_err()
    );
    assert!(Dataset::from_schema_json(r#"{"arrays":[{"name":"v","data_type":"Byte","dimensions":["missing"]}]}"#).is_err());
    assert!(Dataset::from_schema_json(r#"{"dimensions":[],"typo":true}"#).is_err());
}

#[test]
fn declared_empty_arrays_and_empty_views_have_no_readable_payload() {
    for size in [0, 3] {
        let array = declared("/v", DataType::U8, vec![dim("n", size, false, false)], vec![], json!({}));
        assert!(array.view().slice_axis(0, 0, 0, 1).unwrap().read().is_err());
        if size == 0 {
            assert!(array.read().is_err());
        }
        let backed = Array::from_bytes(array.info, vec![0; size]).unwrap();
        let empty = backed.view().slice_axis(0, 0, 0, 1).unwrap().read().unwrap();
        assert_eq!(empty.shape, [0]);
        assert!(empty.bytes.is_empty());
    }
}

#[test]
fn fill_attribute_type_must_match_the_array_before_creating_output() {
    let mut array = declared("/v", DataType::U8, vec![], vec![], json!({"_FillValue":255}));
    assert!(array.set_attribute_type("_FillValue", DataType::I64).is_err());
    array.set_attribute_type("_FillValue", DataType::U8).unwrap();
    // A recorded fill type that differs from the array type, as netCDF-C files may store, is
    // written in the array type when the value is representable there.
    array.info.data_type = DataType::U16;
    let mut root = Group::new("/");
    root.arrays.push(array);
    let dataset = Dataset { driver: "Memory".into(), root };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("cast.nc");
    NetcdfWriter::create(&path, &dataset).unwrap().close().unwrap();
    let written = multidim::open(path.to_str().unwrap()).unwrap();
    assert_eq!(written.array("v").unwrap().attribute_type("_FillValue"), Some(DataType::U16));
    assert_eq!(written.array("v").unwrap().info.attributes["_FillValue"], json!(255));
    for kind in ["Int64", "UInt16"] {
        let schema =
            json!({"arrays":[{"name":"v","data_type":"Byte","attributes":{"_FillValue":255},"attribute_types":{"_FillValue":kind}}]});
        assert!(Dataset::from_schema_json(&schema.to_string()).is_err());
    }
    let schema = r#"{"attributes":{"_FillValue":255},"attribute_types":{"_FillValue":"Int64"},"arrays":[{"name":"v","data_type":"Byte","attributes":{"_FillValue":255},"attribute_types":{"_FillValue":"Byte"}}]}"#;
    assert!(Dataset::from_schema_json(schema).is_ok());
}

#[cfg(feature = "zarr")]
#[test]
fn imported_fill_attribute_types_are_cast_to_the_array_type_when_representable() {
    let store = |fill: u32| {
        multidim::open_zarr_store(vec![
            (".zgroup".into(), br#"{"zarr_format":2}"#.to_vec()),
            (
                "v/.zarray".into(),
                br#"{"zarr_format":2,"shape":[1],"chunks":[1],"dtype":"|u1","compressor":null,"fill_value":null,"order":"C","filters":null}"#
                    .to_vec(),
            ),
            (
                "v/.zattrs".into(),
                format!(r#"{{"_ARRAY_DIMENSIONS":["n"],"_FillValue":{fill},"_terrio_attribute_types":{{"_FillValue":"Int64"}}}}"#).into_bytes(),
            ),
            ("v/0".into(), vec![0]),
        ])
        .unwrap()
    };
    let dataset = store(255);
    assert_eq!(dataset.array("v").unwrap().attribute_type("_FillValue"), Some(DataType::I64));
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("cast-import.nc");
    dataset.write(path.to_str().unwrap()).unwrap();
    let check = |ds: &Dataset| {
        let v = ds.array("v").unwrap();
        assert_eq!(v.attribute_type("_FillValue"), Some(DataType::U8));
        assert_eq!(v.info.attributes["_FillValue"], json!(255));
    };
    check(&multidim::open(path.to_str().unwrap()).unwrap());
    check(&multidim::open_bytes(&dataset.to_netcdf_bytes().unwrap()).unwrap());
    check(&multidim::open_zarr_store(dataset.to_zarr_store().unwrap()).unwrap());
    // A fill value the array type cannot represent is still refused before output exists.
    let unrepresentable = store(300);
    let refused = temp.path().join("refused.nc");
    assert!(unrepresentable.write(refused.to_str().unwrap()).is_err());
    assert!(unrepresentable.to_netcdf_bytes().is_err());
    assert!(unrepresentable.to_zarr_store().is_err());
    assert!(!refused.exists());
}

fn auxiliary_schema() -> Dataset {
    let mut root = Group::new("/");
    let dimensions = vec![dim("y", 2, false, true), dim("x", 3, false, true)];
    root.dimensions = dimensions.clone();
    for dimension in &dimensions {
        root.arrays.push(declared(&dimension.path, DataType::I64, vec![dimension.clone()], vec![], json!({})));
    }
    root.arrays.push(declared("/lat", DataType::I64, dimensions.clone(), vec![], json!({"standard_name":"latitude"})));
    root.arrays.push(declared("/lon", DataType::I64, dimensions.clone(), vec![], json!({"standard_name":"longitude"})));
    root.arrays.push(declared("/height", DataType::I64, vec![], vec![], json!({"standard_name":"height"})));
    let mut science = Group::new("/science");
    let mut value = declared("/science/value", DataType::I64, dimensions, vec![], json!({}));
    value.info.coordinates = ["/y", "/x", "/lat", "/lon", "/height"].map(str::to_owned).to_vec();
    science.arrays.push(value);
    root.groups.push(science);
    Dataset { driver: "Memory".into(), root }
}

fn check_auxiliaries(dataset: &Dataset, expected: &str) {
    let value = dataset.array("science/value").unwrap();
    assert_eq!(value.info.attributes["coordinates"], expected);
    let mut coordinates = value.info.coordinates.clone();
    coordinates.sort();
    assert_eq!(coordinates, ["/height", "/lat", "/lon", "/x", "/y"]);
    assert!(dataset.array("x").unwrap().info.attributes.get("coordinates").is_none());
}

#[test]
fn auxiliary_coordinates_survive_create_snapshot_bytes_and_zarr() {
    for explicit in [None, Some("lat lon height x y"), Some("../height /lon ../lat /x /y lat")] {
        let mut schema = auxiliary_schema();
        if let Some(raw) = explicit {
            schema.root.groups[0].arrays[0].info.attributes["coordinates"] = json!(raw);
        }
        let expected = explicit.unwrap_or("height lat lon");
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("auxiliary.nc");
        NetcdfWriter::create(&path, &schema).unwrap().close().unwrap();
        let opened = multidim::open(path.to_str().unwrap()).unwrap();
        check_auxiliaries(&opened, expected);
        fn back_arrays(group: &mut Group) {
            for array in &mut group.arrays {
                let bytes = vec![0; array.shape().iter().product::<usize>() * array.info.data_type.size_bytes()];
                *array = Array::from_bytes(array.info.clone(), bytes).unwrap();
            }
            for child in &mut group.groups {
                back_arrays(child);
            }
        }
        // Export the original model too: reopening the native file has already synthesized
        // the attribute and would hide an omission confined to another export path.
        back_arrays(&mut schema.root);
        check_auxiliaries(&multidim::open_bytes(&schema.to_netcdf_bytes().unwrap()).unwrap(), expected);
        let copy = temp.path().join("snapshot.nc");
        schema.write(copy.to_str().unwrap()).unwrap();
        check_auxiliaries(&multidim::open(copy.to_str().unwrap()).unwrap(), expected);
        check_auxiliaries(&multidim::open_bytes(&opened.to_netcdf_bytes().unwrap()).unwrap(), expected);
        #[cfg(feature = "zarr")]
        {
            let store = temp.path().join("auxiliary.zarr");
            schema.write(store.to_str().unwrap()).unwrap();
            check_auxiliaries(&multidim::open(store.to_str().unwrap()).unwrap(), expected);
            check_auxiliaries(&multidim::open_zarr_store(schema.to_zarr_store().unwrap()).unwrap(), expected);
            check_auxiliaries(&multidim::open_zarr_store(opened.to_zarr_store().unwrap()).unwrap(), expected);
        }
    }
}

#[test]
fn model_only_auxiliaries_use_local_names_unless_a_group_shadows_them() {
    let mut schema = auxiliary_schema();
    let science = &mut schema.root.groups[0];
    science.arrays[0].info.coordinates = ["y", "x", "../lat", "../lon", "height"].map(str::to_owned).to_vec();
    science.arrays.push(declared("/science/lat", DataType::I64, vec![], vec![], json!({})));
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("model-shadow.nc");
    NetcdfWriter::create(&path, &schema).unwrap().close().unwrap();
    check_auxiliaries(&multidim::open(path.to_str().unwrap()).unwrap(), "height /lat lon");
}

#[test]
fn imported_partially_resolved_auxiliaries_keep_dangling_attribute_tokens() {
    let mut schema = auxiliary_schema();
    let value = &mut schema.root.groups[0].arrays[0];
    value.info.coordinates.clear();
    value.info.attributes["coordinates"] = json!("lat missing");
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("attribute-only.nc");
    NetcdfWriter::create(&path, &schema).unwrap().close().unwrap();
    let imported = multidim::open(path.to_str().unwrap()).unwrap();
    assert!(imported.array("science/value").unwrap().info.coordinates.contains(&"/lat".into()));
    // The unresolved token is copied verbatim, as before model coordinates were reconciled.
    let bytes = multidim::open_bytes(&imported.to_netcdf_bytes().unwrap()).unwrap();
    assert_eq!(bytes.array("science/value").unwrap().info.attributes["coordinates"], json!("lat missing"));
    let copy = temp.path().join("copied.nc");
    imported.write(copy.to_str().unwrap()).unwrap();
    let copied = multidim::open(copy.to_str().unwrap()).unwrap();
    assert_eq!(copied.array("science/value").unwrap().info.attributes["coordinates"], json!("lat missing"));
    assert!(copied.array("science/value").unwrap().info.coordinates.contains(&"/lat".into()));
}

#[test]
fn generated_auxiliary_tokens_refuse_whitespace_but_allow_safe_local_names_in_spaced_groups() {
    fn scalar(path: &str) -> Array {
        Array::from_bytes(declared(path, DataType::I64, vec![], vec![], json!({})).info, vec![0; 8]).unwrap()
    }
    for (spaced_basename, shadowed) in [(true, false), (false, true), (false, false)] {
        let mut root = Group::new("/");
        let auxiliary = if spaced_basename { "/aux coord" } else { "/spaced group/lat" };
        let mut value = scalar(if spaced_basename { "/value" } else { "/spaced group/nested/value" });
        value.info.coordinates.push(auxiliary.into());
        let value_path = value.info.path.clone();
        if spaced_basename {
            root.arrays = vec![scalar(auxiliary), value];
        } else {
            let mut parent = Group::new("/spaced group");
            parent.arrays.push(scalar(auxiliary));
            let mut child = Group::new("/spaced group/nested");
            child.arrays.push(value);
            if shadowed {
                child.arrays.push(scalar("/spaced group/nested/lat"));
            }
            parent.groups.push(child);
            root.groups.push(parent);
        }
        let dataset = Dataset { driver: "Memory".into(), root };
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tokens.nc");
        if spaced_basename || shadowed {
            let error = match NetcdfWriter::create(&path, &dataset) {
                Ok(_) => panic!("unencodable coordinate reference was accepted"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("coordinate reference containing whitespace"), "{error}");
            assert!(dataset.write(path.to_str().unwrap()).is_err());
            assert!(dataset.to_netcdf_bytes().is_err());
            #[cfg(feature = "zarr")]
            assert!(dataset.to_zarr_store().is_err());
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        } else {
            NetcdfWriter::create(&path, &dataset).unwrap().close().unwrap();
            for opened in
                [multidim::open(path.to_str().unwrap()).unwrap(), multidim::open_bytes(&dataset.to_netcdf_bytes().unwrap()).unwrap()]
            {
                let array = opened.array(&value_path).unwrap();
                assert_eq!(array.info.attributes["coordinates"], "lat");
                assert_eq!(array.info.coordinates, [auxiliary]);
            }
            #[cfg(feature = "zarr")]
            assert_eq!(
                multidim::open_zarr_store(dataset.to_zarr_store().unwrap()).unwrap().array(&value_path).unwrap().info.coordinates,
                [auxiliary]
            );
        }
    }
}

#[test]
fn coordinate_conflicts_and_unresolved_model_references_reject_before_publication() {
    for (model, explicit) in [
        (vec!["/lat", "/lon", "/height"], json!("lat lon height")),
        (vec!["/lat", "/missing"], json!("/lat")),
        (vec!["/lat"], json!("missing")),
        (vec!["/lat"], json!("/lon")),
        (vec!["/lat"], json!(42)),
    ] {
        let mut schema = auxiliary_schema();
        let science = &mut schema.root.groups[0];
        science.arrays[0].info.coordinates = model.into_iter().map(str::to_owned).collect();
        science.arrays[0].info.attributes["coordinates"] = explicit;
        science.arrays.push(declared("/science/lat", DataType::I64, vec![], vec![], json!({})));
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("conflict.nc");
        assert!(NetcdfWriter::create(&path, &schema).is_err());
        assert!(schema.write(path.to_str().unwrap()).is_err());
        assert!(schema.to_netcdf_bytes().is_err());
        #[cfg(feature = "zarr")]
        assert!(schema.to_zarr_store().is_err());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}

#[test]
fn explicit_auxiliaries_keep_attribute_only_and_shadowed_absolute_references() {
    for model in [vec![], vec!["/x", "/y"], vec!["/x", "/y", "/lat", "/lon", "/height"]] {
        let mut schema = auxiliary_schema();
        let science = &mut schema.root.groups[0];
        science.arrays[0].info.coordinates = model.into_iter().map(str::to_owned).collect();
        science.arrays[0].info.attributes["coordinates"] = json!("/lat ../lon /height");
        science.arrays.push(declared("/science/lat", DataType::I64, vec![], vec![], json!({})));
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("absolute.nc");
        NetcdfWriter::create(&path, &schema).unwrap().close().unwrap();
        check_auxiliaries(&multidim::open(path.to_str().unwrap()).unwrap(), "/lat ../lon /height");
    }
}

#[cfg(unix)]
#[test]
fn new_netcdf_outputs_follow_file_creation_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let child_parent = std::env::var_os("TERRIO_NETCDF_PERMISSIONS_PARENT").map(std::path::PathBuf::from);
    let temp = child_parent.is_none().then(|| tempfile::tempdir().unwrap());
    let directory = child_parent.as_deref().unwrap_or_else(|| temp.as_ref().unwrap().path());
    let ordinary = directory.join("ordinary");
    std::fs::File::create(&ordinary).unwrap();
    let expected = std::fs::metadata(&ordinary).unwrap().permissions().mode() & 0o777;
    let path = directory.join("incremental.nc");
    let writer = NetcdfWriter::create(&path, &schema(0)).unwrap();
    let staging = std::fs::read_dir(directory).unwrap().map(|e| e.unwrap().path()).find(|p| p.is_dir()).unwrap();
    assert_eq!(std::fs::metadata(staging).unwrap().permissions().mode() & 0o777, 0o700);
    writer.close().unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, expected);
    // Owner-bit masks can intentionally make the final files unreadable. Snapshot a
    // readable source rather than reopening a file whose final mode removes owner read.
    let streamed = directory.join("streamed.nc");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_unsigned/valid_range.nc");
    multidim::open(fixture.to_str().unwrap()).unwrap().write(streamed.to_str().unwrap()).unwrap();
    assert_eq!(std::fs::metadata(streamed).unwrap().permissions().mode() & 0o777, expected);
    let buffered = directory.join("buffered.nc");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_user_defined/user_defined_attrs.nc");
    multidim::open(fixture.to_str().unwrap()).unwrap().write(buffered.to_str().unwrap()).unwrap();
    assert_eq!(std::fs::metadata(buffered).unwrap().permissions().mode() & 0o777, expected);
    assert_eq!(std::fs::read_dir(directory).unwrap().count(), 4);
    if child_parent.is_none() {
        for mask in ["022", "027", "077", "0200", "0700"] {
            // Prepare an accessible parent before the child changes its own umask.
            let child_directory = tempfile::tempdir_in(directory).unwrap();
            let status = std::process::Command::new("sh")
                .args([
                    "-c",
                    "umask \"$1\"; exec \"$2\" --exact new_netcdf_outputs_follow_file_creation_permissions --nocapture",
                    "netcdf-permissions",
                    mask,
                ])
                .arg(std::env::current_exe().unwrap())
                .env("TERRIO_NETCDF_PERMISSIONS_PARENT", child_directory.path())
                .status()
                .unwrap();
            assert!(status.success(), "creation permissions under umask {mask}");
        }
    }
}

#[test]
fn child_shadowed_dimensions_preserve_explicit_parent_scale_identity() {
    let schema = Dataset::from_schema_json(
        r#"{
        "dimensions":[{"name":"x","size":3,"indexing_variable":"x"}],
        "arrays":[{"name":"x","data_type":"Int64","dimensions":["x"]}],
        "groups":[{"name":"g","dimensions":[{"name":"x","size":3,"indexing_variable":"x"}],
        "arrays":[{"name":"x","data_type":"Int64","dimensions":["x"]},
        {"name":"parent_values","data_type":"Int64","dimensions":["/x"]},
        {"name":"child_values","data_type":"Int64","dimensions":["x"]}]}]
    }"#,
    )
    .unwrap();
    assert_eq!(schema.array("g/parent_values").unwrap().info.dimensions[0].path, "/x");
    assert_eq!(schema.array("g/child_values").unwrap().info.dimensions[0].path, "/g/x");
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("shadowed.nc");
    let mut writer = NetcdfWriter::create(&path, &schema).unwrap();
    writer.write_window("x", &[0], &i64s(vec![3], &[1, 2, 3])).unwrap();
    writer.write_window("g/x", &[0], &i64s(vec![3], &[10, 20, 30])).unwrap();
    writer.write_window("g/parent_values", &[0], &i64s(vec![3], &[4, 5, 6])).unwrap();
    writer.close().unwrap();
    let opened = multidim::open(path.to_str().unwrap()).unwrap();
    assert_eq!(opened.array("g/parent_values").unwrap().info.dimensions[0].path, "/x");
    assert_eq!(opened.array("g/child_values").unwrap().info.dimensions[0].path, "/g/x");
    let copy = temp.path().join("copy.nc");
    opened.write(copy.to_str().unwrap()).unwrap();
    let copied = multidim::open(copy.to_str().unwrap()).unwrap();
    assert_eq!(copied.array("g/parent_values").unwrap().info.dimensions[0].path, "/x");
    assert_eq!(copied.array("g/child_values").unwrap().info.dimensions[0].path, "/g/x");
    let mut writer = NetcdfWriter::open_update(&copy).unwrap();
    writer.write_window("g/parent_values", &[1], &i64s(vec![1], &[99])).unwrap();
    writer.close().unwrap();
    assert_eq!(
        multidim::open(copy.to_str().unwrap()).unwrap().array("g/parent_values").unwrap().read().unwrap().values().unwrap(),
        json!([4, 99, 6])
    );
}

#[test]
fn nonleading_record_axis_preserves_each_row_across_appends_and_reopens() {
    let schema = Dataset::from_schema_json(
        r#"{
        "dimensions":[{"name":"row","size":2},{"name":"time","size":0,"unlimited":true,"indexing_variable":"time"}],
        "arrays":[{"name":"time","data_type":"Int64","dimensions":["time"],"chunks":[3]},
        {"name":"grid","data_type":"Int64","dimensions":["row","time"],"chunks":[1,3]}]
    }"#,
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("inner-record.nc");
    for (index, (times, values)) in
        [(vec![100, 101], vec![1, 2, 11, 12]), (vec![102, 103], vec![3, 4, 13, 14]), (vec![104], vec![5, 15])].into_iter().enumerate()
    {
        let mut writer = if index == 0 {
            NetcdfWriter::create_with_options(&path, &schema, NetcdfOptions { deflate: Some(1) }).unwrap()
        } else {
            NetcdfWriter::open_update(&path).unwrap()
        };
        let time = i64s(vec![times.len()], &times);
        let grid = i64s(vec![2, times.len()], &values);
        writer.append("time", &[ArrayAppend { array: "time", data: &time }, ArrayAppend { array: "grid", data: &grid }]).unwrap();
        writer.close().unwrap();
    }
    let ds = multidim::open(path.to_str().unwrap()).unwrap();
    assert_eq!(ds.array("grid").unwrap().shape(), [2, 5]);
    assert_eq!(ds.array("grid").unwrap().read().unwrap().values().unwrap(), json!([1, 2, 3, 4, 5, 11, 12, 13, 14, 15]));
}

#[test]
fn interrupted_creation_after_append_never_publishes_a_destination() {
    const CHILD_PATH: &str = "TERRIO_TEST_INTERRUPTED_NETCDF_STAGE";
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        let mut writer = NetcdfWriter::create(std::path::Path::new(&path), &schema(0)).unwrap();
        batch(&mut writer, 2, 100);
        // Exit without running destructors or finalizing metadata, as on process interruption.
        std::process::exit(19);
    }
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("interrupted.nc");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "interrupted_creation_after_append_never_publishes_a_destination"])
        .env(CHILD_PATH, &path)
        .output()
        .unwrap()
        .status;
    assert_eq!(status.code(), Some(19));
    assert!(!path.exists());
}

fn filter_fixture(name: &str, temp: &tempfile::TempDir) -> std::path::PathBuf {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_filters").join(name);
    let path = temp.path().join(name);
    std::fs::copy(source, &path).unwrap();
    path
}

fn i32s(values: &[i32]) -> Buffer {
    Buffer { data_type: DataType::I32, shape: vec![values.len()], bytes: values.iter().flat_map(|v| v.to_le_bytes()).collect() }
}

#[test]
fn updates_keep_native_filters_and_netcdf_bookkeeping_attributes() {
    let temp = tempfile::tempdir().unwrap();
    let path = filter_fixture("lossless.nc", &temp);
    let summary = |path: &std::path::Path| {
        let file = rust_hdf5::H5File::open(path).unwrap();
        let value = file.dataset("value").unwrap();
        let filters: Vec<_> = value.filters().unwrap().iter().map(|f| (f.id, f.cd_values.clone())).collect();
        let mut root = file.attr_names().unwrap();
        let mut time = file.dataset("time").unwrap().attr_names().unwrap();
        let mut attributes = value.attr_names().unwrap();
        root.sort();
        time.sort();
        attributes.sort();
        (filters, root, time, attributes)
    };
    let before = summary(&path);
    assert_eq!(before.0.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [2, 1, 3]);
    let mut writer = NetcdfWriter::open_update(&path).unwrap();
    writer.write_window("value", &[1], &i32s(&[99])).unwrap();
    writer.append("time", &[ArrayAppend { array: "time", data: &i32s(&[4]) }, ArrayAppend { array: "value", data: &i32s(&[40]) }]).unwrap();
    writer.close().unwrap();
    assert_eq!(summary(&path), before);
    let ds = multidim::open(path.to_str().unwrap()).unwrap();
    assert_eq!(ds.array("value").unwrap().read().unwrap().values().unwrap(), json!([0, 99, 20, 30, 40]));
    assert_eq!(ds.array("value").unwrap().info.attributes["units"], json!("m"));
}

#[test]
fn updates_refuse_filters_the_backend_cannot_encode_before_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let path = filter_fixture("zstd.nc", &temp);
    let before = std::fs::read(&path).unwrap();
    let error = NetcdfWriter::open_update(&path).err().expect("zstd-filtered array is refused");
    assert!(matches!(error, terrio::Error::Unsupported(_)), "{error}");
    assert!(error.to_string().contains("32015"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn updates_refuse_unsupported_payload_variables_before_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let path = filter_fixture("string_variable.nc", &temp);
    let before = std::fs::read(&path).unwrap();
    let error = NetcdfWriter::open_update(&path).err().expect("string variable is refused");
    assert!(matches!(error, terrio::Error::Unsupported(_)), "{error}");
    assert!(error.to_string().contains("/label"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn imported_netcdf_fill_of_another_type_is_written_in_the_variable_type() {
    let temp = tempfile::tempdir().unwrap();
    let path = filter_fixture("fill_type_mismatch.nc", &temp);
    let imported = multidim::open(path.to_str().unwrap()).unwrap();
    assert_eq!(imported.array("value").unwrap().attribute_type("_FillValue"), Some(DataType::I32));
    let check = |ds: &Dataset| {
        let value = ds.array("value").unwrap();
        assert_eq!(value.info.data_type, DataType::I16);
        assert_eq!(value.attribute_type("_FillValue"), Some(DataType::I16));
        assert_eq!(value.info.attributes["_FillValue"], json!(-999));
    };
    let copy = temp.path().join("copy.nc");
    imported.write(copy.to_str().unwrap()).unwrap();
    check(&multidim::open(copy.to_str().unwrap()).unwrap());
    check(&multidim::open_bytes(&imported.to_netcdf_bytes().unwrap()).unwrap());
}

#[test]
fn snapshots_refuse_invalid_chunk_shapes_instead_of_looping() {
    let temp = tempfile::tempdir().unwrap();
    let path = filter_fixture("lossless.nc", &temp);
    for chunks in [vec![0], vec![2, 2]] {
        let mut dataset = multidim::open(path.to_str().unwrap()).unwrap();
        fn set(group: &mut Group, chunks: &[usize]) {
            for array in &mut group.arrays {
                if array.info.path == "/value" {
                    array.info.chunks = Some(chunks.to_vec());
                }
            }
        }
        set(&mut dataset.root, &chunks);
        let copy = temp.path().join("copy.nc");
        let error = dataset.write(copy.to_str().unwrap()).expect_err("invalid chunks are refused");
        assert!(error.to_string().contains("chunks"), "{error}");
        assert!(!copy.exists());
        assert!(dataset.to_netcdf_bytes().is_err());
    }
}
