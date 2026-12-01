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


@pytest.mark.parametrize("attribute_type", ["Int64", "UInt16", "Float32"])
def test_schema_rejects_fill_attribute_type_mismatch_before_creation(tmp_path, attribute_type):
    definition = schema()
    definition["arrays"][2]["attribute_types"] = {"_FillValue": attribute_type}
    path = tmp_path / "invalid-fill.nc"
    with pytest.raises(terrio.InvalidArgumentError, match="_FillValue.*type"):
        terrio.NetcdfWriter.create(path, definition)
    assert list(tmp_path.iterdir()) == []


def test_model_auxiliaries_survive_native_and_byte_exports(tmp_path):
    definition = {
        "dimensions": [{"name": "y", "size": 2}, {"name": "x", "size": 3}],
        "arrays": [
            {"name": "lat", "data_type": "Float64", "dimensions": ["y", "x"]},
            {"name": "lon", "data_type": "Float64", "dimensions": ["y", "x"]},
            {"name": "height", "data_type": "Float64"},
        ],
        "groups": [
            {
                "name": "science",
                "arrays": [
                    {"name": "lat", "data_type": "Float64"},
                    {
                        "name": "value",
                        "data_type": "Float64",
                        "dimensions": ["y", "x"],
                        "coordinates": ["/lat", "/lon", "/height"],
                    },
                ],
            }
        ],
    }
    path = tmp_path / "auxiliary.nc"
    with terrio.NetcdfWriter.create(path, definition):
        pass
    dataset = terrio.open_multidim(path)
    for reopened in [dataset, terrio.open_multidim(dataset.to_bytes())]:
        assert reopened["science/value"].attributes["coordinates"] == "height /lat lon"
        assert set(reopened["science/value"].coordinates) == {"/lat", "/lon", "/height"}
    definition["groups"][0]["arrays"][1]["attributes"] = {"coordinates": "lat lon height"}
    with pytest.raises(terrio.InvalidArgumentError, match="coordinates.*conflict"):
        terrio.NetcdfWriter.create(tmp_path / "conflict.nc", definition)
    assert not (tmp_path / "conflict.nc").exists()


def test_explicit_close_inside_context_publishes_once(tmp_path):
    """Checks that closing inside a `with` block publishes the file and exiting does not fail."""
    path = tmp_path / "explicit.nc"
    with terrio.NetcdfWriter.create(path, schema()) as writer:
        writer.close()
        assert path.exists()
    assert path.exists()
    terrio.open_multidim(path)
