use serde_json::json;
use terrio::{
    DataType,
    multidim::{Array, ArrayInfo, Dataset, Dimension, Group},
};

fn dataset() -> Dataset {
    let mut root = Group::new("/");
    root.attributes = json!({"title":"multidimensional test","Conventions":"CF-1.8"});
    for (name, size, unlimited) in [("time", 3, true), ("y", 2, false), ("x", 4, false)] {
        root.dimensions.push(Dimension {
            name: name.into(),
            path: format!("/{name}"),
            size,
            unlimited,
            indexing_variable: Some(format!("/{name}")),
        });
    }
    for d in &root.dimensions {
        let values: Vec<i64> = (0..d.size).map(|n| n as i64).collect();
        root.arrays.push(
            Array::from_bytes(
                ArrayInfo {
                    name: d.name.clone(),
                    path: d.path.clone(),
                    data_type: DataType::I64,
                    dimensions: vec![d.clone()],
                    chunks: Some(vec![1]),
                    attributes: if d.name == "time" { json!({"units":"hours since 2000-01-01"}) } else { json!({}) },
                    coordinates: vec![d.path.clone()],
                },
                values.iter().flat_map(|n| n.to_le_bytes()).collect(),
            )
            .unwrap(),
        );
    }
    let data: Array = Array::from_bytes(
        ArrayInfo {
            name: "temperature".into(),
            path: "/temperature".into(),
            data_type: DataType::I64,
            dimensions: root.dimensions.clone(),
            chunks: Some(vec![1, 2, 2]),
            attributes: json!({"units":"K","_FillValue":-9999}),
            coordinates: root.dimensions.iter().map(|d| d.path.clone()).collect(),
        },
        (0i64..24).flat_map(i64::to_le_bytes).collect(),
    )
    .unwrap();
    root.arrays.push(data);
    let mut child = Group::new("/science");
    child.attributes = json!({"instrument":"test"});
    let mut array = root.arrays.last().unwrap().clone();
    array.info.path = "/science/temperature".into();
    child.arrays.push(array);
    root.groups.push(child);
    Dataset { driver: "Memory".into(), root }
}
#[test]
fn native_typed_lazy_views_slice_index_and_transpose() {
    let ds = dataset();
    let a = ds.array("temperature").unwrap();
    let view = a.view().isel("time", 2).unwrap().slice("x", 1, 2, 2).unwrap().transpose(&[1, 0]).unwrap();
    assert_eq!(view.shape(), [2, 2]);
    assert_eq!(view.dimensions().iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["x", "y"]);
    let b = view.read().unwrap();
    assert_eq!(b.values().unwrap(), json!([17, 21, 19, 23]));
    assert_eq!(a.view().shape(), [3, 2, 4]);
    let empty = a.view().slice("x", 4, 0, 1).unwrap().read().unwrap();
    assert!(empty.bytes.is_empty());
    assert_eq!(empty.shape, [3, 2, 0]);
    assert!(a.view().slice("x", 0, 1, 0).is_err());
    assert!(a.view().isel("time", 3).is_err());
    assert!(a.view().transpose(&[0, 0, 2]).is_err());
    assert!(ds.array("missing").is_err());
}
#[test]
fn scalar_and_large_integer_values_are_exact() {
    let a = Array::from_bytes(
        ArrayInfo {
            name: "n".into(),
            path: "/n".into(),
            data_type: DataType::U64,
            dimensions: vec![],
            chunks: None,
            attributes: json!({}),
            coordinates: vec![],
        },
        u64::MAX.to_le_bytes().to_vec(),
    )
    .unwrap();
    assert_eq!(a.read().unwrap().values().unwrap(), json!([u64::MAX]));
    assert!(a.read().unwrap().shape.is_empty());
}
#[cfg(all(feature = "netcdf-hdf5", feature = "zarr"))]
#[test]
fn netcdf_zarr_round_trip_preserves_groups_coordinates_chunks_and_unlimited_axes() {
    let dir = tempfile::tempdir().unwrap();
    let nc = dir.path().join("source.nc");
    let zarr = dir.path().join("cube.zarr");
    let back = dir.path().join("back.nc");
    let original = dataset();
    original.write(nc.to_str().unwrap()).unwrap();
    let n = terrio::multidim::open(nc.to_str().unwrap()).unwrap();
    assert_eq!(n.array("temperature").unwrap().shape(), [3, 2, 4]);
    assert_eq!(n.array("temperature").unwrap().info.chunks, Some(vec![1, 2, 2]));
    assert!(n.root.dimensions.iter().any(|d| d.name == "time" && d.unlimited));
    assert_eq!(n.array("science/temperature").unwrap().info.dimensions[0].path, "/time");
    n.write(zarr.to_str().unwrap()).unwrap();
    let z = terrio::multidim::open(zarr.to_str().unwrap()).unwrap();
    assert!(z.root.dimensions.iter().any(|d| d.name == "time" && d.unlimited));
    assert_eq!(z.array("science/temperature").unwrap().info.dimensions[0].path, "/time");
    assert_eq!(z.array("temperature").unwrap().read().unwrap().bytes, original.array("temperature").unwrap().read().unwrap().bytes);
    z.write(back.to_str().unwrap()).unwrap();
    let b = terrio::multidim::open(back.to_str().unwrap()).unwrap();
    assert_eq!(b.array("temperature").unwrap().info.chunks, Some(vec![1, 2, 2]));
    assert!(b.root.dimensions.iter().any(|d| d.name == "time" && d.unlimited));
    for a in original.root.arrays_recursive() {
        assert_eq!(b.array(&a.info.path).unwrap().read().unwrap().bytes, a.read().unwrap().bytes);
    }
    let bytes = std::fs::read(&nc).unwrap();
    let memory = terrio::multidim::open_bytes(&bytes).unwrap();
    let mut userblock = vec![0; 512];
    userblock.extend_from_slice(&bytes);
    let prefixed = terrio::multidim::open_bytes(&userblock).unwrap();
    drop(userblock);
    assert_eq!(prefixed.array("temperature").unwrap().read().unwrap().bytes, memory.array("temperature").unwrap().read().unwrap().bytes);
    drop(bytes);
    assert_eq!(
        memory.array("temperature").unwrap().view().isel("time", 1).unwrap().read().unwrap().values().unwrap(),
        json!((8..16).collect::<Vec<_>>())
    );
    assert!(original.write(nc.to_str().unwrap()).is_err());
}

#[cfg(feature = "zarr")]
#[test]
fn in_memory_store_prefixes_and_array_lifetimes() {
    let original = dataset();
    let files = original.to_zarr_store().unwrap().into_iter().map(|(name, bytes)| (format!("outer/cube.zarr/{name}"), bytes)).collect();
    let opened = terrio::multidim::open_zarr_store(files).unwrap();
    let handle = opened.array("temperature").unwrap();
    drop(opened);
    assert_eq!(handle.view().isel("time", 1).unwrap().read().unwrap().values().unwrap(), json!((8..16).collect::<Vec<_>>()));
}
#[test]
fn snapshots_reject_invalid_or_duplicate_paths() {
    let mut original = dataset();
    let first = original.root.arrays[0].clone();
    original.root.arrays.push(first);
    assert!(original.to_netcdf_bytes().unwrap_err().to_string().contains("unique"));
    let mut original = dataset();
    original.root.arrays[0].info.path = "/../escape".into();
    assert!(original.to_netcdf_bytes().is_err());
}

#[cfg(feature = "netcdf-hdf5")]
#[test]
fn netcdf_clamps_fixed_axis_chunks_and_preserves_unlimited_chunks() {
    let mut original = dataset();
    original.root.arrays[0].info.chunks = Some(vec![256]);
    original.root.arrays[1].info.chunks = Some(vec![256]);
    original.root.arrays[2].info.chunks = Some(vec![256]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("chunks.nc");
    original.write(file.to_str().unwrap()).unwrap();
    let opened = terrio::multidim::open(file.to_str().unwrap()).unwrap();
    assert_eq!(opened.array("time").unwrap().info.chunks, Some(vec![256]));
    assert_eq!(opened.array("y").unwrap().info.chunks, Some(vec![2]));
    assert_eq!(opened.array("x").unwrap().info.chunks, Some(vec![4]));
    for name in ["time", "y", "x"] {
        assert_eq!(opened.array(name).unwrap().read().unwrap().bytes, original.array(name).unwrap().read().unwrap().bytes);
    }
}

#[cfg(feature = "zarr")]
#[test]
fn failed_snapshot_leaves_no_destination_and_can_be_retried() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.zarr");
    std::fs::create_dir_all(source.join("a")).unwrap();
    std::fs::write(source.join(".zgroup"), br#"{"zarr_format":2}"#).unwrap();
    std::fs::write(
        source.join("a/.zarray"),
        br#"{"zarr_format":2,"shape":[2],"chunks":[2],"dtype":"<i8","compressor":null,"fill_value":0,"order":"C","filters":null}"#,
    )
    .unwrap();
    std::fs::write(source.join("a/0"), [1]).unwrap();
    let broken = terrio::multidim::open(source.to_str().unwrap()).unwrap();
    let destination = dir.path().join("copy.zarr");
    assert!(broken.write(destination.to_str().unwrap()).is_err());
    assert!(!destination.exists());
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".terrio-md-")));
    let bytes: Vec<_> = [7i64, 8].into_iter().flat_map(i64::to_le_bytes).collect();
    std::fs::write(source.join("a/0"), &bytes).unwrap();
    let fixed = terrio::multidim::open(source.to_str().unwrap()).unwrap();
    fixed.write(destination.to_str().unwrap()).unwrap();
    let copy = terrio::multidim::open(destination.to_str().unwrap()).unwrap();
    assert_eq!(copy.array("a").unwrap().read().unwrap().bytes, bytes);
    let before = std::fs::read(destination.join("a/0")).unwrap();
    assert!(fixed.write(destination.to_str().unwrap()).is_err());
    assert_eq!(std::fs::read(destination.join("a/0")).unwrap(), before);
}

#[test]
fn repeated_dimension_axes_have_positional_selections() {
    let mut ds = dataset();
    let x = ds.root.dimensions.iter().find(|d| d.name == "x").unwrap().clone();
    let a = Array::from_bytes(
        ArrayInfo {
            name: "covariance".into(),
            path: "/covariance".into(),
            data_type: DataType::I64,
            dimensions: vec![x.clone(), x],
            chunks: Some(vec![2, 2]),
            attributes: json!({}),
            coordinates: vec!["/x".into()],
        },
        (0i64..16).flat_map(i64::to_le_bytes).collect(),
    )
    .unwrap();
    assert!(a.view().isel("x", 1).is_err());
    assert_eq!(a.view().isel_axis(0, 1).unwrap().read().unwrap().values().unwrap(), json!([4, 5, 6, 7]));
    assert_eq!(a.view().slice_axis(1, 1, 2, 1).unwrap().read().unwrap().values().unwrap(), json!([1, 2, 5, 6, 9, 10, 13, 14]));
    assert!(a.view().isel_axis(2, 0).is_err());
    ds.root.arrays.push(a);
    #[cfg(feature = "zarr")]
    {
        let reopened = terrio::multidim::open_zarr_store(ds.to_zarr_store().unwrap()).unwrap();
        assert_eq!(reopened.array("covariance").unwrap().read().unwrap().values().unwrap(), json!((0..16).collect::<Vec<_>>()));
        #[cfg(feature = "netcdf-hdf5")]
        assert_eq!(
            terrio::multidim::open_bytes(&reopened.to_netcdf_bytes().unwrap()).unwrap().array("covariance").unwrap().shape(),
            [4, 4]
        );
    }
}

#[test]
fn snapshots_reject_invalid_fill_values_and_coordinate_links() {
    for fill in [json!("missing"), json!(null), json!([]), json!({})] {
        let mut ds = dataset();
        ds.root.arrays[0].info.attributes["_FillValue"] = fill;
        assert!(ds.to_netcdf_bytes().unwrap_err().to_string().contains("_FillValue"));
        #[cfg(feature = "zarr")]
        assert!(ds.to_zarr_store().unwrap_err().to_string().contains("_FillValue"));
    }
    let mut ds = dataset();
    let path = ds.root.dimensions[0].path.clone();
    fn invalid_coordinate(group: &mut Group, path: &str) {
        for d in group.dimensions.iter_mut().chain(group.arrays.iter_mut().flat_map(|a| &mut a.info.dimensions)) {
            if d.path == path {
                d.indexing_variable = Some("/x".into());
            }
        }
        for child in &mut group.groups {
            invalid_coordinate(child, path);
        }
    }
    invalid_coordinate(&mut ds.root, &path);
    assert!(ds.to_netcdf_bytes().unwrap_err().to_string().contains("indexing variable"));
}

#[cfg(feature = "zarr")]
#[test]
fn sparse_zarr_strides_skip_corrupt_intervening_chunks() {
    let files=vec![(".zgroup".into(),br#"{"zarr_format":2}"#.to_vec()),
        ("a/.zarray".into(),br#"{"zarr_format":2,"shape":[1000001],"chunks":[1],"dtype":"<u2","compressor":null,"fill_value":0,"order":"C","filters":null}"#.to_vec()),
        ("a/.zattrs".into(),br#"{"_ARRAY_DIMENSIONS":["x"]}"#.to_vec()),
        ("a/0".into(),7u16.to_le_bytes().to_vec()),("a/1000000".into(),9u16.to_le_bytes().to_vec()),("a/500000".into(),vec![1])];
    let ds = terrio::multidim::open_zarr_store(files).unwrap();
    let view = ds.array("a").unwrap().view().slice("x", 0, 2, 1000000).unwrap();
    assert_eq!(view.read().unwrap().values().unwrap(), json!([7, 9]));
}

#[cfg(feature = "zarr")]
#[test]
fn zarr_saved_dimensions_and_store_roots_are_unambiguous() {
    let files = dataset().to_zarr_store().unwrap();
    let mut stale = files.clone();
    stale.retain(|(name, _)| name != ".zmetadata");
    let attrs = stale.iter_mut().find(|(name, _)| name == ".zattrs").unwrap();
    let mut metadata: serde_json::Value = serde_json::from_slice(&attrs.1).unwrap();
    metadata["_terrio_dimensions"][0]["size"] = json!(999);
    attrs.1 = serde_json::to_vec(&metadata).unwrap();
    assert!(terrio::multidim::open_zarr_store(stale).is_err());
    let two: Vec<_> =
        files.iter().map(|(n, b)| (format!("a/{n}"), b.clone())).chain(files.iter().map(|(n, b)| (format!("bb/{n}"), b.clone()))).collect();
    assert!(terrio::multidim::open_zarr_store(two.clone()).unwrap_err().to_string().contains("multiple Zarr store roots"));
    assert!(terrio::multidim::open_zarr_store(two.into_iter().rev().collect()).is_err());
    let root = vec![(".zgroup".into(), br#"{"zarr_format":2}"#.to_vec()), ("a/.zgroup".into(), br#"{"zarr_format":2}"#.to_vec())];
    assert!(terrio::multidim::open_zarr_store(root).is_ok());
}

#[cfg(feature = "zarr")]
#[test]
fn selected_zarr_subgroups_keep_external_dimension_references() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cube.zarr");
    let original = dataset();
    original.write(path.to_str().unwrap()).unwrap();
    let expected = original.array("science/temperature").unwrap().read().unwrap().bytes;
    let group = terrio::multidim::open(&format!("ZARR:\"{}\":/science", path.display())).unwrap();
    assert_eq!(group.array("temperature").unwrap().read().unwrap().bytes, expected);
    for key in ["_ARRAY_DIMENSIONS", "_terrio_dimensions", "_terrio_attribute_types"] {
        assert_eq!(group.root.attributes.get(key), None, "selected subgroup root {key}");
    }
    let array = terrio::multidim::open(&format!("ZARR:\"{}\":/science/temperature", path.display())).unwrap();
    assert_eq!(array.array("array").unwrap().read().unwrap().bytes, expected);
    for key in ["_ARRAY_DIMENSIONS", "_terrio_dimensions", "_terrio_attribute_types"] {
        assert_eq!(array.root.attributes.get(key), None, "selected array root {key}");
        assert_eq!(array.array("array").unwrap().info.attributes.get(key), None, "selected array {key}");
    }
    let standalone = terrio::multidim::open_zarr_store(vec![
        (
            ".zarray".into(),
            br#"{"zarr_format":2,"shape":[2],"chunks":[2],"dtype":"<i4","compressor":null,"fill_value":null,"order":"C","filters":null}"#
                .to_vec(),
        ),
        (".zattrs".into(), br#"{"_ARRAY_DIMENSIONS":["x"],"units":"m"}"#.to_vec()),
        ("0".into(), [1i32, 2].into_iter().flat_map(i32::to_le_bytes).collect()),
    ])
    .unwrap();
    assert_eq!(standalone.root.attributes, json!({"units": "m"}));
    let exported = standalone.to_zarr_store().unwrap();
    let root_zattrs: serde_json::Value = serde_json::from_slice(&exported.iter().find(|(name, _)| name == ".zattrs").unwrap().1).unwrap();
    assert_eq!(root_zattrs.get("_ARRAY_DIMENSIONS"), None);
}

#[test]
fn snapshots_are_reproducible_and_preserve_existing_destinations() {
    let ds = dataset();
    assert_eq!(ds.to_netcdf_bytes().unwrap(), ds.to_netcdf_bytes().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.nc");
    std::fs::write(&path, b"existing content").unwrap();
    assert!(ds.write(path.to_str().unwrap()).is_err());
    assert_eq!(std::fs::read(path).unwrap(), b"existing content");
}

#[cfg(all(feature = "netcdf-hdf5", feature = "zarr"))]
#[test]
fn snapshots_reject_conflicting_dimension_declarations() {
    for unlimited in [false, true] {
        let mut source = dataset();
        if unlimited {
            source.root.dimensions[0].unlimited = !source.root.dimensions[0].unlimited;
        } else {
            source.root.dimensions[0].size += 1;
        }
        assert!(source.to_netcdf_bytes().unwrap_err().to_string().contains("conflicting declarations for dimension"));
        assert!(source.to_zarr_store().unwrap_err().to_string().contains("conflicting declarations for dimension"));
    }
}

fn user_defined_fixture() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_user_defined")
}

/// Compound, enum and vlen attributes (`tests/data/netcdf_user_defined`) as GDAL 3.13.3 reports
/// them, from the `expected.json` that `scripts/make_netcdf_user_defined_fixture.py` writes:
/// `gdalmdiminfo` prints a compound as an object of its fields (a nested enum and char as their
/// integers), a top-level enum as its integer, and a vlen or a compound with an array field as
/// `null`; `gdalinfo` keeps each key with an empty value. The enum's metadata differs (see
/// `netcdf_enum_attribute_metadata_differs_from_gdal`).
#[cfg(feature = "netcdf-hdf5")]
#[test]
fn netcdf_user_defined_attributes_match_gdal() {
    let dir = user_defined_fixture();
    let expected: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("expected.json")).unwrap()).unwrap();
    let path = dir.join("user_defined_attrs.nc");
    let path = path.to_str().unwrap();

    let ds = terrio::multidim::open(path).unwrap();
    for (group, attrs) in [("/", &ds.root.attributes), ("/z", &ds.array("/z").unwrap().info.attributes)] {
        for (name, value) in expected["multidim"][group].as_object().unwrap() {
            assert_eq!(attrs.get(name), Some(value), "{group} {name}");
        }
    }

    let raster = terrio::open_raster(path).unwrap();
    for (key, value) in expected["metadata"].as_object().unwrap() {
        if key == "z#flag" {
            continue;
        }
        let got = raster.raster.metadata.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(got, Some(value.as_str().unwrap()), "{key}");
    }
}

/// Known difference from GDAL 3.13.3: `gdalinfo` leaves an enum attribute empty (`z#flag=`), but
/// netcdf-reader decodes it as its base integers, so terrio's metadata reads `z#flag=1`. When
/// netcdf-reader reports enum attributes as user-defined, this test fails; expect `""` then.
#[cfg(feature = "netcdf-hdf5")]
#[test]
fn netcdf_enum_attribute_metadata_differs_from_gdal() {
    let path = user_defined_fixture().join("user_defined_attrs.nc");
    let raster = terrio::open_raster(path.to_str().unwrap()).unwrap();
    let flag = raster.raster.metadata.iter().find(|(k, _)| k == "z#flag").map(|(_, v)| v.as_str());
    assert_eq!(flag, Some("1"));
}

/// A netCDF snapshot of a file with user-defined attributes, as GDAL 3.13.3's
/// `gdalmdimtranslate -of netCDF` copies it: the attributes GDAL cannot read either (`null`, a vlen
/// or a compound with an array field) are left out, and compounds, nested ones too, are written as
/// compounds that read back as the same objects, as do copies of the copy. The types the copy
/// commits are compared with GDAL's in `multidim::netcdf`'s unit tests.
#[cfg(feature = "netcdf-hdf5")]
#[test]
fn netcdf_snapshot_of_user_defined_attributes() {
    let dir = tempfile::tempdir().unwrap();
    for (fixture, arrays) in [("user_defined_attrs.nc", &["/z"][..]), ("nested_compound_attrs.nc", &["/v0"][..])] {
        let mut previous = terrio::multidim::open(user_defined_fixture().join(fixture).to_str().unwrap()).unwrap();
        for generation in 1..=2 {
            let file = dir.path().join(format!("{generation}_{fixture}"));
            previous.write(file.to_str().unwrap()).unwrap();
            let copy = terrio::multidim::open(file.to_str().unwrap()).unwrap();
            assert_eq!(copy.root.attributes, previous.root.attributes, "{fixture} generation {generation}");
            for array in arrays {
                let expected: serde_json::Map<_, _> = previous
                    .array(array)
                    .unwrap()
                    .info
                    .attributes
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(
                    copy.array(array).unwrap().info.attributes.as_object().unwrap(),
                    &expected,
                    "{fixture} {array} generation {generation}"
                );
            }
            previous = copy;
        }
    }
    let copy = terrio::multidim::open(dir.path().join("1_user_defined_attrs.nc").to_str().unwrap()).unwrap();
    let z = &copy.array("/z").unwrap().info.attributes;
    assert_eq!(z.get("counts"), None);
    assert_eq!(z.get("grid"), None);
    assert_eq!(z.get("station"), Some(&json!({"id": 7, "elevation": 12.5})));
    assert_eq!(z.get("sample"), Some(&json!({"state": 1, "level": 200, "code": 81})));
    assert_eq!(z.get("flag"), Some(&json!(1)));
    assert_eq!(copy.root.attributes.get("origin"), Some(&json!({"id": 1, "elevation": -3.25})));
    let nested = terrio::multidim::open(dir.path().join("1_nested_compound_attrs.nc").to_str().unwrap()).unwrap();
    assert_eq!(nested.array("/v0").unwrap().info.attributes.get("site"), Some(&json!({"id": 3, "where": {"x": 1.5, "y": -2.5}})));
}

/// netCDF has no null: a `null` attribute of a source other than netCDF, such as a Zarr attribute
/// set to `null`, is left out of a netCDF snapshot rather than written as the text "null". Other
/// attributes are written as usual.
#[cfg(feature = "netcdf-hdf5")]
#[test]
fn netcdf_snapshot_leaves_out_null_attributes() {
    let mut original = dataset();
    original.root.attributes["comment"] = serde_json::Value::Null;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("nulls.nc");
    original.write(file.to_str().unwrap()).unwrap();
    let opened = terrio::multidim::open(file.to_str().unwrap()).unwrap();
    assert_eq!(opened.root.attributes.get("comment"), None);
    assert_eq!(opened.root.attributes.get("title"), Some(&json!("multidimensional test")));
}

/// Zero-length compound, enum, int, short, float and double attributes (`zero_length_attrs.h5`,
/// written with h5py) are `null` and a zero-length string attribute `[]`, as GDAL 3.13.3's
/// `gdalmdiminfo` prints them (`zero_length` in `expected.json`). A netCDF snapshot keeps the ones
/// GDAL's `gdalmdimtranslate -of netCDF` copy keeps (`zero_length_netcdf_copy`, none of them), a
/// Zarr copy keeps them as read, and a netCDF snapshot of that Zarr copy keeps the same ones.
#[cfg(feature = "netcdf-hdf5")]
#[test]
fn zero_length_attributes_are_null_and_left_out_of_snapshots() {
    let dir = user_defined_fixture();
    let expected: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("expected.json")).unwrap()).unwrap();
    let zero_length = expected["zero_length"].as_object().unwrap();
    let gdal_copy = expected["zero_length_netcdf_copy"].as_object().unwrap();
    let ds = terrio::multidim::open(dir.join("zero_length_attrs.h5").to_str().unwrap()).unwrap();
    let attrs = &ds.array("/z").unwrap().info.attributes;
    for (name, value) in zero_length {
        assert_eq!(attrs.get(name), Some(value), "{name}");
    }
    assert_eq!(attrs.get("units"), Some(&json!("m")));

    let out = tempfile::tempdir().unwrap();
    let snapshot_matches_gdal = |source: &terrio::multidim::Dataset, file: &str| {
        let file = out.path().join(file);
        source.write(file.to_str().unwrap()).unwrap();
        let opened = terrio::multidim::open(file.to_str().unwrap()).unwrap();
        let z = opened.array("/z").unwrap();
        for name in zero_length.keys() {
            assert_eq!(z.info.attributes.get(name), gdal_copy.get(name), "{name}");
        }
        assert_eq!(z.info.attributes.get("units"), Some(&json!("m")));
    };
    snapshot_matches_gdal(&ds, "copy.nc");

    #[cfg(feature = "zarr")]
    {
        let store = out.path().join("copy.zarr");
        ds.write(store.to_str().unwrap()).unwrap();
        let zarr = terrio::multidim::open(store.to_str().unwrap()).unwrap();
        let z = zarr.array("/z").unwrap();
        for (name, value) in zero_length {
            assert_eq!(z.info.attributes.get(name), Some(value), "{name}");
        }
        snapshot_matches_gdal(&zarr, "zarr_copy.nc");
    }
}

#[cfg(feature = "zarr")]
fn sample_multidim_slice(times: &[i64], values: &[i64]) -> Dataset {
    let mut root = Group::new("/");
    root.attributes = json!({"title": "era5 subset"});
    let t = Dimension {
        name: "time".into(),
        path: "/time".into(),
        size: times.len(),
        unlimited: true,
        indexing_variable: Some("/time".into()),
    };
    let x = Dimension { name: "x".into(), path: "/x".into(), size: 2, unlimited: false, indexing_variable: Some("/x".into()) };
    root.dimensions = vec![t.clone(), x.clone()];
    root.arrays.push(
        Array::from_bytes(
            ArrayInfo {
                name: "time".into(),
                path: "/time".into(),
                data_type: DataType::I64,
                dimensions: vec![t],
                chunks: Some(vec![1]),
                attributes: json!({"units": "hours since 2020-01-01"}),
                coordinates: vec![],
            },
            times.iter().flat_map(|v| v.to_le_bytes()).collect(),
        )
        .unwrap(),
    );
    root.arrays.push(
        Array::from_bytes(
            ArrayInfo {
                name: "x".into(),
                path: "/x".into(),
                data_type: DataType::I64,
                dimensions: vec![x],
                chunks: Some(vec![2]),
                attributes: json!({"units": "degrees_east"}),
                coordinates: vec![],
            },
            [10i64, 20].into_iter().flat_map(i64::to_le_bytes).collect(),
        )
        .unwrap(),
    );
    root.arrays.push(
        Array::from_bytes(
            ArrayInfo {
                name: "crs".into(),
                path: "/crs".into(),
                data_type: DataType::I32,
                dimensions: vec![],
                chunks: None,
                attributes: json!({"grid_mapping_name": "latitude_longitude", "spatial_ref": "EPSG:4326"}),
                coordinates: vec![],
            },
            0i32.to_le_bytes().to_vec(),
        )
        .unwrap(),
    );
    let mut subgroup = Group::new("/science");
    subgroup.attributes = json!({"realm": "atmos"});
    subgroup.arrays.push(
        Array::from_bytes(
            ArrayInfo {
                name: "t2m".into(),
                path: "/science/t2m".into(),
                data_type: DataType::I64,
                dimensions: root.dimensions.clone(),
                chunks: Some(vec![1, 2]),
                attributes: json!({"_FillValue": -9999, "units": "K", "grid_mapping": "/crs"}),
                coordinates: vec!["/time".into(), "/x".into()],
            },
            values.iter().flat_map(|v| v.to_le_bytes()).collect(),
        )
        .unwrap(),
    );
    root.groups.push(subgroup);
    Dataset { driver: "Memory".into(), root }
}

/// Zarr snapshots store internal `_terrio_dimensions`, `_terrio_attribute_types` and
/// `_ARRAY_DIMENSIONS` bookkeeping in `.zattrs` (Reference: GDAL 3.13.3 `ZarrV2Array::Load`).
/// Reopening consumes and strips those storage keys so `multidim::mosaic` works across uneven
/// coordinate axis lengths without leaving stale per-tile `_terrio_dimensions` on the mosaicked
/// dataset (#2506).
#[cfg(feature = "zarr")]
#[test]
fn zarr_snapshots_with_uneven_axes_mosaic_cleanly() {
    use terrio::multidim::{MosaicOptions, mosaic, open_zarr_store};

    let raw_a = sample_multidim_slice(&[0, 6], &[10, 11, 12, 13]);
    let raw_b = sample_multidim_slice(&[12, 18, 24], &[14, 15, 16, 17, 18, 19]);
    let zarr_a = open_zarr_store(raw_a.to_zarr_store().unwrap()).unwrap();
    let zarr_b = open_zarr_store(raw_b.to_zarr_store().unwrap()).unwrap();

    // Reopened Zarr groups and arrays must not leak internal storage bookkeeping attributes.
    for key in ["_terrio_dimensions", "_terrio_attribute_types", "_ARRAY_DIMENSIONS"] {
        assert_eq!(zarr_a.root.attributes.get(key), None, "root {key}");
        assert_eq!(zarr_a.root.groups[0].attributes.get(key), None, "subgroup {key}");
        for path in ["/time", "/x", "/crs", "/science/t2m"] {
            assert_eq!(zarr_a.array(path).unwrap().info.attributes.get(key), None, "{path} {key}");
        }
    }

    // Two Zarr snapshots with uneven `time` lengths (2 vs 3) mosaic into `[5, 2]`.
    let out = mosaic(&[zarr_a, zarr_b], &MosaicOptions::default()).unwrap();
    assert_eq!(out.array("/time").unwrap().read().unwrap().values().unwrap(), json!([0, 6, 12, 18, 24]));
    assert_eq!(out.array("/science/t2m").unwrap().shape(), [5, 2]);
    assert_eq!(out.array("/science/t2m").unwrap().read().unwrap().values().unwrap(), json!((10..20).collect::<Vec<_>>()));

    // Round-tripping the mosaic through another Zarr store keeps consistent 5-step dimensions.
    let round_tripped = open_zarr_store(out.to_zarr_store().unwrap()).unwrap();
    assert_eq!(round_tripped.array("/science/t2m").unwrap().shape(), [5, 2]);

    // Direct in-memory callers carrying storage bookkeeping keys are also handled defensively.
    let mut mem_a = raw_a;
    let mut mem_b = raw_b;
    mem_a.root.arrays[0].info.attributes["_terrio_dimensions"] = json!([{"name": "time", "size": 2}]);
    mem_b.root.arrays[0].info.attributes["_terrio_dimensions"] = json!([{"name": "time", "size": 3}]);
    mem_a.root.arrays[2].info.attributes["_ARRAY_DIMENSIONS"] = json!([]);
    let mem_out = mosaic(&[mem_a, mem_b], &MosaicOptions::default()).unwrap();
    assert_eq!(mem_out.array("/time").unwrap().info.attributes.get("_terrio_dimensions"), None);
    assert_eq!(mem_out.array("/crs").unwrap().info.attributes.get("_ARRAY_DIMENSIONS"), None);
}

#[cfg(all(feature = "netcdf-hdf5", feature = "zarr"))]
#[test]
fn mixed_netcdf_and_zarr_snapshots_mosaic_cleanly() {
    use terrio::multidim::{MosaicOptions, mosaic, open_zarr_store};

    let raw_a = sample_multidim_slice(&[0, 6], &[10, 11, 12, 13]);
    let raw_b = sample_multidim_slice(&[12, 18, 24], &[14, 15, 16, 17, 18, 19]);
    let nc_a = terrio::multidim::open_bytes(&raw_a.to_netcdf_bytes().unwrap()).unwrap();
    let zarr_b = open_zarr_store(raw_b.to_zarr_store().unwrap()).unwrap();
    let mixed = mosaic(&[nc_a, zarr_b], &MosaicOptions::default()).unwrap();
    assert_eq!(mixed.array("/science/t2m").unwrap().read().unwrap().values().unwrap(), json!((10..20).collect::<Vec<_>>()));
    assert_eq!(mixed.array("/crs").unwrap().info.attributes["spatial_ref"], json!("EPSG:4326"));
}
