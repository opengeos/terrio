"""Incremental native windows and record batches through the shared Rust writer."""

import numpy as np
import pytest

import terrio


def schema():
    return {
        "attributes": {"exact": 9007199254741001, "zero": 0},
        "attribute_types": {"zero": "Int32"},
        "dimensions": [
            {"name": "time", "size": 0, "unlimited": True, "indexing_variable": "time"},
            {"name": "x", "size": 3},
        ],
        "arrays": [
            {"name": "time", "data_type": "Int64", "dimensions": ["time"], "chunks": [3]},
            {
                "name": "value",
                "data_type": "Float32",
                "dimensions": ["time", "x"],
                "chunks": [3, 2],
                "attributes": {"_FillValue": "NaN", "valid_range": [-1, 5]},
                "attribute_types": {"valid_range": "Float32"},
            },
            {
                "name": "mask",
                "data_type": "Byte",
                "dimensions": ["time", "x"],
                "chunks": [3, 2],
                "attributes": {"_FillValue": 255},
            },
            {"name": "crs", "data_type": "Int32"},
        ],
    }


def batches(start, count):
    return {
        "time": np.arange(start, start + count, dtype="int64") + 9007199254741001,
        "value": np.arange(count * 3, dtype="float32").reshape(count, 3),
        "mask": np.zeros((count, 3), dtype="uint8"),
    }


def test_compressed_batches_reopen_exact_types_and_windows(tmp_path):
    path = tmp_path / "records.nc"
    with terrio.NetcdfWriter.create(path, schema(), deflate=1) as writer:
        assert not path.exists()
        writer.append("time", batches(0, 2))
        writer.write_window("crs", [], np.array(4326, dtype="int32"))
    for start, count in [(2, 2), (4, 1)]:
        with terrio.NetcdfWriter.open_update(path) as writer:
            writer.append("time", batches(start, count))
    with terrio.NetcdfWriter.open_update(path) as writer:
        writer.write_window("mask", [1, 1], np.array([[1, 2], [3, 4]], dtype="uint8"))
        # Endianness and noncontiguous windows preserve exact integer values.
        writer.write_window("time", [1], np.array([9007199254741010], dtype=">i8"))
    ds = terrio.open_multidim(path)
    np.testing.assert_array_equal(
        ds["time"].read(),
        np.array(
            [
                9007199254741001,
                9007199254741010,
                9007199254741003,
                9007199254741004,
                9007199254741005,
            ],
            dtype="int64",
        ),
    )
    np.testing.assert_array_equal(ds["mask"].read()[1:3, 1:], [[1, 2], [3, 4]])
    assert ds["value"].dtype == "<f4"
    assert ds["crs"].read().item() == 4326
    with pytest.raises(Exception, match="already exists"):
        terrio.NetcdfWriter.create(path, schema())


def test_batch_rejections_leave_shared_extents_unchanged(tmp_path):
    path = tmp_path / "validation.nc"
    with terrio.NetcdfWriter.create(path, schema()) as writer:
        writer.append("time", batches(0, 1))
    with terrio.NetcdfWriter.open_update(path) as writer:
        for invalid in [
            {"time": np.array([10], dtype="int64")},
            {**batches(1, 1), "mask": np.zeros((2, 3), dtype="uint8")},
            {**batches(1, 1), "mask": np.zeros((1, 3), dtype="int8")},
            {**batches(1, 1), "value": np.zeros((1, 2), dtype="float32")},
        ]:
            with pytest.raises(terrio.InvalidArgumentError):
                writer.append("time", invalid)
        writer.append("time", batches(1, 1))
    ds = terrio.open_multidim(path)
    assert ds["time"].shape == (2,)
    assert ds["mask"].shape == (2, 3)
    np.testing.assert_array_equal(
        ds["time"].read(), np.array([9007199254741001, 9007199254741002], dtype="int64")
    )


def test_declared_fill_and_discard_on_context_exception(tmp_path):
    path = tmp_path / "fill.nc"
    definition = schema()
    definition["dimensions"][0]["size"] = 4
    with terrio.NetcdfWriter.create(path, definition, deflate=1) as writer:
        writer.write_window("mask", [3, 2], np.array([[1]], dtype="uint8"))
    ds = terrio.open_multidim(path)
    assert np.isnan(ds["value"].read()).all()
    expected = np.full((4, 3), 255, dtype="uint8")
    expected[3, 2] = 1
    np.testing.assert_array_equal(ds["mask"].read(), expected)
    abandoned = tmp_path / "abandoned.nc"
    with pytest.raises(RuntimeError):
        with terrio.NetcdfWriter.create(abandoned, schema()):
            raise RuntimeError("cancel")
    assert not abandoned.exists()
