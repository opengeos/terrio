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
        matches!(ds.array("value").unwrap().read().unwrap().data().unwrap(), wbraster::raster::RasterData::F32(v) if v.iter().all(|v|v.is_nan()))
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
    let writer = NetcdfWriter::create(&path, &schema(0)).unwrap();
    std::fs::write(&path, b"existing").unwrap();
    assert!(writer.close().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"existing");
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
    let ds=Dataset::from_schema_json(r#"{"dimensions":[{"name":"n","size":1099511627776}],"arrays":[{"name":"v","data_type":"Int64","dimensions":["n"],"attributes":{"exact":9007199254741001},"attribute_types":{"exact":"Int64"}}]}"#).unwrap();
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
