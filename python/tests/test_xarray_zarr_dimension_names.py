"""Zarr stores written by `to_raster` keep the array's dimension names, as xarray's `to_zarr` does.

Well-known stores (EOPF, ERA5, CMIP6) and rioxarray name them in lower case; terrio's Rust writer
and GDAL give `Band`, `Y`, `X` unless `DIMENSION_NAMES` is set.
"""

import json

import numpy as np
import pytest

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")
pytest.importorskip("zarr")

import terrio  # noqa: E402
import terrio.xarray as txr  # noqa: E402,F401

HEIGHT, WIDTH = 20, 30


def _array(dims, bands):
    ys = 4100000.0 - 30.0 * (np.arange(HEIGHT) + 0.5)
    xs = 500000.0 + 30.0 * (np.arange(WIDTH) + 0.5)
    values = np.arange(bands * HEIGHT * WIDTH, dtype="uint16").reshape(bands, HEIGHT, WIDTH)
    coords = {dims[0]: np.arange(1, bands + 1), dims[1]: ys, dims[2]: xs}
    da = xr.DataArray(values, dims=dims, coords=coords, name="data")
    return da.terrio.write_crs("EPSG:32631")


def _dimensions(path):
    """The dimension names of each array of the store, by the array's name."""
    names = {}
    for p in sorted(path.rglob("*")):
        if p.name == ".zattrs" and p.parent != path:
            names[p.parent.name] = json.loads(p.read_text(encoding="utf-8")).get(
                "_ARRAY_DIMENSIONS"
            )
        elif p.name == "zarr.json" and p.parent != path:
            meta = json.loads(p.read_text(encoding="utf-8"))
            if meta.get("node_type") == "array":
                names[p.parent.name] = meta.get("dimension_names")
    return names


@pytest.mark.parametrize("fmt", ["ZARR_V2", "ZARR_V3"])
@pytest.mark.parametrize("dask", [False, True], ids=["numpy", "dask"])
@pytest.mark.parametrize(
    ("dims", "bands"),
    [(("band", "y", "x"), 3), (("time", "y", "x"), 3), (("band", "y", "x"), 1)],
    ids=["bands", "times", "one-band"],
)
def test_a_store_keeps_the_arrays_dimension_names(tmp_path, fmt, dask, dims, bands):
    da = _array(dims, bands)
    if dask:
        da = da.chunk({dims[0]: 1, "y": 8, "x": 8})
    path = tmp_path / "s.zarr"
    da.terrio.to_raster(str(path), format=fmt, blocksize=f"{'1,' if bands > 1 else ''}8,8")
    names = _dimensions(path)
    expected = list(dims[1:]) if bands == 1 else list(dims)
    assert names["s"] == expected
    # The coordinate arrays are named after their dimensions.
    assert names["y"] == ["y"] and names["x"] == ["x"]
    with xr.open_zarr(str(path), consolidated=fmt == "ZARR_V2") as got:
        assert got["s"].dims == tuple(expected)
        np.testing.assert_array_equal(got["s"].values, da.values.reshape(got["s"].shape))
    with terrio.rio.open(str(path)) as src:
        np.testing.assert_array_equal(src.read(), da.values)
        assert src.transform == da.terrio.transform()


def test_names_given_are_kept_and_wrong_ones_are_refused(tmp_path):
    da = _array(("band", "y", "x"), 2)
    path = tmp_path / "s.zarr"
    da.terrio.to_raster(str(path), dimension_names="Band,Y,X")
    assert _dimensions(path)["s"] == ["Band", "Y", "X"]
    with pytest.raises(Exception, match="DIMENSION_NAMES takes 3 names"):
        da.terrio.to_raster(str(tmp_path / "t.zarr"), dimension_names="y,x")


def test_a_store_written_by_to_raster_takes_bands_by_its_own_name(tmp_path):
    da = _array(("time", "y", "x"), 5)
    path = tmp_path / "s.zarr"
    da.isel(time=slice(0, 3)).terrio.to_raster(str(path), blocksize="1,8,8")
    with pytest.raises(ValueError, match="not the store's leading dimension 'time'"):
        da.isel(time=slice(3, 5)).rename(time="band").terrio.to_raster(str(path), append_dim="band")
    da.isel(time=slice(3, 5)).terrio.to_raster(str(path), append_dim="time")
    with terrio.rio.open(str(path)) as src:
        np.testing.assert_array_equal(src.read(), da.values)


def _case_insensitive(directory):
    """Whether the volume of `directory` treats `a` and `A` as the same name."""
    probe = directory / "case_probe"
    probe.write_text("", encoding="utf-8")
    try:
        return (directory / "CASE_PROBE").exists()
    finally:
        probe.unlink(missing_ok=True)


@pytest.mark.parametrize(("store", "x_dim"), [("col.zarr", "col"), ("x.zarr", "x")])
def test_a_store_named_after_a_dimension_keeps_gdals_names(tmp_path, store, x_dim):
    # GDAL's layout puts the array `x` beside the coordinate array `X`: one directory on a
    # case-insensitive volume, so the two names can only be told apart on a case-sensitive one.
    if x_dim == "x" and _case_insensitive(tmp_path):
        pytest.skip(
            "the array `x` and GDAL's coordinate array `X` share a directory on this volume"
        )
    da = _array(("band", "y", "x"), 2)
    if x_dim != "x":
        da = da.rename(x=x_dim).terrio.set_spatial_dims(x_dim=x_dim, y_dim="y")
    path = tmp_path / store
    da.terrio.to_raster(str(path))
    stem = store[: -len(".zarr")]
    assert _dimensions(path)[stem] == ["Band", "Y", "X"]
    with terrio.rio.open(str(path)) as src:
        np.testing.assert_array_equal(src.read(), da.values)


@pytest.mark.parametrize("name", ["lat,lon", " time", "", "Y"])
def test_a_dimension_name_a_store_cannot_take_keeps_gdals_names(tmp_path, name):
    da = _array(("band", "y", "x"), 2).rename(band=name)
    path = tmp_path / "s.zarr"
    da.terrio.to_raster(str(path))
    assert _dimensions(path)["s"] == ["Band", "Y", "X"]
    with terrio.rio.open(str(path)) as src:
        np.testing.assert_array_equal(src.read(), da.values)


@pytest.mark.parametrize(("extra", "leading"), [({}, "band"), ({"band": 1}, "variable")])
def test_the_variables_of_a_dataset_are_its_bands(tmp_path, extra, leading):
    da = _array(("band", "y", "x"), 1).isel(band=0, drop=True)
    ds = xr.Dataset({"red": da, "nir": da + 1}).assign_coords(extra)
    path = tmp_path / "s.zarr"
    ds.terrio.to_raster(str(path))
    assert _dimensions(path)["s"] == [leading, "y", "x"]


@pytest.mark.parametrize("path", ["s.zarr", "s.tif"])
def test_a_dataset_with_its_own_spatial_dimensions_is_written(tmp_path, path):
    da = _array(("band", "y", "x"), 1).isel(band=0, drop=True).rename(y="row", x="col")
    ds = xr.Dataset({"red": da, "nir": da + 1}).terrio.set_spatial_dims(x_dim="col", y_dim="row")
    ds.terrio.to_raster(str(tmp_path / path))
    with terrio.rio.open(str(tmp_path / path)) as src:
        assert (src.count, src.height, src.width) == (2, da.shape[0], da.shape[1])


@pytest.mark.parametrize("dims", [("band", "x", "y"), ("band", "lon", "lat")])
def test_rows_named_as_columns_keep_gdals_names(tmp_path, dims):
    da = _array(("band", "y", "x"), 2).rename(dict(zip(("band", "y", "x"), dims, strict=True)))
    da = da.terrio.set_spatial_dims(x_dim=dims[2], y_dim=dims[1])
    da.terrio.to_raster(str(tmp_path / "s.zarr"))
    assert _dimensions(tmp_path / "s.zarr")["s"] == ["Band", "Y", "X"]


@pytest.mark.parametrize("leading", ["latitude", "lon"])
def test_bands_named_as_an_axis_keep_gdals_names_and_read_back(tmp_path, leading):
    da = _array(("band", "y", "x"), 2).rename(band=leading)
    da.terrio.to_raster(str(tmp_path / "s.zarr"))
    assert _dimensions(tmp_path / "s.zarr")["s"] == ["Band", "Y", "X"]
    with terrio.rio.open(str(tmp_path / "s.zarr")) as src:
        np.testing.assert_array_equal(src.read(), da.values)


@pytest.mark.parametrize("store", ["2024.zarr", "scene.v1.zarr", "S2A 2024.zarr", "météo.zarr"])
@pytest.mark.parametrize("leading", ["time", "année"])
def test_the_names_do_not_depend_on_the_stores_name(tmp_path, store, leading):
    da = _array(("time", "y", "x"), 2).rename(time=leading)
    da.terrio.to_raster(str(tmp_path / store))
    stem = store[: -len(".zarr")]
    assert _dimensions(tmp_path / store)[stem] == [leading, "y", "x"]


@pytest.mark.parametrize("name", ["a/b", "con", "année"])
def test_a_bands_name_no_directory_could_take_is_kept(tmp_path, name):
    da = _array(("band", "y", "x"), 2).rename(band=name)
    da.terrio.to_raster(str(tmp_path / "s.zarr"))
    assert _dimensions(tmp_path / "s.zarr")["s"] == [name, "y", "x"]
    with terrio.rio.open(str(tmp_path / "s.zarr")) as src:
        np.testing.assert_array_equal(src.read(), da.values)


@pytest.mark.parametrize(
    ("store", "dims"), [("time.zarr", ("time", "y", "x")), ("Band.zarr", ("band", "y", "x"))]
)
def test_a_store_named_after_its_bands_keeps_gdals_names_and_opens_in_xarray(tmp_path, store, dims):
    da = _array(dims, 2)
    da.terrio.to_raster(str(tmp_path / store))
    stem = store[: -len(".zarr")]
    assert _dimensions(tmp_path / store)[stem] == ["Band", "Y", "X"]
    np.testing.assert_array_equal(
        xr.open_zarr(tmp_path / store, consolidated=False)[stem].values, da.values
    )


def test_a_name_control_characters_spoil_keeps_gdals_names(tmp_path):
    da = (
        _array(("band", "y", "x"), 2)
        .rename(y="a\x7fb")
        .terrio.set_spatial_dims(x_dim="x", y_dim="a\x7fb")
    )
    da.terrio.to_raster(str(tmp_path / "s.zarr"))
    assert _dimensions(tmp_path / "s.zarr")["s"] == ["Band", "Y", "X"]


def test_names_given_that_repeat_the_arrays_are_refused(tmp_path):
    with pytest.raises(Exception, match="repeats another name"):
        _array(("band", "y", "x"), 2).terrio.to_raster(
            str(tmp_path / "x.zarr"), dimension_names="Band,Y,X"
        )


def test_bands_named_as_an_array_the_writer_adds_keep_gdals_names(tmp_path):
    da = _array(("band", "y", "x"), 2).rename(band="ovr_2x")
    da.terrio.to_raster(str(tmp_path / "s.zarr"), georeferencing_convention="CF")
    assert _dimensions(tmp_path / "s.zarr")["s"] == ["Band", "y", "x"]
