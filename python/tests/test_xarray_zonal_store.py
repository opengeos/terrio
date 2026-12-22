"""Zonal cubes written with xarray and opened again: `encode_geometry` and `decode_geometry`."""

import numpy as np
import pytest

xr = pytest.importorskip("xarray")
shapely = pytest.importorskip("shapely")

import terrio  # noqa: E402
import terrio.xarray  # noqa: E402,F401
from terrio import _terrio  # noqa: E402

HOLED = "POLYGON ((5 5, 25 5, 25 25, 5 25, 5 5), (10 10, 10 15, 15 15, 15 10, 10 10))"
PARTS = "MULTIPOLYGON (((30 30, 40 30, 40 40, 30 30)), ((41 41, 50 41, 50 50, 41 41)))"
CLOCKWISE = "POLYGON Z ((1 1 7, 1 3 7, 3 3 7, 1 1 7))"
OUTSIDE = "POLYGON ((80 80, 90 80, 90 90, 80 80))"
ZONES = [HOLED, PARTS, CLOCKWISE, OUTSIDE]


def _zones(crs, wkts=ZONES):
    names, codes = ["é", None, "c", ""], [1, None, 3, 4]
    features = [
        {
            "type": "Feature",
            "properties": {"id": i, "x": i / 2, "name": names[i], "code": codes[i]},
            "geometry": shapely.geometry.mapping(shapely.from_wkt(wkt)),
        }
        for i, wkt in enumerate(wkts)
    ]
    return terrio.Layer.from_geojson({"type": "FeatureCollection", "features": features}, crs=crs)


def _cube(crs):
    data = np.random.default_rng(0).random((2, 60, 60), "float32")
    coords = {
        "time": np.array(["2024-01-01", "2024-02-01T12:30"], "M8[ns]"),
        "y": np.arange(59.5, -0.5, -1),
        "x": np.arange(0.5, 60),
    }
    cube = xr.DataArray(data, coords, ("time", "y", "x"), name="ndvi")
    return cube.terrio.write_crs(crs)


def _check(got, expected, crs):
    """`got` holds the values, geometries, coordinates and CRS of `expected`."""
    assert set(got.data_vars) == set(expected.data_vars)
    for v in expected.data_vars:
        assert got[v].dims == expected[v].dims and got[v].dtype == expected[v].dtype
        np.testing.assert_array_equal(got[v].values, expected[v].values)
    assert shapely.equals(got.geometry.values, expected.geometry.values).all()
    assert set(got.coords) == set(expected.coords)
    for name in ("id", "x", "time", "statistic"):
        np.testing.assert_array_equal(got[name].values, expected[name].values)
    assert got.name.values.tolist() == ["é", "", "c", ""]  # no null string in either format
    np.testing.assert_array_equal(got.code.values, [1, np.nan, 3, 4])
    assert got.terrio.crs == crs
    first = next(iter(expected.data_vars))
    assert got[first].terrio.crs == crs
    np.testing.assert_array_equal(
        got[first].sel(geometry=got.geometry.values[1]).values, expected[first][1].values
    )


@pytest.mark.parametrize("crs", ["EPSG:4326", "EPSG:32631"])
@pytest.mark.parametrize("dataset", [False, True])
@pytest.mark.parametrize("decode_coords", [True, "all"])
@pytest.mark.parametrize("target", ["zarr", "netcdf"])
def test_a_stored_cube_comes_back(tmp_path, crs, dataset, decode_coords, target):
    cube, zones = _cube(crs), _zones(crs)
    if dataset:
        cube = xr.Dataset({"ndvi": cube, "count": cube * 2})
    stats = cube.terrio.zonal_stats(zones, stats=["mean", "count"])
    before = stats.copy()
    encoded = stats.terrio.encode_geometry()
    path = tmp_path / f"cube.{target}"
    if target == "zarr":
        pytest.importorskip("zarr")
        encoded.to_zarr(path)
        opened = xr.open_zarr(path, decode_coords=decode_coords)
    else:
        pytest.importorskip("scipy")
        encoded.to_netcdf(path, engine="scipy")
        opened = xr.open_dataset(path, engine="scipy", decode_coords=decode_coords)
    got = opened.terrio.decode_geometry()
    xr.testing.assert_identical(stats, before)  # the input is left as it is
    _check(got, before if dataset else before.to_dataset(), crs)
    again = got.terrio.encode_geometry()
    if target == "zarr":
        again.to_zarr(tmp_path / "again.zarr")
        got = xr.open_zarr(tmp_path / "again.zarr").terrio.decode_geometry()
        _check(got, before if dataset else before.to_dataset(), crs)
    opened.close()


def test_wkb_geometries(tmp_path):
    """`geometry_format="wkb"` gives the WKB of the Shapely geometries, in and out of a store."""
    cube, zones = _cube("EPSG:32631"), _zones("EPSG:32631")
    expected = cube.terrio.zonal_stats(zones, stats=["mean"])
    stats = cube.terrio.zonal_stats(zones, stats=["mean"], geometry_format="wkb")
    assert all(type(g) is bytes for g in stats.geometry.values)
    parsed = shapely.from_wkb(stats.geometry.values)
    assert shapely.to_wkb(parsed).tolist() == shapely.to_wkb(expected.geometry.values).tolist()
    assert shapely.has_z(parsed).tolist() == [False, False, True, False]
    xr.testing.assert_identical(stats.assign_coords(geometry=expected.geometry), expected)
    np.testing.assert_array_equal(
        stats.sel(geometry=stats.geometry.values[1]).values, expected[1].values
    )
    # The heights are dropped, as those of Shapely geometries, and the two kinds can be mixed.
    encoded = stats.terrio.encode_geometry()
    xr.testing.assert_identical(encoded, expected.terrio.encode_geometry())
    mixed = stats.geometry.values.copy()
    mixed[::2] = expected.geometry.values[::2]
    mixed = stats.assign_coords(geometry=("geometry", mixed, stats.geometry.attrs))
    xr.testing.assert_identical(mixed.terrio.encode_geometry(), encoded)
    buffers = np.array([memoryview(g) for g in stats.geometry.values], dtype=object)
    buffers[0] = bytearray(buffers[0])
    buffers = stats.assign_coords(geometry=("geometry", buffers, stats.geometry.attrs))
    xr.testing.assert_identical(buffers.terrio.encode_geometry(), encoded)
    ewkb = shapely.to_wkb(shapely.set_srid(expected.geometry.values, 32631), include_srid=True)
    ewkb = stats.assign_coords(geometry=("geometry", ewkb, stats.geometry.attrs))
    xr.testing.assert_identical(ewkb.terrio.encode_geometry(), encoded)
    pytest.importorskip("zarr")
    encoded.to_zarr(tmp_path / "cube.zarr")
    opened = xr.open_zarr(tmp_path / "cube.zarr").terrio
    got = opened.decode_geometry("wkb").geometry.values
    assert got.tolist() == shapely.to_wkb(opened.decode_geometry().geometry.values).tolist()
    missing = stats.geometry.values.copy()
    missing[1] = None
    with pytest.raises(ValueError, match="geometry 1 is missing"):
        stats.assign_coords(geometry=missing).terrio.encode_geometry()
    for call in (
        lambda: cube.terrio.zonal_stats(zones, geometry_format="wkt"),
        lambda: encoded.terrio.decode_geometry("wkt"),
    ):
        with pytest.raises(ValueError, match="'shapely' or 'wkb', not 'wkt'"):
            call()


def test_a_reduced_cube_without_a_crs_comes_back():
    """The result of an operation has no grid mapping in its encoding, a cube may have no CRS."""
    stats = _cube("EPSG:32631").terrio.zonal_stats(_zones("EPSG:32631"), stats=["mean"])
    got = stats.mean("time", keep_attrs=False).rename("m").terrio.encode_geometry()
    assert got.m.attrs == {"geometry": "geometry_container", "grid_mapping": "spatial_ref"}
    got = stats.isel(geometry=slice(0)).drop_vars("spatial_ref").terrio.encode_geometry()
    assert "grid_mapping" not in got.geometry_container.attrs
    got = got.terrio.decode_geometry()
    assert got.sizes == {"geometry": 0, "time": 2, "statistic": 1} and got.terrio.crs is None


def test_a_crs_under_another_name_comes_back():
    """`write_crs` on a zonal Dataset records the name on the Dataset only."""
    cube = xr.Dataset({"ndvi": _cube("EPSG:32631")})
    stats = cube.terrio.zonal_stats(_zones("EPSG:32631"), stats=["mean"])
    stats = stats.drop_vars("spatial_ref").terrio.write_crs(32631, grid_mapping_name="utm")
    encoded = stats.terrio.encode_geometry()
    assert encoded.geometry_container.attrs["grid_mapping"] == "utm"
    assert stats.ndvi.encoding["grid_mapping"] == "spatial_ref"  # the input is left as it is
    assert encoded.ndvi.attrs["grid_mapping"] == "utm"
    assert "grid_mapping" not in encoded.ndvi.encoding  # xarray refuses it in both
    got = encoded.reset_coords("utm").terrio.decode_geometry()  # as opened: a variable
    assert "utm" in got.coords and got.ndvi.terrio.crs == "EPSG:32631"


def test_only_the_geometries_are_read():
    stats = _cube("EPSG:4326").terrio.zonal_stats(_zones("EPSG:4326"), stats=["mean"])
    got = stats.chunk().terrio.encode_geometry().terrio.decode_geometry()
    assert got.ndvi.chunks is not None
    np.testing.assert_array_equal(got.ndvi.values, stats.values)


def test_the_command_lines_zarr_cube_is_the_same(tmp_path):
    """`terrio zonal-stats` writes the arrays and attributes `encode_geometry` gives."""
    pytest.importorskip("zarr")
    cube, zones = _cube("EPSG:4326"), _zones("EPSG:4326")
    cube.isel(time=0, drop=True).terrio.to_raster(tmp_path / "t.tif")
    terrio.write_vector(zones, str(tmp_path / "zones.gpkg"))
    out = tmp_path / "ndvi.zarr"
    args = ["zonal-stats", tmp_path / "zones.gpkg", out, "--raster", tmp_path / "t.tif"]
    assert _terrio.cli_main(["terrio", *map(str, args), "--stats", "mean"]) == 0
    stored = xr.open_zarr(out)
    stats = cube.isel(time=[0]).terrio.zonal_stats(zones, stats=["mean"])
    encoded = stats.terrio.encode_geometry()
    arrays = [v for v in encoded.variables if v.startswith("geometry_")]
    assert len(arrays) == 6
    for v in arrays:
        assert stored[v].attrs == encoded[v].attrs and stored[v].dims == encoded[v].dims
        if v != "geometry_container":
            np.testing.assert_array_equal(stored[v].values, encoded[v].values)
    got = stored.terrio.decode_geometry()
    assert shapely.equals(got.geometry.values, stats.geometry.values).all()
    np.testing.assert_allclose(got.ndvi.values, stats.isel(time=0).values, rtol=1e-6)
    assert got.terrio.crs == "EPSG:4326"


def test_what_cf_polygons_cannot_store_is_refused():
    cube = _cube("EPSG:4326")
    stats = cube.terrio.zonal_stats(_zones("EPSG:4326"), stats=["mean"])
    with pytest.raises(ValueError, match="no geometry coordinate"):
        cube.terrio.encode_geometry()
    with pytest.raises(ValueError, match=r"geometry_x.*rename"):
        stats.rename(id="geometry_x").terrio.encode_geometry()
    with pytest.raises(ValueError, match="without providing an explicit name"):
        stats.rename(None).terrio.encode_geometry()
    for bad, error in [
        (None, "geometry 1 is missing"),
        (np.nan, "geometry 1 is missing"),
        (shapely.Point(1, 2), "geometry 1 is not a polygon"),
        (shapely.Polygon(), "geometry 1 is empty"),
    ]:
        geometry = stats.geometry.values.copy()
        geometry[1] = bad
        with pytest.raises((ValueError, terrio.InvalidArgumentError), match=error):
            stats.assign_coords(geometry=geometry).terrio.encode_geometry()


def test_a_store_without_the_cf_polygons_is_refused():
    stats = _cube("EPSG:4326").terrio.zonal_stats(_zones("EPSG:4326"), stats=["mean"])
    encoded = stats.terrio.encode_geometry()
    with pytest.raises(ValueError, match="found 0"):
        encoded.drop_vars("geometry_container").terrio.decode_geometry()
    attrs = encoded.geometry_container.attrs
    attrs["node_coordinates"] = "geometry_y geometry_x"  # CF: in any order, told by `axis`
    geometries = encoded.terrio.decode_geometry().geometry.values
    assert shapely.equals(geometries, stats.geometry.values).all()
    del encoded.geometry_y.attrs["axis"]
    with pytest.raises(ValueError, match="axis"):
        encoded.terrio.decode_geometry()
    with pytest.raises(ValueError, match="no variable 'geometry_node_count'"):
        encoded.drop_vars("geometry_node_count").terrio.decode_geometry()
    del attrs["interior_ring"]
    with pytest.raises(ValueError, match="no interior_ring"):
        encoded.terrio.decode_geometry()


def test_duplicate_node_coordinate_axis_is_refused():
    stats = _cube("EPSG:4326").terrio.zonal_stats(_zones("EPSG:4326"), stats=["mean"])
    encoded = stats.terrio.encode_geometry()
    encoded["geometry_x2"] = encoded["geometry_x"].copy()
    encoded.geometry_container.attrs["node_coordinates"] = "geometry_x geometry_x2 geometry_y"
    with pytest.raises(ValueError, match="axis"):
        encoded.terrio.decode_geometry()


def test_count_array_dtypes_are_validated():
    stats = _cube("EPSG:4326").terrio.zonal_stats(_zones("EPSG:4326"), stats=["mean"])
    encoded = stats.terrio.encode_geometry()
    # Wider integers whose values fit in int32 decode cleanly.
    widened = encoded.copy()
    for name in ("geometry_node_count", "geometry_part_node_count", "geometry_interior_ring"):
        widened[name] = (widened[name].dims, widened[name].values.astype(np.int64))
    assert shapely.equals(
        widened.terrio.decode_geometry().geometry.values, stats.geometry.values
    ).all()

    # Fractional, non-finite, and out-of-range counts are rejected instead of truncated/wrapped.
    overflow = encoded.copy()
    overflow["geometry_node_count"] = (
        overflow["geometry_node_count"].dims,
        overflow["geometry_node_count"].values.astype(np.int64) + (1 << 32),
    )
    with pytest.raises(ValueError, match="int32 range"):
        overflow.terrio.decode_geometry()

    fractional = encoded.copy()
    fractional["geometry_node_count"] = (
        fractional["geometry_node_count"].dims,
        fractional["geometry_node_count"].values.astype(np.float64) + 0.5,
    )
    with pytest.raises(ValueError, match="finite integers"):
        fractional.terrio.decode_geometry()

    with_nan = encoded.copy()
    vals = with_nan["geometry_part_node_count"].values.astype(np.float64)
    vals[0] = np.nan
    with_nan["geometry_part_node_count"] = (with_nan["geometry_part_node_count"].dims, vals)
    with pytest.raises(ValueError, match="finite integers"):
        with_nan.terrio.decode_geometry()
