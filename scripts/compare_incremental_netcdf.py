"""Check incremental CLI writes with independent netCDF-C and HDF5 readers.

Synthetic fixtures need numpy, h5py and netCDF4, without GDAL or downloaded data.
Reference: netCDF-C 4.10.1 and HDF5 2.0.0 (via netCDF4-python/h5py).
"""
from __future__ import annotations

import argparse
import json
import subprocess
import tempfile
from pathlib import Path

import h5py
import netCDF4
import numpy as np

TYPES = {"u1": "Byte", "i4": "Int32", "i8": "Int64", "f4": "Float32", "f8": "Float64"}


def run(cli, *args, expect_error=False):
    result = subprocess.run([str(cli), *map(str, args)], capture_output=True, text=True)
    if expect_error:
        assert result.returncode != 0, "invalid input was accepted"
    elif result.returncode:
        raise RuntimeError(result.stderr.strip())
    return json.loads(result.stdout) if result.stdout.strip() else None


def raw(directory, name, values):
    path = directory / f"{name}.bin"
    path.write_bytes(values.astype(values.dtype.newbyteorder("<")).tobytes(order="C"))
    return path


def window(cli, path, name, start, values):
    arguments = ["mdwrite", path, "--array", name, "--data-type", TYPES[values.dtype.str[-2:]],
                 "--data", raw(path.parent, name.replace("/", "_"), values)]
    if start:
        arguments += ["--start", ",".join(map(str, start)), "--shape", ",".join(map(str, values.shape))]
    run(cli, *arguments)


def append(cli, path, values, *, expect_error=False):
    batches = []
    for name, data in values.items():
        payload = raw(path.parent, name.replace("/", "_"), data)
        batches.append({"array": name, "data_type": TYPES[data.dtype.str[-2:]],
                        "shape": list(data.shape), "data": payload.name})
    manifest = path.with_suffix(".batch.json")
    manifest.write_text(json.dumps(batches))
    run(cli, "mdappend", path, "--dimension", "time", "--batches", manifest, expect_error=expect_error)


def scale_targets(file, variable):
    return [[file[reference].id for reference in references]
            for references in file[variable].attrs["DIMENSION_LIST"]]


def compressed_windows(cli, directory):
    path = directory / "windows.nc"
    dimensions = [{"name": "time", "size": 2, "unlimited": True, "indexing_variable": "time"},
                  {"name": "bounds", "size": 2}]
    arrays = [{"name": "time", "data_type": "Int64", "dimensions": ["time"], "chunks": [3]},
              {"name": "time_bounds", "data_type": "Int64", "dimensions": ["time", "bounds"]},
              {"name": "crs", "data_type": "Int32", "attributes": {"epsg_code": 4326},
               "attribute_types": {"epsg_code": "Int32"}}]
    shapes = [(259, 258), (17, 17), (9, 9)]
    expected = {}
    for level, (height, width) in enumerate(shapes):
        y, x, name = f"y{level}", f"x{level}", f"mask{level}"
        for axis, size in [(y, height), (x, width)]:
            dimensions.append({"name": axis, "size": size, "indexing_variable": axis})
            arrays.append({"name": axis, "data_type": "Float64", "dimensions": [axis]})
        arrays.append({"name": name, "data_type": "Byte", "dimensions": ["time", y, x],
                       "chunks": [1, min(height, 256), min(width, 256)],
                       "attributes": {"_FillValue": 255, "grid_mapping": "crs", "valid_range": [0, 100]},
                       "attribute_types": {"valid_range": "Byte"}})
        expected[name] = np.full((2, height, width), 255, dtype="u1")
    schema = directory / "schema.json"
    schema.write_text(json.dumps({"dimensions": dimensions, "arrays": arrays,
                                 "attributes": {"exact": 9007199254741001, "threshold": 1.5, "empty": ""},
                                 "attribute_types": {"exact": "Int64", "threshold": "Float32"}}))
    run(cli, "mdcreate", path, schema, "--deflate", 1)
    time = np.array([0, 9007199254741001], dtype="i8")
    bounds = np.array([[-3, 0], [9007199254741000, 9007199254741001]], dtype="i8")
    window(cli, path, "time", [0], time)
    window(cli, path, "time_bounds", [0, 0], bounds)
    window(cli, path, "crs", [], np.array(0, dtype="i4"))
    for level, (height, width) in enumerate(shapes):
        name = f"mask{level}"
        for axis, size in [(f"y{level}", height), (f"x{level}", width)]:
            window(cli, path, axis, [0], np.arange(size, dtype="f8") * 0.25 - 50)
        # Out of order, cross-chunk/edge, then overlap. Every other sample remains typed fill.
        window(cli, path, name, [1, height - 1, width - 1], np.array([[[1]]], dtype="u1"))
        values = (np.arange(16, dtype="u1") % 2).reshape(1, 4, 4)
        window(cli, path, name, [1, height - 4, width - 4], values)
        expected[name][1:, height - 4:, width - 4:] = values
        window(cli, path, name, [1, height - 1, width - 1], np.array([[[9]]], dtype="u1"))
        expected[name][1, -1, -1] = 9
    # An invalid window and schema re-create preserve all original bytes.
    before = path.read_bytes()
    run(cli, "mdwrite", path, "--array", "mask0", "--start", "2,0,0", "--shape", "1,1,1",
        "--data-type", "Byte", "--data", raw(directory, "invalid", np.array([0], dtype="u1")), expect_error=True)
    run(cli, "mdcreate", path, schema, expect_error=True)
    assert path.read_bytes() == before
    copy = directory / "copy.nc"
    run(cli, "mdconvert", path, copy)
    for file in [path, copy]:
        with netCDF4.Dataset(file) as dataset, h5py.File(file) as hdf:
            dataset.set_auto_maskandscale(False)
            assert dataset.dimensions["time"].isunlimited()
            np.testing.assert_array_equal(dataset["time"][:], time)
            np.testing.assert_array_equal(dataset["time_bounds"][:], bounds)
            assert dataset["crs"].shape == () and dataset["crs"].dtype == np.dtype("i4")
            assert hdf["crs"].attrs["epsg_code"].dtype == np.dtype("i4")
            assert hdf.attrs["exact"].dtype == np.dtype("i8") and hdf.attrs["exact"] == 9007199254741001
            assert hdf.attrs["threshold"].dtype == np.dtype("f4")
            for level, (height, width) in enumerate(shapes):
                name = f"mask{level}"
                np.testing.assert_array_equal(dataset[name][:], expected[name])
                assert dataset[name].dtype == np.dtype("u1")
                assert hdf[name].fillvalue == 255 and hdf[name].attrs["valid_range"].dtype == np.dtype("u1")
                assert hdf[name].compression == ("gzip" if file == path else None)
                assert scale_targets(hdf, name) == [[hdf["time"].id], [hdf[f"y{level}"].id], [hdf[f"x{level}"].id]]
                np.testing.assert_array_equal(dataset[f"x{level}"][:], np.arange(width) * 0.25 - 50)
    return "exact values, three resolutions, typed fill/attrs, scalar, coordinates/scales, compressed windows and streamed copy"


def native_append(cli, directory, empty):
    path = directory / ("native-empty.nc" if empty else "native-records.nc")
    count = 0 if empty else 2
    with netCDF4.Dataset(path, "w", format="NETCDF4") as dataset:
        dataset.createDimension("time", None)
        dataset.createDimension("station", 2)
        dataset.createDimension("bounds", 2)
        time = dataset.createVariable("time", "i8", ("time",), chunksizes=(3,))
        dataset.createVariable("station", "i8", ("station",))[:] = [9007199254741001, 9007199254741009]
        dataset.createVariable("value", "f4", ("time", "station"), chunksizes=(3, 2), zlib=True, fill_value=np.float32(np.nan))
        dataset.createVariable("mask", "u1", ("time", "station"), chunksizes=(3, 2), zlib=True, fill_value=np.uint8(255))
        dataset.createVariable("time_bounds", "i8", ("time", "bounds"), chunksizes=(3, 2))
        child = dataset.createGroup("science")
        child.createVariable("extra", "f8", ("time", "station"), chunksizes=(3, 2), zlib=True, fill_value=np.nan)
        if count:
            time[:] = [0, 3600]
            dataset["value"][:] = [[0, -1], [2, 3]]
            dataset["mask"][:] = [[0, 1], [1, 0]]
            dataset["time_bounds"][:] = [[-3600, 0], [0, 3600]]
            child["extra"][:] = [[1.5, -2.5], [0, np.nan]]
    before = path.read_bytes()
    append(cli, path, {"time": np.array([7200], dtype="i8")}, expect_error=True)
    assert path.read_bytes() == before
    with netCDF4.Dataset(path) as dataset:
        dataset.set_auto_maskandscale(False)
        expected = {name: dataset[name][:].copy() for name in ["time", "value", "mask", "time_bounds", "science/extra"]}
    for length in [2, 1]:
        batch = {"time": np.arange(count, count + length, dtype="i8") * 3600,
                 "value": np.arange(length * 2, dtype="f4").reshape(length, 2) - 1,
                 "mask": np.zeros((length, 2), dtype="u1"),
                 "time_bounds": np.arange(length * 2, dtype="i8").reshape(length, 2) + 9007199254741001,
                 "science/extra": np.arange(length * 2, dtype="f8").reshape(length, 2) + 0.5}
        append(cli, path, batch)
        for name, data in batch.items():
            expected[name] = np.concatenate([expected[name], data], axis=0)
        count += length
    with netCDF4.Dataset(path) as dataset, h5py.File(path) as hdf:
        dataset.set_auto_maskandscale(False)
        for name, values in expected.items():
            assert dataset[name].dtype == values.dtype
            np.testing.assert_array_equal(dataset[name][:], values)
            assert hdf[name].maxshape[0] is None
        np.testing.assert_array_equal(dataset["station"][:], [9007199254741001, 9007199254741009])
        assert scale_targets(hdf, "value") == [[hdf["time"].id], [hdf["station"].id]]
        assert scale_targets(hdf, "science/extra") == [[hdf["time"].id], [hdf["station"].id]]
        assert hdf["time"].shape == (count,)
    return "native empty/nonempty input, partial trailing chunks, two reopens, exact prefixes, inherited physical scales and refusal before mutation"



def grouped_imerg_layout(cli, directory):
    # This is synthetic layout/read-route evidence, not qualification of a provider granule.
    path = directory / "synthetic-imerg.h5"
    precipitation = np.array([[[0, -9999], [0.125, 0.25], [3.5, 0]]], dtype="f4")
    with h5py.File(path, "w") as hdf:
        group = hdf.create_group("Grid")
        group.create_dataset("lat", data=np.array([-30.5, -30], dtype="f4"))
        group.create_dataset("lon", data=np.array([-54, -53.5, -53], dtype="f4"))
        group.create_dataset("time", data=np.array([9007199254741001], dtype="i8"))
        data = group.create_dataset("precipitation", data=precipitation, chunks=(1, 2, 2),
                                    compression="gzip", compression_opts=1, fillvalue=np.float32(-9999))
        data.attrs["units"] = np.bytes_("mm/hr")
        data.attrs["_FillValue"] = np.float32(-9999)
    selected = run(cli, "mdread", path, "--array", "/Grid/precipitation", "--isel-axis", "0=0",
                   "--slice-axis", "0=1,2")
    assert selected["data_type"] == "Float32" and selected["shape"] == [2, 2]
    np.testing.assert_array_equal(np.array(selected["values"]).reshape(2, 2), precipitation[0, 1:, :])
    copied = directory / "synthetic-imerg-copy.nc"
    run(cli, "mdconvert", path, copied)
    with h5py.File(copied) as hdf, netCDF4.Dataset(copied) as dataset:
        dataset.set_auto_maskandscale(False)
        np.testing.assert_array_equal(dataset["Grid/precipitation"][:], precipitation)
        assert hdf["Grid/precipitation"].dtype == np.dtype("f4")
        assert hdf["Grid/precipitation"].fillvalue == np.float32(-9999)
        assert hdf["Grid/precipitation"].attrs["_FillValue"].dtype == np.dtype("f4")
        assert dataset["Grid/precipitation"].units == "mm/hr"
        np.testing.assert_array_equal(dataset["Grid/lat"][:], [-30.5, -30])
        np.testing.assert_array_equal(dataset["Grid/lon"][:], [-54, -53.5, -53])
        np.testing.assert_array_equal(dataset["Grid/time"][:], [9007199254741001])
    before = path.read_bytes()
    run(cli, "mdwrite", path, "--array", "/Grid/precipitation", "--start", "0,0,0",
        "--shape", "1,1,1", "--data-type", "Float32", "--data",
        raw(directory, "imerg-window", np.array([0], dtype="f4")), expect_error=True)
    assert path.read_bytes() == before
    return "synthetic IMERG-layout grouped HDF5: time/lon/lat order, F32 mm/hr, typed fill, valid zero, selected read/copy; anonymous-axis update refusal"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--terrio", default="terrio")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    results = []
    with tempfile.TemporaryDirectory(prefix="terrio-incremental-") as temporary:
        directory = Path(temporary)
        for name, operation in [("compressed windows and snapshot", lambda: compressed_windows(args.terrio, directory)),
                                ("native populated append", lambda: native_append(args.terrio, directory, False)),
                                ("native empty append", lambda: native_append(args.terrio, directory, True)),
                                ("synthetic grouped IMERG layout", lambda: grouped_imerg_layout(args.terrio, directory))]:
            try:
                detail = operation()
                results.append({"operation": "Incremental NetCDF-4", "name": name, "status": "identical", "detail": detail})
            except Exception as error:
                results.append({"operation": "Incremental NetCDF-4", "name": name, "status": "differs", "detail": str(error)})
    print(json.dumps(results, indent=2) if args.json else "\n".join(f"{r['status']}: {r['name']}: {r['detail']}" for r in results))
    return int(any(result["status"] != "identical" for result in results))


if __name__ == "__main__":
    raise SystemExit(main())
