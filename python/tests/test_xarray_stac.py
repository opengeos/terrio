"""`terrio.xarray.open_stac` on local COGs and synthetic STAC item dicts (no network).

Three items of one UTM zone sit on one pixel lattice (offsets of whole pixels, not of whole
tiles); their pixels are compared with `open_rasterio` of the same files, windowed and placed on
the cube's grid.
"""

import contextlib
import copy
import importlib
import os
import re
import signal
import sys
import threading
import time
import warnings
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pytest

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")

from affine import Affine  # noqa: E402
from test_remote_reads import Server  # noqa: E402

import terrio  # noqa: E402
import terrio.rio as rio  # noqa: E402
import terrio.xarray as txr  # noqa: E402
from terrio import _terrio  # noqa: E402
from terrio.xarray import _ahead, _io, _stac, _zonal  # noqa: E402
from terrio.xarray.exceptions import NoDataInBounds  # noqa: E402


def _imports(module):
    """Whether a module imports, so that xarray can use it.

    Args:
        module: The module's name.

    Returns:
        bool: True when it imports.
    """
    try:
        importlib.import_module(module)
    except Exception:  # an install that does not load counts as none
        return False
    return True


# xarray writes NetCDF through one of these; none is a terrio dependency.
HAS_NETCDF_WRITER = any(_imports(m) for m in ("netCDF4", "h5netcdf", "scipy.io"))

SIZE = 200
TILE = 64
X0, Y0 = 500000.0, 4600000.0
# (id, datetime, column offset, row offset) on the lattice of 10 m pixels; sorted by time, the
# items are 20230703-b, 20230705-a, 20230705-c.
ITEMS = [
    ("a", "2023-07-05T10:30:00Z", 0, 0),
    ("b", "2023-07-03T10:30:00.500000Z", 150, 0),
    ("c", "2023-07-05T10:30:01Z", 50, 100),
]


def _transform(col, row, crs_x0=X0, crs_y0=Y0, size=10.0):
    return Affine(size, 0.0, crs_x0 + col * size, 0.0, -size, crs_y0 - row * size)


def _write(path, seed, transform, crs="EPSG:32631", dtype="uint16", nodata=0, size=SIZE):
    rng = np.random.default_rng(seed)
    pixels = rng.integers(1, 5000, (1, size, size)).astype(dtype)
    pixels[:, :5, :7] = nodata
    profile = dict(
        driver="GTiff",
        width=size,
        height=size,
        count=1,
        dtype=dtype,
        crs=crs,
        transform=transform,
        nodata=nodata,
        tiled=True,
        blockxsize=TILE,
        blockysize=TILE,
        compress="deflate",
    )
    with rio.open(path, "w", **profile) as dst:
        dst.write(pixels)


def _item(name, when, href_for, transform, *, proj=True, crs="EPSG:32631", size=SIZE, bbox=None):
    asset = {"type": "image/tiff; application=geotiff; profile=cloud-optimized", "roles": ["data"]}
    props = {"datetime": when}
    if proj:
        props.update({"proj:code": crs, "proj:transform": list(transform)[:6]})
        props["proj:shape"] = [size, size]
    return {
        "type": "Feature",
        "stac_version": "1.0.0",
        "stac_extensions": [],
        "links": [],
        "geometry": None,
        "id": name,
        "bbox": bbox or [3.0, 41.5, 3.4, 41.9],
        "properties": props,
        "assets": {
            "red": {**asset, "href": href_for(name, "red"), "title": "Red"},
            "nir": {**asset, "href": href_for(name, "nir")},
            "thumbnail": {"type": "image/jpeg", "roles": ["thumbnail"], "href": "x.jpg"},
        },
    }


@pytest.fixture(scope="module")
def cog_dir(tmp_path_factory):
    d = tmp_path_factory.mktemp("stac")
    for k, (name, _, col, row) in enumerate(ITEMS):
        for j, band in enumerate(("red", "nir")):
            _write(d / f"{name}_{band}.tif", 10 * k + j, _transform(col, row))
    return d


@pytest.fixture
def items(cog_dir):
    return [
        _item(name, when, lambda n, b: str(cog_dir / f"{n}_{b}.tif"), _transform(col, row))
        for name, when, col, row in ITEMS
    ]


def _expected(ds, path):
    """`open_rasterio` of a file, on the cube's grid (0 where the file has no pixel)."""
    da = txr.open_rasterio(str(path)).isel(band=0, drop=True)
    return da.reindex(x=ds.x, y=ds.y, method="nearest", tolerance=1.0, fill_value=0).values


def test_pixels_equal_open_rasterio_of_each_file(items, cog_dir):
    ds = txr.open_stac(items, ["red", "nir"])
    assert set(ds.data_vars) == {"red", "nir"}
    assert ds.red.dims == ("time", "y", "x") and ds.red.dtype == np.uint16
    # Sorted by time; one time step per item.
    assert list(ds.id.values) == ["b", "a", "c"]
    assert ds.time.dtype == np.dtype("datetime64[ns]")
    assert ds.time.values[0] == np.datetime64("2023-07-03T10:30:00.500000000")
    assert ds.sizes == {"time": 3, "y": 300, "x": 350}
    assert ds.terrio.crs == "EPSG:32631"
    assert ds.terrio.transform() == _transform(0, 0)
    assert ds.red.attrs["_FillValue"] == 0 and ds.red.attrs["long_name"] == "Red"
    assert "_FillValue" in ds.nir.attrs and "long_name" not in ds.nir.attrs
    assert ds.red.encoding["grid_mapping"] == "spatial_ref"
    single = txr.open_rasterio(str(cog_dir / "a_red.tif"))
    np.testing.assert_allclose(ds.x.values[:SIZE], single.x.values)
    np.testing.assert_allclose(ds.y.values[:SIZE], single.y.values)
    for band in ("red", "nir"):
        for k, name in enumerate(ds.id.values):
            np.testing.assert_array_equal(
                ds[band].isel(time=k).values, _expected(ds, cog_dir / f"{name}_{band}.tif")
            )


def test_assets_default_to_the_data_geotiffs(items):
    ds = txr.open_stac(items)
    assert list(ds.data_vars) == ["red", "nir"]
    assert list(txr.open_stac(items, "nir").data_vars) == ["nir"]


def test_accepts_feature_collection_and_pystac(items):
    expected = txr.open_stac(items, ["red"]).red.values
    collection = {"type": "FeatureCollection", "features": items}
    np.testing.assert_array_equal(txr.open_stac(collection, ["red"]).red.values, expected)
    np.testing.assert_array_equal(
        txr.open_stac(items[0], ["red"]).red.values[0, :SIZE, :SIZE], expected[1, :SIZE, :SIZE]
    )
    pystac = pytest.importorskip("pystac")
    objs = [pystac.Item.from_dict(copy.deepcopy(i)) for i in items]
    np.testing.assert_array_equal(txr.open_stac(objs, ["red"]).red.values, expected)
    with pytest.raises(TypeError, match="URL"):
        txr.open_stac("https://example.com/search", ["red"])


def test_geometry_sets_an_aligned_grid_and_reads_windows(items, cog_dir):
    # 1 km x 1 km across the corner of a, b and c, not on the lattice.
    bounds = (501234.5, 4598503.3, 502034.5, 4599203.3)
    ds = txr.open_stac(items, ["red"], geometry=bounds, crs="EPSG:32631")
    t = ds.terrio.transform()
    assert (t.c - X0) % 10 == 0 and (Y0 - t.f) % 10 == 0 and t.a == 10 and t.e == -10
    left, bottom, right, top = ds.terrio.bounds()
    assert left <= bounds[0] < left + 10 and bottom <= bounds[1] < bottom + 10
    assert right - 10 < bounds[2] <= right and top - 10 < bounds[3] <= top
    assert list(ds.id.values) == ["b", "a", "c"]
    for k, name in enumerate(ds.id.values):
        np.testing.assert_array_equal(
            ds.red.isel(time=k).values, _expected(ds, cog_dir / f"{name}_red.tif")
        )


def test_geometry_in_lon_lat_and_geojson(items):
    bounds = (3.005, 41.535, 3.015, 41.545)
    from_bounds = txr.open_stac(items, ["red"], geometry=bounds)
    x0, y0, x1, y1 = bounds
    ring = [[x0, y0], [x1, y0], [x1, y1], [x0, y1], [x0, y0]]
    geojson = {"type": "Polygon", "coordinates": [ring]}
    from_geojson = txr.open_stac(items, ["red"], geometry=geojson)
    assert from_geojson.terrio.crs == "EPSG:32631"
    assert from_geojson.sizes == from_bounds.sizes


def test_geometry_misses_every_item(items):
    with pytest.raises(NoDataInBounds, match="footprint"):
        txr.open_stac(items, ["red"], geometry=(100.0, 10.0, 100.1, 10.1))
    # Inside the items' footprint (bbox), but on none of their pixels.
    with pytest.raises(NoDataInBounds, match="pixels"):
        txr.open_stac(items, ["red"], geometry=(3.3, 41.8, 3.31, 41.81))


def test_footprint_filtering_opens_no_file_of_a_missing_item_and_reads_windows(cog_dir, tmp_path):
    """Dropped items (one with proj:*, one without) cost no request; a window costs its tiles."""
    for name, *_ in ITEMS:
        (tmp_path / f"{name}_red.tif").write_bytes((cog_dir / f"{name}_red.tif").read_bytes())
    server = Server(tmp_path)
    try:
        terrio.clear_http_cache()

        def href(n, b):
            return f"{server.url}/{n}_{b}.tif"

        near = [_item(n, w, href, _transform(c, r)) for n, w, c, r in ITEMS]
        far = [
            _item(
                "far", "2023-07-06T10:00:00Z", href, _transform(0, 0), bbox=[20.0, 10.0, 20.4, 10.4]
            ),
            _item(
                "far-no-proj",
                "2023-07-07T10:00:00Z",
                href,
                _transform(0, 0),
                proj=False,
                bbox=[20.0, 10.0, 20.4, 10.4],
            ),
        ]
        bounds = (500100.0, 4599500.0, 500400.0, 4599900.0)  # inside a
        ds = txr.open_stac(near + far, ["red"], geometry=bounds, crs="EPSG:32631")
        assert list(ds.id.values) == ["a"]
        assert all(row[2] != 404 for row in server.log), server.log
        opened = len(server.log)
        values = ds.red.compute().values[0]
        reference = txr.open_rasterio(f"{server.url}/a_red.tif").isel(band=0, drop=True)
        np.testing.assert_array_equal(
            values, reference.reindex(x=ds.x, y=ds.y, method="nearest", tolerance=1.0).values
        )
        window_bytes = server.bytes_sent()
        assert all(row[2] != 404 for row in server.log)
        assert opened > 0
        assert window_bytes < (tmp_path / "a_red.tif").stat().st_size
    finally:
        server.close()
        terrio.clear_http_cache()


def test_items_without_proj_metadata_are_opened_and_give_the_same_cube(items, cog_dir):
    bare = [
        _item(n, w, lambda n_, b: str(cog_dir / f"{n_}_{b}.tif"), _transform(c, r), proj=False)
        for n, w, c, r in ITEMS
    ]
    with_proj = txr.open_stac(items, ["red", "nir"])
    ds = txr.open_stac(bare, ["red", "nir"])
    xr.testing.assert_identical(ds, with_proj)
    np.testing.assert_array_equal(ds.nir.values, with_proj.nir.values)


def test_proj_metadata_that_disagrees_with_the_file_is_an_error(items):
    items[1]["assets"]["red"]["proj:shape"] = [SIZE + 1, SIZE]  # item b, the first by time
    with pytest.raises(ValueError, match="item 'b'.*proj"):
        txr.open_stac(items, ["red"])


def test_another_crs_is_an_error_naming_the_item(items, cog_dir, tmp_path):
    _write(tmp_path / "d_red.tif", 7, _transform(0, 0, 400000.0), crs="EPSG:32632")
    other = _item(
        "d",
        "2023-07-08T10:00:00Z",
        lambda n, b: str(tmp_path / "d_red.tif"),
        _transform(0, 0, 400000.0),
        crs="EPSG:32632",
    )
    with pytest.raises(ValueError, match=r"item 'd'.*EPSG:32632.*pass dst_crs"):
        txr.open_stac([*items, other], ["red"])


def test_items_off_the_lattice_are_an_error_naming_the_item(items, tmp_path):
    shifted = Affine(10.0, 0.0, X0 + 5.0, 0.0, -10.0, Y0)
    _write(tmp_path / "e_red.tif", 8, shifted)
    other = _item("e", "2023-07-08T10:00:00Z", lambda n, b: str(tmp_path / "e_red.tif"), shifted)
    with pytest.raises(ValueError, match=r"item 'e'.*off the pixel lattice"):
        txr.open_stac([*items, other], ["red"])
    finer = Affine(5.0, 0.0, X0, 0.0, -5.0, Y0)
    _write(tmp_path / "f_red.tif", 9, finer)
    other = _item("f", "2023-07-08T10:00:00Z", lambda n, b: str(tmp_path / "f_red.tif"), finer)
    with pytest.raises(ValueError, match=r"item 'f'.*pixels of \(5.0, 5.0\).*pass resolution"):
        txr.open_stac([*items, other], ["red"])
    assert txr.open_stac([*items, other], ["red"], resolution=10).sizes["x"] == 350


def test_resolution_is_a_positive_pixel_size(items):
    assert txr.open_stac(items, ["red"], resolution=10).sizes["x"] == 350
    assert txr.open_stac(items, ["red"], resolution=(10, 10)).sizes["x"] == 350
    assert txr.open_stac(items, ["red"], resolution=5).sizes["x"] == 700
    for bad in ((10, 10, 10), -10, (10, -10), np.inf, "fine"):
        with pytest.raises(ValueError, match="not a positive pixel size"):
            txr.open_stac(items, ["red"], resolution=bad)


def test_chunks_are_whole_multiples_of_the_source_tiles(items):
    ds = txr.open_stac(items, ["red"])
    time, y, x = ds.red.chunks
    assert set(time) == {1}
    # Inner chunks are whole tiles; the first is short where the cube starts inside a tile of
    # the first item (b, 150 columns east of the cube's west edge).
    assert all(c % TILE == 0 for c in y[:-1]) and all(c % TILE == 0 for c in x[1:-1])
    assert x[0] == 150 % TILE
    big = txr.open_stac(items, ["red"], chunks={"time": 3, "y": 128, "x": 128})
    assert big.red.chunks[0] == (3,) and big.red.chunks[1][0] == 128
    np.testing.assert_array_equal(big.red.values, ds.red.values)
    with pytest.warns(UserWarning, match="smaller than the source's tiles"):
        small = txr.open_stac(items, ["red"], chunks=32)
    np.testing.assert_array_equal(small.red.values, ds.red.values)
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        txr.open_stac(items, ["red"], chunks=TILE)
    for missing in (None, False, 0):
        with pytest.raises(ValueError, match="chunks"):
            txr.open_stac(items, ["red"], chunks=missing)


def test_a_chunk_reads_only_the_items_covering_it(items, monkeypatch):
    opened = []
    acquire = _io._RasterPool.acquire

    def counting(self):
        opened.append(self.path)
        return acquire(self)

    ds = txr.open_stac(items, ["red"], chunks=TILE)
    monkeypatch.setattr(_io._RasterPool, "acquire", counting)
    # The top-left tile of the cube is covered by item a only.
    ds.red.isel(y=slice(0, TILE), x=slice(0, TILE)).compute()
    # The file name after either separator: Windows paths use backslashes.
    assert [re.split(r"[\\/]", p)[-1] for p in opened] == ["a_red.tif"]


def test_dataset_round_trips_through_pickle_and_computes(items):
    import pickle

    ds = txr.open_stac(items, ["red"])
    again = pickle.loads(pickle.dumps(ds))
    np.testing.assert_array_equal(again.red.values, ds.red.values)


def test_chunks_start_on_the_tiles_of_the_first_item(items):
    import dask

    # A window that starts 37 rows and 20 columns into tiles of item a's lattice; the first item
    # (the earliest) is b, 150 columns east of a.
    bounds = (500000.0 + 20 * 10, 4600000.0 - 190 * 10, 500000.0 + 330 * 10, 4600000.0 - 37 * 10)
    with dask.config.set({"array.chunk-size": "20KiB"}):
        ds = txr.open_stac(items, ["red"], geometry=bounds, crs="EPSG:32631")
    t = ds.terrio.transform()
    assert ds.id.values[0] == "b"
    row0, col0 = round((Y0 - t.f) / 10), round((t.c - X0) / 10) - 150
    _, ys, xs = ds.red.chunks
    assert len(ys) > 1 and len(xs) > 1
    for sizes, origin in ((ys, row0), (xs, col0)):
        edges = np.cumsum(sizes)[:-1] + origin
        assert (edges % TILE == 0).all(), (sizes, origin)


def test_the_cube_covers_a_lon_lat_geometry_whose_edges_curve_in_the_grid_crs(items):
    from terrio.rio import warp

    bounds = (3.0, 41.52, 3.04, 41.55)
    ds = txr.open_stac(items, ["red"], geometry=bounds)
    xmin, ymin, xmax, ymax = warp.transform_bounds("EPSG:4326", "EPSG:32631", *bounds)
    left, bottom, right, top = ds.terrio.bounds()
    assert left <= xmin and bottom <= ymin and right >= xmax and top >= ymax


def test_an_item_of_another_data_type_is_an_error_when_read(items, tmp_path):
    _write(tmp_path / "g_red.tif", 3, _transform(0, 0), dtype="int16")
    items[0]["assets"]["red"]["href"] = str(tmp_path / "g_red.tif")  # item a, after b in time
    ds = txr.open_stac(items[:2], ["red"])
    with pytest.raises(ValueError, match="data type"):
        ds.red.compute()


def test_a_window_is_requested_in_one_request_per_run_of_tiles(tmp_path, monkeypatch):
    """The tiles a window needs in one row come in one request, not in pieces fetched at once."""
    rng = np.random.default_rng(1)
    pixels = rng.integers(0, 60000, (1, 1024, 2048)).astype("uint16")  # two 2 MiB tiles
    transform = _transform(0, 0)
    profile = dict(
        driver="GTiff", width=2048, height=1024, count=1, dtype="uint16", crs="EPSG:32631",
        transform=transform, tiled=True, blockxsize=1024, blockysize=1024,
    )  # fmt: skip
    for name in ("one", "two"):
        with rio.open(tmp_path / f"{name}.tif", "w", **profile) as dst:
            dst.write(pixels)
    server = Server(tmp_path)

    def pixel_requests(name):
        terrio.clear_http_cache()
        item = _item(name, "2023-07-05T00:00:00Z", lambda n, b: f"{server.url}/{n}.tif",
                     transform, size=1024)  # fmt: skip
        item["properties"]["proj:shape"] = [1024, 2048]
        ds = txr.open_stac([item], ["red"], chunks=-1)
        server.log.clear()
        np.testing.assert_array_equal(ds.red.values[0], pixels[0])
        return [row for row in server.log if row[3] > 100_000]

    monkeypatch.delenv("TERRIO_HTTP_MULTIRANGE", raising=False)
    monkeypatch.delenv("GDAL_HTTP_MULTIRANGE", raising=False)
    try:
        assert len(pixel_requests("one")) == 1
        monkeypatch.setenv("TERRIO_HTTP_MULTIRANGE", "PARALLEL")  # the choice of the environment
        assert len(pixel_requests("two")) > 1
    finally:
        server.close()
        terrio.clear_http_cache()


def _bands(items, name, **band):
    for item in items:
        item["assets"][name]["raster:bands"] = [dict(band)]
    return items


def test_masked_gives_nan_for_nodata_as_open_rasterio(items, cog_dir):
    ds = txr.open_stac(items, ["red"], masked=True)
    assert ds.red.dtype == np.float32
    assert "_FillValue" not in ds.red.attrs
    assert ds.red.encoding["_FillValue"] == 0 and ds.red.encoding["dtype"] == np.uint16
    for k, name in enumerate(ds.id.values):
        da = txr.open_rasterio(str(cog_dir / f"{name}_red.tif"), masked=True).isel(band=0)
        expected = da.reindex(x=ds.x, y=ds.y, method="nearest", tolerance=1.0).values
        got = ds.red.isel(time=k).values
        assert np.isnan(got).any()  # nodata, and pixels no item covers
        np.testing.assert_array_equal(got, expected)


def test_mask_and_scale_applies_each_items_raster_bands_scale_and_offset(items, cog_dir):
    _bands(items, "red", nodata=0, scale=0.0001, offset=-0.1)
    items[0]["assets"]["red"]["raster:bands"] = [{"nodata": 0, "scale": 0.0001, "offset": 0.0}]
    ds = txr.open_stac(items, ["red"], mask_and_scale=True)
    masked = txr.open_stac(items, ["red"], masked=True)
    assert ds.red.dtype == np.float32
    # The items' offsets differ: none is recorded for the whole variable.
    assert "scale_factor" not in ds.red.encoding and "add_offset" not in ds.red.encoding
    offsets = {it["id"]: it["assets"]["red"]["raster:bands"][0]["offset"] for it in items}
    for k, name in enumerate(ds.id.values):
        expected = masked.red.isel(time=k).values.copy()
        np.multiply(expected, 0.0001, out=expected)
        if offsets[name]:
            np.add(expected, offsets[name], out=expected)
        np.testing.assert_array_equal(ds.red.isel(time=k).values, expected)
    uniform = _bands(items, "red", nodata=0, scale=0.0001, offset=-0.1)
    same = txr.open_stac(uniform, ["red"], mask_and_scale=True)
    assert same.red.encoding["scale_factor"] == 0.0001 and same.red.encoding["add_offset"] == -0.1


def test_masked_without_scale_ignores_raster_bands_scale(items):
    _bands(items, "red", nodata=0, scale=0.0001, offset=-0.1)
    masked = txr.open_stac(items, ["red"], masked=True).red
    raw = txr.open_stac(items, ["red"]).red
    np.testing.assert_array_equal(masked.values, raw.where(raw != 0).values.astype(np.float32))


def test_a_raster_bands_nodata_is_the_value_masked(items):
    _bands(items, "red", nodata=4000)
    raw = txr.open_stac(items, ["red"]).red.values
    masked = txr.open_stac(items, ["red"], masked=True).red.values
    assert (raw == 4000).any()
    assert np.isnan(masked[raw == 4000]).all()
    # The file's own nodata (0) is a value then, except where no item covers the pixel.
    assert not np.isnan(masked[(raw == 0)]).all()


def _told(order, grid):
    """What a variable's sequence tells after each block of `order`."""
    sequence = _ahead._Sequence()
    return [sequence.next(block, grid) for block in order]


def test_the_order_of_blocks_is_known_from_the_line_before():
    grid = (3, 4, 5)
    lines = [[(t, y, x) for x in range(5)] for y in range(4) for t in range(3)]
    told = dict(zip(sum(lines, []), _told(sum(lines, []), grid), strict=True))
    # None before 6 blocks came where they were told.
    first = [block for block, blocks in told.items() if blocks][0]
    assert first == (1, 0, 3)
    assert told[first] == [(1, 0, 4), (2, 0, 0), (2, 0, 1), (2, 0, 2)]
    # Then as the line before went on: over the end of the line, and to the next y.
    assert told[1, 2, 3][:4] == [(1, 2, 4), (2, 2, 0), (2, 2, 1), (2, 2, 2)]
    assert told[2, 2, 3][:3] == [(2, 2, 4), (0, 3, 0), (0, 3, 1)]
    assert told[2, 3, 4] == []
    for block, blocks in told.items():
        assert len(blocks) <= _ahead._AHEAD_BLOCKS and block not in blocks
        assert all(0 <= i < n for b in blocks for i, n in zip(b, grid, strict=True))


def test_blocks_computed_last_to_first_are_told_too():
    grid = (1, 3, 5)
    order = [(0, y, x) for y in reversed(range(3)) for x in reversed(range(5))]
    told = dict(zip(order, _told(order, grid), strict=True))
    assert told[0, 1, 1][:3] == [(0, 1, 0), (0, 0, 4), (0, 0, 3)]
    assert told[0, 0, 0] == []


def test_a_second_computation_is_told_as_the_first():
    grid = (2, 4, 5)
    order = [(t, y, x) for t in range(2) for y in range(4) for x in range(5)]
    told = _told(order * 2, grid)
    first, second = (sum(map(len, t)) for t in (told[: len(order)], told[len(order) :]))
    assert 0 < first <= second


def test_windows_over_a_few_blocks_each_tell_almost_nothing():
    rng = np.random.default_rng(3)
    corners = [tuple(int(i) for i in rng.integers(0, (6, 3, 3))) for _ in range(40)]
    order = [(t, y + i, x + j) for t, y, x in corners for i in (0, 1) for j in (0, 1)]
    assert sum(map(len, _told(order, (6, 4, 4)))) < len(order) / 20


def test_blocks_in_no_order_tell_nothing():
    rng = np.random.default_rng(0)
    order = [tuple(int(i) for i in rng.integers(0, 40, 3)) for _ in range(300)]
    assert not any(_told(order, (40, 40, 40)))


def test_the_next_blocks_are_fetched_while_one_is_computed(tmp_path, monkeypatch):
    """The same pixels and requests, but the reads in sequence no longer wait one by one."""
    import pickle

    import dask

    pixels = np.random.default_rng(1).integers(1, 60000, (1, 512, 2048)).astype("uint16")
    transform = _transform(0, 0)
    profile = dict(
        driver="GTiff", width=2048, height=512, count=1, dtype="uint16", crs="EPSG:32631",
        transform=transform, tiled=True, blockxsize=256, blockysize=256, nodata=0,
    )  # fmt: skip
    with rio.open(tmp_path / "a.tif", "w", **profile) as dst:
        dst.write(pixels)
    server = Server(tmp_path)
    item = _item("a", "2023-07-05T00:00:00Z", lambda n, b: f"{server.url}/{n}.tif", transform)
    item["properties"]["proj:shape"] = [512, 2048]
    item["bbox"] = None
    threads = set()
    opened = _stac._opened_ahead

    def recorded(*args):
        threads.add(threading.current_thread().name)
        return opened(*args)

    def compute(**config):
        terrio.clear_http_cache()
        threads.clear()
        ds = txr.open_stac([item], ["red"], chunks={"time": 1, "y": 256, "x": 256})
        ds = pickle.loads(pickle.dumps(ds))
        server.log.clear()
        with dask.config.set(scheduler="sync", **config):
            np.testing.assert_array_equal(ds.red.values[0], pixels[0])
        assert not _ahead._AHEAD._files and _ahead._AHEAD._nbytes == 0
        return len(server.log)

    monkeypatch.setattr(_stac, "_opened_ahead", recorded)
    try:
        requests = compute()
        assert threads and all(name.startswith("terrio-read-ahead") for name in threads)
        with terrio.thread_limit(1):  # no thread to fetch with
            alone = compute()
        assert not threads
        assert requests <= alone + 2
        most = []
        tell = _ahead._Sequence.next
        start = _ahead._ReadAhead.start

        def told(self, *args):
            most.append(0)
            return tell(self, *args)

        def started(self, *args):
            most[-1] += 1
            return start(self, *args)

        with monkeypatch.context() as patch, terrio.thread_limit(2):
            patch.setattr(_ahead._Sequence, "next", told)
            patch.setattr(_ahead._ReadAhead, "start", started)
            compute()
        assert max(most) == 2  # files opened ahead for a block, as the limit says

        def fails(*args):
            raise OSError("no connection")

        monkeypatch.setattr(_stac, "_opened_ahead", fails)
        compute()  # the read opens the file itself
        monkeypatch.setattr(_stac, "_opened_ahead", opened)

        # What a computation that fails half way leaves is let go, also without a plan.
        monkeypatch.setattr(_ahead, "_begin_plans", lambda key: None)
        monkeypatch.setattr(_ahead, "_AHEAD_SECONDS", 0.5)
        monkeypatch.setattr(_ahead, "_AHEAD", _ahead._ReadAhead())
        blocks = []

        def stops(block):
            blocks.append(block)
            if len(blocks) == 10:
                raise ValueError("stopped")
            return block

        ds = txr.open_stac([item], ["red"], chunks={"time": 1, "y": 256, "x": 256})
        cube = ds.red.data.map_blocks(stops, meta=ds.red.data._meta)
        with dask.config.set(scheduler="sync"), pytest.raises(ValueError, match="stopped"):
            cube.compute()
        assert _ahead._AHEAD._files
        deadline = time.monotonic() + 20
        while _ahead._AHEAD._files and time.monotonic() < deadline:
            time.sleep(0.05)
        assert not _ahead._AHEAD._files and _ahead._AHEAD._nbytes == 0
    finally:
        server.close()
        terrio.clear_http_cache()


def test_zonal_stats_has_the_windows_it_reads_fetched_in_order(tmp_path, monkeypatch):
    """Each window once, in dask's order, those near a zone only, whatever is computed from them."""
    import dask

    transform = _transform(0, 0)
    profile = dict(
        driver="GTiff", width=1024, height=1024, count=1, dtype="uint16", crs="EPSG:32631",
        transform=transform, tiled=True, blockxsize=256, blockysize=256, nodata=0,
    )  # fmt: skip
    rng = np.random.default_rng(1)
    names = [f"{band}{day}" for day in range(3) for band in ("red", "nir")]
    for name in names:
        with rio.open(tmp_path / f"{name}.tif", "w", **profile) as dst:
            dst.write(rng.integers(1, 60000, (1, 1024, 1024)).astype("uint16"))
    with rio.open(tmp_path / "weight.tif", "w", **profile) as dst:
        dst.write(rng.integers(1, 100, (1, 1024, 1024)).astype("uint16"))
    server = Server(tmp_path)
    items = []
    for day in range(3):
        href = lambda n, b, day=day: f"{server.url}/{b}{day}.tif"  # noqa: E731
        item = _item(f"i{day}", f"2023-07-0{day + 1}T00:00:00Z", href, transform)
        item["properties"]["proj:shape"] = [1024, 1024]
        item["bbox"] = None
        items.append(item)
    weight_url = f"{server.url}/weight.tif"
    weight_item = _item("w0", "2023-07-01T00:00:00Z", lambda n, b: weight_url, transform)
    weight_item["properties"]["proj:shape"] = [1024, 1024]
    weight_item["bbox"] = None
    x, y, size = transform.c, transform.f, transform.a
    # Every tile but the last column's, and of the last row only the first.
    features = []
    for r in range(20, 1024, 128):
        for c in range(20, 700, 128):
            if r < 700 or c < 200:
                w, e, n, s = x + c * size, x + (c + 60) * size, y - r * size, y - (r + 60) * size
                ring = [[w, s], [e, s], [e, n], [w, n], [w, s]]
                geometry = {"type": "Polygon", "coordinates": [ring]}
                features.append({"type": "Feature", "properties": {}, "geometry": geometry})
    zones = terrio.Layer.from_geojson(
        {"type": "FeatureCollection", "features": features}, crs="EPSG:32631"
    )
    weight_wanted = 3 * 3 + 1
    wanted = 3 * 2 * weight_wanted
    chunks = {"time": 1, "y": 256, "x": 256}
    opened, take, tell = _stac._opened_ahead, _ahead._ReadAhead.take, _ahead._Sequence.next
    plan = _ahead._ReadAhead.plan
    fetched, read, ahead, guessed, planned = [], [], [], [], []

    def recorded(path, window, *args):
        fetched.append((path, window))
        return opened(path, window, *args)

    def taken(self, key):
        read.append(key[:2])  # before the wait
        found = take(self, key)
        ahead.append(found is not None)
        return found

    def told(self, *args):
        guessed.append(args)
        return tell(self, *args)

    def in_order(self, windows, owner=None):
        windows = list(windows)
        planned.extend(window[0][:2] for window in windows)
        plan(self, windows, owner=owner)

    monkeypatch.setattr(_ahead, "_begin_plans", lambda key: None)  # that of any computation
    monkeypatch.setattr(_stac, "_opened_ahead", recorded)
    monkeypatch.setattr(_ahead._ReadAhead, "take", taken)
    monkeypatch.setattr(_ahead._Sequence, "next", told)
    monkeypatch.setattr(_ahead._ReadAhead, "plan", in_order)

    def drain_read_ahead():
        # Reads the earlier computation started ahead may still be running on the pool's
        # threads, and would be recorded as fetched by the one measured.
        prev = _ahead._AHEAD
        pool = prev._pool
        if pool is not None:
            pool.shutdown(wait=True, cancel_futures=True)
            with prev._lock:
                prev._pool = None

    def settled():
        drain_read_ahead()
        terrio.clear_http_cache()
        monkeypatch.setattr(_ahead, "_AHEAD", _ahead._ReadAhead())
        for seen in (fetched, read, ahead, guessed, planned):
            seen.clear()

    def stats(weighted=False, numpy_weights=False, batch_bytes=None, scheduler="threads"):
        settled()
        ds = txr.open_stac(items, ["red", "nir"], chunks=chunks, masked=True)
        ndvi = (ds.nir - ds.red) / (ds.nir + ds.red)
        weights = None
        if weighted:
            w_ds = txr.open_stac([weight_item], ["red"], chunks=chunks, masked=True)
            weights = w_ds.red.isel(time=0, drop=True).astype("float32")
            weights = weights.compute() if numpy_weights else weights
        settled()
        with dask.config.set(scheduler=scheduler, num_workers=2):
            out = ndvi.terrio.zonal_stats(
                zones,
                stats=["mean", "count", *["weighted_mean"] * weighted],
                weights=weights,
                batch_bytes=batch_bytes,
            )
        if not guessed:  # a guess can be wrong
            assert not _ahead._AHEAD._files and _ahead._AHEAD._nbytes == 0
        assert not _ahead._AHEAD._planned and not _ahead._AHEAD._to_start
        return out.values

    try:
        with monkeypatch.context() as patch:
            patch.setattr(_ahead, "_plan_reads", lambda *args, **kwargs: [])
            alone = stats()
            assert guessed
        for options in (
            {},
            {"batch_bytes": 1 << 20},  # several computations
            {"batch_bytes": 1 << 30},
            {"scheduler": "sync"},
        ):
            np.testing.assert_array_equal(stats(**options), alone, err_msg=str(options))
            assert not guessed, options
            assert len(read) == len(set(read)) == wanted, options
            assert sorted(set(fetched)) == sorted(read) and len(fetched) == wanted
            assert sum(ahead) >= 0.5 * wanted, options  # a slow thread can be late
            at = {key: i for i, key in enumerate(planned)}
            # Reversed, it would be 10 at least. (One read can come late: its worker waits.)
            assert np.mean([abs(at[key] - i) for i, key in enumerate(read)]) <= 5, options
        with monkeypatch.context() as patch:
            patch.setattr(_ahead, "_plan_reads", lambda *args, **kwargs: [])
            weighted_alone = stats(True)
        for numpy_weights in (False, True):
            np.testing.assert_array_equal(stats(True, numpy_weights), weighted_alone)
            expected = wanted + (0 if numpy_weights else weight_wanted)
            assert not guessed and len(read) == len(set(read)) == expected
            assert sorted(set(fetched)) == sorted(read) and len(fetched) == expected
            if not numpy_weights:
                assert sum(path == weight_url for path, _ in planned) == weight_wanted
                assert sum(path == weight_url for path, _ in fetched) == weight_wanted

        # Zones that take longer to reduce than files are kept without a read: still read once.
        with monkeypatch.context() as patch:
            patch.setattr(_ahead, "_AHEAD_SECONDS", 0.05)
            slow = _zonal._parts
            patch.setattr(_zonal, "_parts", lambda *args: time.sleep(0.3) or slow(*args))
            np.testing.assert_array_equal(stats(batch_bytes=1 << 20), alone)
            assert len(fetched) == len(set(fetched)) == wanted and not guessed

        # A plan that cannot be made only costs its gain.
        def broken(arrays):
            raise AttributeError("another version of dask")

        with monkeypatch.context() as patch:
            patch.setattr(_ahead, "_scheduled_graph", broken)
            np.testing.assert_array_equal(stats(), alone)
            assert guessed and not planned

        # A computation that fails lets go of what was planned.
        def fails(block):
            raise ValueError("stopped")

        settled()
        red = txr.open_stac(items, ["red"], chunks=chunks).red
        bad = red.copy(data=red.data.map_blocks(fails, meta=red.data._meta))
        with pytest.raises(ValueError, match="stopped"):
            bad.terrio.zonal_stats(zones, stats=["mean"])
        assert planned and not _ahead._AHEAD._planned and not _ahead._AHEAD._to_start
        assert not _ahead._AHEAD._files and _ahead._AHEAD._nbytes == 0

        # With a limit on the threads, or read by another process: not planned.
        with monkeypatch.context() as patch:
            patch.setattr(_terrio, "max_threads", lambda: 2)
            np.testing.assert_array_equal(stats(), alone)
            assert not planned and guessed
        with terrio.thread_limit(2):
            np.testing.assert_array_equal(stats(), alone)
            assert not planned
        np.testing.assert_array_equal(stats(scheduler="processes"), alone)
        assert not planned
    finally:
        drain_read_ahead()
        server.close()
        terrio.clear_http_cache()


@pytest.mark.parametrize("scheduler", ["threads", "sync"])
def test_any_computation_has_the_windows_it_reads_fetched_in_order(
    tmp_path, monkeypatch, scheduler
):
    import dask

    rng = np.random.default_rng(1)
    transform = _transform(0, 0)
    profile = dict(
        driver="GTiff", width=512, height=512, count=1, dtype="uint16", crs="EPSG:32631",
        transform=transform, tiled=True, blockxsize=128, blockysize=128, nodata=0,
    )  # fmt: skip
    pixels = {}
    for name in ("red", "nir", "scl"):
        pixels[name] = rng.integers(1, 1000, (6, 512, 512)).astype("uint16")
        for day in range(6):
            with rio.open(tmp_path / f"{name}{day}.tif", "w", **profile) as dst:
                dst.write(pixels[name][day : day + 1])
    server = Server(tmp_path)
    items = []
    for day in range(6):
        url = f"{server.url}/{{}}{day}.tif".format
        item = _item(
            f"a{day}", f"2023-07-{day + 1:02}T00:00:00Z", lambda n, b, u=url: u(b), transform
        )
        item["assets"] = {n: {**item["assets"]["red"], "href": url(n)} for n in pixels}
        item["properties"]["proj:shape"] = [512, 512]
        item["bbox"] = None
        items.append(item)
    start, plan, tell = _ahead._ReadAhead.start, _ahead._ReadAhead.plan, _ahead._Sequence.next
    take = _ahead._ReadAhead.take
    fetched, planned, read, guessed = [], [], [], []

    def recorded(self, key, *args):  # started, as a read can come before its fetch runs
        new = key not in self._files
        started = start(self, key, *args)
        if new and started:
            fetched.append(key[:2])
        return started

    def in_order(self, windows, owner=None):
        windows = list(windows)
        planned.extend(window[0][:2] for window in windows)
        plan(self, windows, owner=owner)

    def taken(self, key):
        read.append(key[:2])
        return take(self, key)

    def told(self, *args):
        guessed.append(args)
        return tell(self, *args)

    monkeypatch.setattr(_ahead._ReadAhead, "start", recorded)
    monkeypatch.setattr(_ahead._ReadAhead, "plan", in_order)
    monkeypatch.setattr(_ahead._ReadAhead, "take", taken)
    monkeypatch.setattr(_ahead._Sequence, "next", told)
    monkeypatch.setattr(_ahead, "_AHEAD", _ahead._ReadAhead())

    def cube():
        terrio.clear_http_cache()
        for seen in (fetched, planned, read, guessed):
            seen.clear()
        chunks = {"time": 1, "y": 128, "x": 128}
        return txr.open_stac(items, list(pixels), chunks=chunks, masked=True)

    def nothing_left():
        ahead = _ahead._AHEAD
        assert not (ahead._planned or ahead._to_start or ahead._files or ahead._nbytes)
        assert not (_ahead._EXPECTED or _ahead._BEGUN)

    red, nir, scl = (pixels[name].astype("float32") for name in ("red", "nir", "scl"))
    masked = [np.where(scl > 300, band, np.nan) for band in (red, nir)]
    ndvi = (masked[1] - masked[0]) / (masked[1] + masked[0])
    clear = lambda ds: ds[["red", "nir"]].where(ds.scl > 300)  # noqa: E731
    calculations = {
        "as they are": (lambda ds: ds.red, red, 96),
        "a mean": (lambda ds: ds.red.mean("time"), red.mean(0), 96),
        "an index, its mask fused in both bands": (
            lambda ds: ((ds.nir - ds.red) / (ds.nir + ds.red)).where(ds.scl > 300).mean("time"),
            np.nanmean(ndvi, 0),
            288,
        ),
        "a median of bands that share a mask": (
            lambda ds: clear(ds).chunk(time=-1).median("time").nir,
            np.nanmedian(masked[1], 0),
            192,
        ),
        "a part": (lambda ds: ds.red[2:4, 100:200, 300:301], red[2:4, 100:200, 300:301], 4),
        "over y": (lambda ds: ds.nir.transpose("x", "y", "time").sum("y"), None, 96),
    }
    try:
        with dask.config.set(scheduler=scheduler, num_workers=2):
            for name, (calculation, expected, count) in calculations.items():
                if expected is None:
                    expected = nir.transpose(2, 1, 0).sum(1)
                ds = cube()
                np.testing.assert_allclose(
                    calculation(ds).values, expected, rtol=1e-5, atol=1e-6, err_msg=name
                )
                assert len(planned) == len(set(planned)) == len(read) == count, name
                assert sorted(planned) == sorted(read), name
                # Those whose turn came before there was room are read without it.
                assert len(fetched) == len(set(fetched)) >= count // 2, name
                assert set(fetched) <= set(planned), name
                assert not guessed, name
                at = {key: i for i, key in enumerate(planned)}
                far = np.mean([abs(at[key] - i) for i, key in enumerate(read)])
                # On one thread, but for the order of the blocks that one task reads.
                assert far <= (2 if scheduler == "sync" and "share" not in name else 8), name
                nothing_left()

            # Two computations at once: dask may tell of the first one only.
            ds = cube()
            with ThreadPoolExecutor(2) as pool:
                both = [pool.submit(lambda v=v: ds[v].values) for v in ("red", "nir")]
                for future, band in zip(both, (red, nir), strict=True):
                    np.testing.assert_array_equal(future.result(), band)
            assert not (_ahead._AHEAD._planned or _ahead._EXPECTED or _ahead._BEGUN)

            # A computation that fails lets go of what was planned.
            def fail(block, block_info=None):
                if block_info[0]["chunk-location"] == (3, 1, 1):
                    raise ValueError("stopped here")
                return block

            ds = cube()
            with pytest.raises(ValueError, match="stopped here"):
                ds.red.data.map_blocks(fail, meta=np.empty((0, 0, 0), "float32")).compute()
            assert planned and not _ahead._EXPECTED and not _ahead._BEGUN
            assert not _ahead._AHEAD._planned

            # Many files are fetched at once: not when the caller limits the threads.
            ds = cube()
            with terrio.thread_limit(2):
                np.testing.assert_array_equal(ds.red.values, red)
            assert not planned and guessed

            # A state of dask that is not as expected only costs the gain.
            ds = cube()
            with monkeypatch.context() as patch:
                patch.setattr(_ahead, "_blocks_in", lambda task: 1 / 0)
                np.testing.assert_array_equal(ds.red.values, red)
            assert not planned and guessed

        # Where other processes read, this one fetches nothing.
        ds = cube()
        np.testing.assert_array_equal(ds.red[:1].compute(scheduler="processes"), red[:1])
        assert not planned and not fetched and not _ahead._EXPECTED
    finally:
        server.close()
        terrio.clear_http_cache()


def test_a_plan_under_way_is_waited_for_and_not_kept_in_a_forked_child(monkeypatch):
    """A read that comes while another thread starts the plan is one of the plan too."""
    for name in ("_EXPECTED", "_BEGUN", "_PLANS_LOCK", "_AHEAD"):
        monkeypatch.setattr(_ahead, name, getattr(_ahead, name))
    for name in ("_BLOCK_READS", "_EXTRA"):
        monkeypatch.setattr(_stac, name, getattr(_stac, name))
    planning, go_on = threading.Event(), threading.Event()

    class Slow(_ahead._ReadAhead):
        def plan(self, windows, owner=None):
            planning.set()
            assert go_on.wait(20)
            super().plan(windows, owner=owner)

    _ahead._AHEAD = Slow()
    _ahead._EXPECTED = {1: {name: (name, 1, lambda: None) for name in "ab"}}
    _ahead._BEGUN = {}
    seen = []

    def second():
        _ahead._begin_plans("b")
        seen.append(_ahead._AHEAD.is_planned("b"))

    threads = [threading.Thread(target=_ahead._begin_plans, args="a")]
    threads[0].start()
    assert planning.wait(20)
    threads.append(threading.Thread(target=second))
    threads[1].start()
    threads[1].join(0.2)
    assert not seen
    go_on.set()
    for thread in threads:
        thread.join(20)
    assert seen == [True] and not _ahead._EXPECTED and list(_ahead._BEGUN) == [1]

    # A fork can come while a thread holds the lock.
    _ahead._EXPECTED[2] = {}
    with _ahead._PLANS_LOCK:
        _ahead._renew_plans()
        _stac._renew_block_reads()
        assert not _ahead._PLANS_LOCK.locked() and not (_ahead._EXPECTED or _ahead._BEGUN)


def test_a_plan_fetches_in_order_as_room_comes_and_can_be_forgotten(monkeypatch):
    monkeypatch.setattr(_ahead, "_PLANNED_WINDOWS", 2)
    ahead = _ahead._ReadAhead()
    started = []

    def fetched(name):
        with ahead._lock:
            future = ahead._files[name][0]
        future.result(20)
        return ahead.take(name)

    def windows(names):
        return [(n, 1, lambda n=n: started.append(n) or n) for n in names]

    ahead.plan([("large", _ahead._AHEAD_BYTES + 1, lambda: "never"), *windows("abcde")])
    assert list(ahead._files) == ["a", "b"] and not ahead.is_planned("large")
    assert ahead.is_planned("a") and ahead.is_planned("e")
    assert fetched("a") == "a" and not ahead.is_planned("a")
    assert list(ahead._files) == ["b", "c"]
    assert ahead.take("d") is None  # read before its turn: not fetched any more
    assert fetched("b") == "b" and fetched("c") == "c"
    assert list(ahead._files) == ["e"] and "d" not in started
    ahead.plan(windows("fgh"))
    ahead._files["e"][0].result(20)
    ahead._files["f"][0].result(20)
    ahead.forget(["e", "f", "g"])
    assert list(ahead._files) == ["h"] and ahead._nbytes == 1  # started in the place they left
    assert ahead._planned == {"h"}

    # A guess, however late, does not take the place of a planned window.
    monkeypatch.setattr(_ahead, "_AHEAD_WINDOWS", 1)
    ahead._reads += 1000
    assert not ahead.start("guess", 1, lambda: "guess", 1)
    assert fetched("h") == "h" and ahead.start("guess", 1, lambda: "guess", 1)
    assert fetched("guess") == "guess"

    # Plan-scoped ownership: one plan exiting does not drop a window still owned by another.
    owner_a, owner_b = object(), object()
    ahead.plan(windows(["shared", "only_a"]), owner=owner_a)
    ahead.plan(windows(["shared"]), owner=owner_b)
    ahead._files["shared"][0].result(20)
    ahead._files["only_a"][0].result(20)
    ahead.forget(["shared", "only_a"], owner=owner_a)
    assert list(ahead._files) == ["shared"] and ahead.is_planned("shared")
    assert fetched("shared") == "shared"
    # Re-planned by owner_b after owner_a consumed it: owner_a's cleanup leaves owner_b intact.
    ahead.plan(windows(["reused"]), owner=owner_a)
    assert fetched("reused") == "reused"
    ahead.plan(windows(["reused"]), owner=owner_b)
    ahead._files["reused"][0].result(20)
    ahead.forget(["reused"], owner=owner_a)
    assert list(ahead._files) == ["reused"] and ahead.is_planned("reused")
    ahead.forget(["reused"], owner=owner_b)
    assert not ahead._files and not ahead._planned

    # A running fetch that cannot be cancelled keeps its budget until completion.
    monkeypatch.setattr(_ahead, "_PLANNED_WINDOWS", 1)
    busy_started = threading.Event()
    busy_release = threading.Event()
    next_started = threading.Event()

    def slow_fetch():
        busy_started.set()
        busy_release.wait(10)
        return "busy"

    def next_fetch():
        next_started.set()
        return "next"

    owner_x, owner_y = object(), object()
    ahead.plan([("busy", 1, slow_fetch)], owner=owner_x)
    assert busy_started.wait(10)
    ahead.plan([("next", 1, next_fetch)], owner=owner_y)
    assert list(ahead._files) == ["busy"] and list(ahead._to_start) == ["next"]
    ahead.forget(["busy"], owner=owner_x)
    assert not ahead._files and ahead._nbytes == 0
    assert ahead._draining == 1 and ahead._draining_bytes == 1
    assert not next_started.is_set() and list(ahead._to_start) == ["next"]
    busy_release.set()
    assert next_started.wait(10)
    assert fetched("next") == "next"
    assert ahead._draining == 0 and ahead._draining_bytes == 0


def test_plan_reads_orders_dependencies_above_window_limit(tmp_path, monkeypatch):
    """A single output over >128 source windows still plans them in dask's execution order."""
    from datetime import datetime, timedelta, timezone

    import dask

    transform = _transform(0, 0)
    profile = dict(
        driver="GTiff", width=32, height=32, count=1, dtype="uint16", crs="EPSG:32631",
        transform=transform, tiled=True, blockxsize=16, blockysize=16, nodata=0,
    )  # fmt: skip
    with rio.open(tmp_path / "red.tif", "w", **profile) as dst:
        dst.write(np.full((1, 32, 32), 100, dtype="uint16"))
    server = Server(tmp_path)
    n_days = _ahead._PLANNED_WINDOWS + 32
    t0 = datetime(2023, 1, 1, tzinfo=timezone.utc)
    items = []
    for day in range(n_days):
        when = (t0 + timedelta(days=day)).strftime("%Y-%m-%dT%H:%M:%SZ")
        url = f"{server.url}/red.tif?t={day}"
        item = _item(f"d{day}", when, lambda n, b, url=url: url, transform)
        item["properties"]["proj:shape"] = [32, 32]
        item["bbox"] = None
        items.append(item)
    x, y, size = transform.c, transform.f, transform.a
    ring = [
        [x, y - 32 * size],
        [x + 32 * size, y - 32 * size],
        [x + 32 * size, y],
        [x, y],
        [x, y - 32 * size],
    ]
    zones = terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {},
                    "geometry": {"type": "Polygon", "coordinates": [ring]},
                }
            ],
        },
        crs="EPSG:32631",
    )
    take, tell, plan = _ahead._ReadAhead.take, _ahead._Sequence.next, _ahead._ReadAhead.plan
    read, guessed, planned = [], [], []

    def taken(self, key):
        read.append(key[:2])
        return take(self, key)

    def told(self, *args):
        guessed.append(args)
        return tell(self, *args)

    def in_order(self, windows, owner=None):
        windows = list(windows)
        planned.extend(window[0][:2] for window in windows)
        plan(self, windows, owner=owner)

    monkeypatch.setattr(_ahead, "_begin_plans", lambda key: None)  # that of any computation
    monkeypatch.setattr(_ahead._ReadAhead, "take", taken)
    monkeypatch.setattr(_ahead._Sequence, "next", told)
    monkeypatch.setattr(_ahead._ReadAhead, "plan", in_order)
    monkeypatch.setattr(_ahead, "_AHEAD", _ahead._ReadAhead())
    try:
        terrio.clear_http_cache()
        ds = txr.open_stac(items, ["red"], chunks={"time": 1, "y": 32, "x": 32}, masked=True)
        with dask.config.set(scheduler="sync"):
            out = (
                ds.red.mean("time").expand_dims(band=[0]).terrio.zonal_stats(zones, stats=["mean"])
            )
        np.testing.assert_allclose(out.values, [[[100.0]]])
        assert not guessed
        assert len(planned) == len(read) == n_days
        assert planned[: _ahead._PLANNED_WINDOWS] == read[: _ahead._PLANNED_WINDOWS]
        assert not _ahead._AHEAD._planned and not _ahead._AHEAD._to_start
        assert not _ahead._AHEAD._files and _ahead._AHEAD._nbytes == 0
    finally:
        server.close()
        terrio.clear_http_cache()


def test_a_file_read_whole_when_opened_is_fetched_once(tmp_path):
    """ASCII grids, after a GeoTIFF that gives the CRS: the blocks of a file share it."""
    import dask

    pixels = np.random.default_rng(2).integers(1, 9000, (1, 32, 128)).astype("int32")
    transform = _transform(0, 0)
    server = Server(tmp_path)
    items = []
    for day in range(1, 9):
        name, ext = f"d{day}", "tif" if day == 1 else "asc"
        profile = dict(
            driver="GTiff" if day == 1 else "AAIGrid", width=128, height=32, count=1, dtype="int32",
            crs="EPSG:32631", transform=transform,
        )  # fmt: skip
        with rio.open(tmp_path / f"{name}.{ext}", "w", **profile) as dst:
            dst.write(pixels + day)
        href = f"{server.url}/{name}.{ext}"
        item = _item(name, f"2023-07-0{day}T00:00:00Z", lambda n, b, href=href: href, transform)
        item["properties"]["proj:shape"] = [32, 128]
        item["bbox"] = None
        items.append(item)

    def requests(limit):
        terrio.clear_http_cache()
        ds = txr.open_stac(items, ["red"], chunks={"time": 1, "y": 32, "x": 16})
        server.log.clear()
        with dask.config.set(scheduler="sync"), terrio.thread_limit(limit):
            for day in range(8):
                np.testing.assert_array_equal(ds.red[day].values, pixels[0] + day + 1)
        return len(server.log)

    try:
        assert requests(8) == requests(1)
    finally:
        server.close()
        terrio.clear_http_cache()


def test_a_file_fetched_ahead_is_not_read_with_other_credentials():
    """Another `Env` in effect, such as another user's, opens the file itself."""
    from terrio.rio.env import Env

    ahead = _ahead._ReadAhead()
    window = (0, 0, 64, 64)

    def key():
        return _stac._ahead_key("https://host/a.tif", window)

    with Env(AWS_ACCESS_KEY_ID="one", AWS_SECRET_ACCESS_KEY="first"):
        assert ahead.start(key(), 1, lambda: "the first user's")
    assert ahead.take(key()) is None
    with Env(AWS_ACCESS_KEY_ID="two", AWS_SECRET_ACCESS_KEY="second"):
        assert ahead.take(key()) is None
    with Env(AWS_ACCESS_KEY_ID="one", AWS_SECRET_ACCESS_KEY="first"):
        deadline = time.monotonic() + 20
        while not all(f.done() for f, _, _ in ahead._files.values()):
            assert time.monotonic() < deadline
        assert ahead.take(key()) == "the first user's"


def test_nothing_is_fetched_ahead_without_a_thread_or_the_room(monkeypatch):
    ahead = _ahead._ReadAhead()
    started = threading.Event()
    assert ahead.start("kept", 1, started.set) and started.wait(20)
    assert not ahead.start("large", _ahead._AHEAD_BYTES + 1, lambda: "file")
    assert list(ahead._files) == ["kept"]  # a window past the whole room takes no other's place

    def no_thread(*args, **kwargs):
        raise RuntimeError("can't start new thread")

    monkeypatch.setattr(_ahead.ThreadPoolExecutor, "submit", no_thread)
    assert not ahead.start("b", 1, lambda: "file") and list(ahead._files) == ["kept"]
    monkeypatch.undo()
    monkeypatch.setattr(_ahead.threading.Timer, "start", no_thread)
    assert _ahead._ReadAhead().start("c", 1, lambda: "file")


def test_tiles_shared_by_neighbouring_chunks_are_downloaded_once(tmp_path, monkeypatch):
    import dask

    for var in ("TERRIO_HTTP_CACHE_SIZE", "CPL_VSIL_CURL_CACHE_SIZE"):
        monkeypatch.delenv(var, raising=False)
    width, height = 12_288, 1536  # a row of tiles is 12 MiB: two do not fit in 16 MiB
    transform = (10.0, 0.0, 500_000.0, 0.0, -10.0, 4_600_000.0)
    pixels = np.random.default_rng(0).integers(1, 60_000, (1, height, width), dtype=np.uint16)
    with rio.open(
        tmp_path / "wide.tif", "w", driver="GTiff", width=width, height=height, count=1,
        dtype="uint16", crs="EPSG:32631", transform=rio.Affine(*transform), tiled=True,
        blockxsize=512, blockysize=512,
    ) as dst:  # fmt: skip
        dst.write(pixels)
    server = Server(tmp_path)
    terrio.clear_http_cache()
    try:
        item = _item("wide", "2023-07-05T00:00:00Z", lambda n, b: f"{server.url}/{n}.tif",
                     transform, size=height)  # fmt: skip
        item["properties"]["proj:shape"] = [height, width]
        ds = txr.open_stac([item], ["red"], chunks={"time": 1, "y": 768, "x": 1024})
        with dask.config.set(scheduler="sync"):
            np.testing.assert_array_equal(ds.red.values, pixels)
    finally:
        server.close()
        terrio.clear_http_cache()
    assert server.bytes_sent() < 1.1 * pixels.nbytes


def test_reads_request_each_run_of_tiles_serially_unless_the_caller_chose(monkeypatch):
    from terrio.rio.env import getenv

    for var in ("TERRIO_HTTP_MULTIRANGE", "GDAL_HTTP_MULTIRANGE"):
        monkeypatch.delenv(var, raising=False)
    with _stac._read_options():
        options = getenv()
    assert options["TERRIO_HTTP_MULTIRANGE"] == "SERIAL"
    assert "TERRIO_HTTP_CACHE_SIZE" not in options
    from terrio.rio.env import Env

    with Env(TERRIO_HTTP_MULTIRANGE="PARALLEL"), Env(AWS_NO_SIGN_REQUEST="YES"):
        with _stac._read_options():
            options = getenv()
    assert "TERRIO_HTTP_MULTIRANGE" not in options  # the caller's stays in force in its thread


def test_an_empty_asset_list_is_an_error(items):
    with pytest.raises(ValueError, match="assets is empty"):
        txr.open_stac(items, [])


def test_a_malformed_bbox_keeps_the_item(items):
    items[0]["bbox"] = [0.0, 0.0, 1.0, 1.0, 5.0]
    bounds = (3.005, 41.535, 3.015, 41.545)
    assert "a" in txr.open_stac(items, ["red"], geometry=bounds).id.values


def test_a_raster_bands_nodata_the_data_type_cannot_hold_is_the_files_instead(items):
    plain = txr.open_stac(items, ["red"], masked=True).red
    _bands(items, "red", nodata=-9999)  # no uint16 value: -9999 would wrap to 55537
    ds = txr.open_stac(items, ["red"], masked=True).red
    xr.testing.assert_identical(ds, plain)
    assert txr.open_stac(items, ["red"]).red.attrs["_FillValue"] == 0


def test_rasters_opened_for_their_grids_are_not_kept_until_read(items, cog_dir):
    bare = _item(
        "a",
        "2023-07-05T10:30:00Z",
        lambda n, b: str(cog_dir / f"{n}_{b}.tif"),
        _transform(0, 0),
        proj=False,
    )
    entry = _stac._entry(bare, "red", bare["assets"]["red"])
    _stac._open_all([entry])
    assert entry.shape == (SIZE, SIZE)
    assert not entry.source.pool._free and entry.source.pool._open_count == 0


def test_the_first_items_raster_bands_nodata_is_the_fill_value(items):
    _bands(items, "red", nodata=4000)
    ds = txr.open_stac(items, ["red"])
    assert ds.red.attrs["_FillValue"] == 4000
    assert txr.open_stac(items, ["red"], masked=True).red.encoding["_FillValue"] == 4000


def test_an_item_dropped_by_the_geometry_needs_no_asset(items):
    bounds = (3.005, 41.535, 3.015, 41.545)
    far = dict(items[0], id="far", bbox=[100.0, 10.0, 100.1, 10.1], assets={})
    ds = txr.open_stac([*items, far], ["red"], geometry=bounds)
    assert "far" not in ds.id.values


def test_cubes_that_differ_only_by_their_fill_value_have_their_own_graph(items):
    import dask

    zero = txr.open_stac(items, ["red"]).red
    _bands(items, "red", nodata=7)
    seven = txr.open_stac(items, ["red"]).red
    a, b = dask.compute(zero.data, seven.data)  # one graph: the keys must differ
    assert (a != b).any()
    assert set(np.unique(b[a != b])) == {7}  # pixels no item covers take each cube's fill


def test_masked_chunks_are_sized_for_the_masked_data_type(items, tmp_path):
    import dask

    with dask.config.set({"array.chunk-size": "64KiB"}):
        raw = txr.open_stac(items, ["red"]).red
        masked = txr.open_stac(items, ["red"], masked=True).red
    assert masked.dtype == np.float32
    assert max(masked.chunks[1]) * max(masked.chunks[2]) < max(raw.chunks[1]) * max(raw.chunks[2])


def test_a_later_item_with_several_bands_is_an_error_when_read(items, tmp_path):
    rgb = tmp_path / "rgb.tif"
    profile = dict(
        driver="GTiff",
        width=SIZE,
        height=SIZE,
        count=3,
        dtype="uint16",
        crs="EPSG:32631",
        transform=_transform(0, 0),
        nodata=0,
    )
    with rio.open(rgb, "w", **profile) as dst:
        dst.write(np.ones((3, SIZE, SIZE), "uint16"))
    late = _item("z", "2023-07-09T10:00:00Z", lambda n, b: str(rgb), _transform(0, 0))
    ds = txr.open_stac([*items, late], ["red"])
    with pytest.raises(ValueError, match="3 bands"):
        ds.red.isel(time=-1).load()


def test_a_file_nodata_the_data_type_cannot_hold_is_no_fill_value(items, tmp_path):
    odd = tmp_path / "odd.tif"
    _write(odd, 3, _transform(0, 0), nodata=0)
    with rio.open(odd, "r+") as dst:
        dst.nodata = 0.5
    first = _item("y", "2023-07-01T10:00:00Z", lambda n, b: str(odd), _transform(0, 0))
    ds = txr.open_stac([first, *items], ["red"], masked=True)
    assert "_FillValue" not in ds.red.encoding


def test_an_asset_without_href_is_an_error_naming_the_item(items):
    del items[1]["assets"]["red"]["href"]
    with pytest.raises(ValueError, match="item 'b', asset 'red' has no href"):
        txr.open_stac(items, ["red"])


def test_file_urls_of_items_with_proj_metadata_are_read(items, cog_dir):
    plain = txr.open_stac(items, ["red"]).red.values
    for item in items:
        item["assets"]["red"]["href"] = "file://" + item["assets"]["red"]["href"]
    np.testing.assert_array_equal(txr.open_stac(items, ["red"]).red.values, plain)


def test_a_resolution_given_as_an_array_is_accepted(items):
    assert txr.open_stac(items, ["red"], resolution=np.array(10.0)).sizes["x"] == 350
    with pytest.raises(ValueError, match="not a positive pixel size"):
        txr.open_stac(items, ["red"], resolution="ten")


def test_a_callers_env_reaches_the_threads_opening_items_without_proj(cog_dir, monkeypatch):
    from terrio.rio.env import Env

    seen = []
    original = _stac._open_source

    def recording(path, *args):
        seen.append(dict(_stac._env_stack()[0].options) if _stac._env_stack() else {})
        return original(path, *args)

    monkeypatch.setattr(_stac, "_open_source", recording)
    bare = [
        _item(n, w, lambda n_, b: str(cog_dir / f"{n_}_{b}.tif"), _transform(c, r), proj=False)
        for n, w, c, r in ITEMS
    ]
    with Env(AWS_NO_SIGN_REQUEST="YES"):
        txr.open_stac(bare, ["red"])
    assert seen and all(s.get("AWS_NO_SIGN_REQUEST") == "YES" for s in seen)


def test_an_assets_own_crs_overrides_the_items(items):
    item = dict(items[0], properties=dict(items[0]["properties"], **{"proj:code": "EPSG:32632"}))
    asset = dict(item["assets"]["red"], **{"proj:epsg": 32631})
    assert _stac._entry(item, "red", asset).crs == "EPSG:32631"


def _written_and_read_back(ds, path):
    """Writes a cube to NetCDF and checks the pixels read back, or skips the test without a writer.

    Args:
        ds: The cube, with a `red` variable.
        path: The file to write.
    """
    if not HAS_NETCDF_WRITER:
        # The checks before the write have run: the test is skipped from here.
        pytest.skip("writing NetCDF needs netCDF4, h5netcdf or scipy")
    ds.to_netcdf(path)
    with xr.open_dataset(path) as back:
        np.testing.assert_array_equal(back.red.values, ds.red.values)


def test_a_masked_cube_without_nodata_keeps_its_nans_when_written(items, tmp_path):
    for name, _, col, row in ITEMS:
        path = tmp_path / f"{name}_red.tif"
        _write(path, 1, _transform(col, row))
        with rio.open(path, "r+") as dst:
            dst.nodata = None
    bare = [
        _item(n, w, lambda n_, b: str(tmp_path / f"{n_}_{b}.tif"), _transform(c, r))
        for n, w, c, r in ITEMS
    ]
    ds = txr.open_stac(bare, ["red"], masked=True)
    assert "dtype" not in ds.red.encoding and "_FillValue" not in ds.red.encoding
    out = tmp_path / "out.nc"
    _written_and_read_back(ds.drop_vars("spatial_ref"), out)


def test_datetimes_keep_nine_fraction_digits_with_any_offset():
    def at(text):
        return _stac._datetime({"id": "a", "properties": {"datetime": text}})

    assert at("2023-07-03T12:30:00.5+02:00") == np.datetime64("2023-07-03T10:30:00.5", "ns")
    nine = np.datetime64("2023-07-03T10:30:00.123456789", "ns")
    assert at("2023-07-03T12:30:00.123456789+02:00") == nine == at("2023-07-03T10:30:00.123456789Z")
    with pytest.raises(ValueError, match="item 'a' has an invalid datetime"):
        at("July 3rd")
    with pytest.raises(ValueError, match="out of range"):
        at("1600-01-01T00:00:00Z")
    with pytest.raises(ValueError, match="out of range"):
        at("0001-01-01T00:00:00+01:00")


def test_an_asset_with_a_null_crs_does_not_inherit_its_items(items):
    item = dict(items[0], properties=dict(items[0]["properties"], **{"proj:code": "EPSG:32631"}))
    asset = {k: v for k, v in item["assets"]["red"].items() if not k.startswith("proj:")}
    asset["proj:code"] = None
    assert _stac._entry(item, "red", asset).crs is None


def test_items_with_different_nodata_or_scales_are_written_as_floats(items, tmp_path):
    _bands(items, "red", nodata=0, scale=0.25)
    items[1]["assets"]["red"]["raster:bands"] = [{"nodata": 7, "scale": 0.25}]
    # Written last: without a NetCDF writer, the first write skips the rest of the test.
    written = []
    for kwargs in ({"masked": True}, {"mask_and_scale": True}):
        ds = txr.open_stac(items, ["red"], **kwargs)
        assert not {"dtype", "_FillValue", "scale_factor"} & set(ds.red.encoding)
        written.append((ds, tmp_path / f"{len(kwargs)}{sorted(kwargs)[0]}.nc"))
    # A scale alone that differs: the masked cube is packed, the scaled one is not.
    _bands(items, "red", nodata=0, scale=0.25)
    items[2]["assets"]["red"]["raster:bands"] = [{"nodata": 0, "scale": 0.5}]
    assert txr.open_stac(items, ["red"], masked=True).red.encoding["_FillValue"] == 0
    ds = txr.open_stac(items, ["red"], mask_and_scale=True)
    assert not {"dtype", "_FillValue", "scale_factor"} & set(ds.red.encoding)
    written.append((ds, tmp_path / "scale.nc"))
    for ds, out in written:
        _written_and_read_back(ds.drop_vars("spatial_ref"), out)


def test_an_asset_with_its_own_crs_takes_none_of_its_items_grid(items):
    props = dict(items[0]["properties"], **{"proj:transform": [10, 0, 0, 0, -10, 0]})
    props["proj:shape"] = [5, 5]
    item = dict(items[0], properties=props)
    bare = {k: v for k, v in item["assets"]["red"].items() if not k.startswith("proj:")}
    own = _stac._entry(item, "red", dict(bare, **{"proj:code": "EPSG:32631"}))
    assert own.crs is not None and own.transform is None and own.shape is None
    inherited = _stac._entry(item, "red", bare)
    assert inherited.transform is not None and inherited.shape == (5, 5)


def test_every_form_of_an_area_gives_the_same_cube(items):
    from terrio.rio import warp

    shapely = pytest.importorskip("shapely")
    west, south, east, north = bounds = warp.transform_bounds(
        "EPSG:32631", "EPSG:4326", X0 + 500, Y0 - 1500, X0 + 1500, Y0 - 500
    )
    middle = (west + east) / 2
    box = shapely.box(*bounds)
    halves = [shapely.box(west, south, middle, north), shapely.box(middle, south, east, north)]
    feature = {"type": "Feature", "properties": {}, "geometry": box.__geo_interface__}
    expected = txr.open_stac(items, ["red"], geometry=bounds)
    assert 0 < expected.sizes["x"] and 0 < expected.sizes["y"]
    for geometry in (
        box,
        [box],
        halves,
        tuple(halves),
        [halves[0], halves[1].__geo_interface__],
        box.__geo_interface__,
        [box.__geo_interface__],
        feature,
        {"type": "FeatureCollection", "features": [feature]},
        box.wkt,
    ):
        xr.testing.assert_identical(txr.open_stac(items, ["red"], geometry=geometry), expected)


def test_errors_of_reads_do_not_show_the_signature_of_an_url(tmp_path):
    _write(tmp_path / "a.tif", 1, _transform(0, 0))
    _write(tmp_path / "type.tif", 1, _transform(0, 0), dtype="int16")
    with rio.open(tmp_path / "a.tif") as src:
        profile, pixels = dict(src.profile, count=2), src.read()
    with rio.open(tmp_path / "bands.tif", "w", **profile) as dst:
        dst.write(np.concatenate([pixels, pixels]))
    server = Server(tmp_path)

    def item(name, day):
        return _item(name, f"2023-07-0{day}T00:00:00Z",
                     lambda n, b: f"{server.url}/{n}.tif?X-Amz-Signature=SECRET&sig=SECRET",
                     _transform(0, 0))  # fmt: skip

    try:
        for name, message in (
            ("type", "data type int16"),
            ("bands", "2 bands"),
            ("gone", "gone.tif"),
        ):
            cube = txr.open_stac([item("a", 1), item(name, 2)], ["red"])
            with pytest.raises(Exception, match=message) as caught:
                cube.red.values  # noqa: B018
            assert f"{name}.tif" in str(caught.value) and "SECRET" not in str(caught.value)
    finally:
        server.close()


# A tile of the next UTM zone over the lattice's items: in EPSG:32632, whose grid
# is turned by about 4 degrees.


@pytest.fixture(scope="module")
def next_zone(tmp_path_factory):
    """An item in EPSG:32632 that covers part of the three others."""
    from terrio.rio.warp import transform

    d = tmp_path_factory.mktemp("zone")
    (x,), (y,) = transform("EPSG:32631", "EPSG:32632", [X0 + 600.0], [Y0 - 300.0])
    grid = Affine(10.0, 0.0, round(x, -1), 0.0, -10.0, round(y, -1))
    for j, band in enumerate(("red", "nir")):
        _write(d / f"z_{band}.tif", 50 + j, grid, crs="EPSG:32632")
    return lambda when, **kw: _item(
        "z", when, lambda n, b: str(d / f"{n}_{b}.tif"), grid, crs="EPSG:32632", **kw
    )


def _reprojected(ds, path, resampling="nearest"):
    """A whole file reprojected at once onto the cube's grid, and its nodata or outside pixels."""
    from terrio.rio.warp import Resampling, reproject

    with rio.open(path) as src:
        out = np.zeros((ds.sizes["y"], ds.sizes["x"]), src.dtypes[0])
        reproject(
            src.read(1),
            out,
            src_transform=src.transform,
            src_crs=src.crs,
            src_nodata=0,
            dst_transform=ds.terrio.transform(),
            dst_crs=ds.terrio.crs,
            dst_nodata=0,
            resampling=Resampling[resampling],
        )
    return out


@pytest.mark.parametrize("overviews", [True, False])
@pytest.mark.parametrize("resolution", [None, 45, 200])
@pytest.mark.parametrize("resampling", ["nearest", "bilinear", "average"])
def test_reprojected_and_coarser_items_are_fetched_ahead(
    tmp_path, monkeypatch, overviews, resolution, resampling
):
    """The pixels of local files, each window fetched once and before its read."""
    from terrio.rio.warp import transform

    (x,), (y,) = transform("EPSG:32631", "EPSG:32632", [X0 + 600.0], [Y0 - 300.0])
    grids = {"a": ("EPSG:32631", _transform(0, 0))}
    grids["y"] = grids["z"] = (
        "EPSG:32632",
        Affine(10.0, 0.0, round(x, -1), 0.0, -10.0, round(y, -1)),
    )
    for k, (name, (crs, grid)) in enumerate(grids.items()):
        _write(tmp_path / f"{name}_red.tif", k, grid, crs=crs, size=700)
        if overviews:
            with rio.open(tmp_path / f"{name}_red.tif", "r+") as dst:
                dst.build_overviews([2, 4, 8], rio.enums.Resampling.average)
    server = Server(tmp_path)

    def cube(root):
        items = [
            _item(name, f"2023-07-0{day}T00:00:00Z", lambda n, b: f"{root}/{n}_{b}.tif", grid,
                  crs=crs, size=700)
            for day, name in enumerate("azy", 1) for crs, grid in [grids[name]]
        ]  # fmt: skip
        for item in items:
            item["bbox"] = None
        options = {} if resolution is None else {"resolution": resolution}
        chunks = {"time": 1, "y": 128, "x": 128}
        return txr.open_stac(
            items, ["red"], geometry=(X0, Y0 - 9000, X0 + 9000, Y0), crs="EPSG:32631",
            dst_crs="EPSG:32631", chunks=chunks, resampling=resampling, masked=True, **options,
        ).red  # fmt: skip

    plan, take = _ahead._ReadAhead.plan, _ahead._ReadAhead.take
    start = _ahead._ReadAhead.start
    planned, read, fetched, on = [], [], [], [True]

    def planned_too(self, windows, owner=None):
        windows = list(windows) if on[0] else []
        planned.extend(window[0] for window in windows)
        plan(self, windows, owner=owner)

    def taken(self, key):
        read.append(key)
        return take(self, key)

    def recorded(self, key, *args):  # started, as a read can come before its fetch runs
        new = key not in self._files
        started = on[0] and start(self, key, *args)
        if new and started:
            fetched.append(key)
        return started

    monkeypatch.setattr(_ahead._ReadAhead, "plan", planned_too)
    monkeypatch.setattr(_ahead._ReadAhead, "take", taken)
    monkeypatch.setattr(_ahead._ReadAhead, "start", recorded)
    monkeypatch.setattr(_ahead, "_AHEAD", _ahead._ReadAhead())
    try:
        expected = cube(tmp_path).values
        assert np.isfinite(expected).any(axis=(1, 2)).all()
        for seen in (planned, read, fetched):
            seen.clear()
        requests = []
        for ahead in (False, True):
            on[0] = ahead
            terrio.clear_http_cache()
            remote = cube(server.url)
            server.log.clear()
            np.testing.assert_array_equal(remote.values, expected)
            requests.append(len(server.log))
            if not ahead:
                read.clear()
        assert planned and set(planned) == set(read)
        assert len(fetched) == len(set(fetched)) >= len(planned) // 2
        # The window fetched is the one read: opening each file is all that is added.
        assert requests[1] <= requests[0] + 2 * len(planned)
        ahead = _ahead._AHEAD
        assert not (ahead._planned or ahead._to_start or ahead._files or ahead._nbytes)
    finally:
        server.close()
        terrio.clear_http_cache()


@pytest.mark.parametrize("scheduler", ["threads", "sync"])
@pytest.mark.parametrize("dtype", ["uint16", "float32"])
@pytest.mark.parametrize("resolution", [None, 40])
def test_the_items_a_merged_day_is_sure_to_read_are_fetched_ahead(
    tmp_path, monkeypatch, scheduler, dtype, resolution
):
    """The pixels of local files, and no window that is not read."""
    import shutil

    import dask

    from terrio.rio.warp import transform

    (x,), (y,) = transform("EPSG:32631", "EPSG:32632", [X0 + 2000.0], [Y0 - 300.0])
    zone = Affine(10.0, 0.0, round(x, -1), 0.0, -10.0, round(y, -1))
    # Side by side with a gap, one over both with a hole in it, and one of the next zone.
    grids = {
        "left": ("EPSG:32631", _transform(0, 0)),
        "right": ("EPSG:32631", _transform(350, 40)),
        "over": ("EPSG:32631", _transform(150, 100)),
        "zone": ("EPSG:32632", zone),
    }
    for k, (name, (crs, grid)) in enumerate(grids.items()):
        _write(tmp_path / f"{name}_red.tif", k, grid, crs=crs, dtype=dtype)
        with rio.open(tmp_path / f"{name}_red.tif", "r+") as dst:
            hole = np.zeros((1, 90, 90), dtype)
            dst.write(hole, window=rio.windows.Window(100, 60, 90, 90))
    days = (["left", "right"], ["over", "left", "right"], ["zone", "over"], ["zone"], ["left"])
    for day, names in enumerate(days, 1):  # its own files, so that a window is of one day
        for name in names:
            shutil.copy(tmp_path / f"{name}_red.tif", tmp_path / f"{name}{day}_red.tif")
    server = Server(tmp_path)

    def cube(root):
        items = [
            _item(f"{name}{day}", f"2023-07-0{day}T0{hour}:00:00Z",
                  lambda n, b: f"{root}/{n}_{b}.tif", grid, crs=crs)
            for day, names in enumerate(days, 1) for hour, name in enumerate(names)
            for crs, grid in [grids[name]]
        ]  # fmt: skip
        for item in items:
            item["bbox"] = None
        options = {} if resolution is None else {"resolution": resolution}
        return txr.open_stac(
            items, ["red"], geometry=(X0, Y0 - 5000, X0 + 7000, Y0), crs="EPSG:32631",
            dst_crs="EPSG:32631", chunks={"time": 1, "y": 64, "x": 64}, masked=True,
            merge_days=True, **options,
        ).red  # fmt: skip

    plan, take, start = (getattr(_ahead._ReadAhead, n) for n in ("plan", "take", "start"))
    planned, read, fetched = [], [], []

    def in_order(self, windows, owner=None):
        windows = list(windows)
        planned.extend(window[0] for window in windows)
        plan(self, windows, owner=owner)

    def taken(self, key):
        read.append(key)
        return take(self, key)

    def recorded(self, key, *args):  # started, as a read can come before its fetch runs
        new = key not in self._files
        started = start(self, key, *args)
        if new and started:
            fetched.append(key)
        return started

    monkeypatch.setattr(_ahead._ReadAhead, "plan", in_order)
    monkeypatch.setattr(_ahead._ReadAhead, "take", taken)
    monkeypatch.setattr(_ahead._ReadAhead, "start", recorded)
    monkeypatch.setattr(_ahead, "_AHEAD", _ahead._ReadAhead())
    try:
        with dask.config.set(scheduler=scheduler, num_workers=2):
            expected = cube(tmp_path).values
            for seen in (planned, read, fetched):
                seen.clear()
            terrio.clear_http_cache()
            np.testing.assert_array_equal(cube(server.url).values, expected)
        assert np.isnan(expected).any() and np.isfinite(expected).any(axis=(1, 2)).all()
        # What is not planned is an item under another one, whose pixels say what is read of it.
        assert planned and set(planned) <= set(read) and len(set(planned)) < len(set(read))
        assert len(fetched) == len(set(fetched)) >= len(planned) // 2
        assert set(fetched) <= set(planned)
        left = _ahead._AHEAD
        assert not (left._planned or left._to_start or left._files or left._nbytes)
    finally:
        server.close()
        terrio.clear_http_cache()


def test_each_item_of_a_merged_day_counts_in_what_is_fetched_ahead(tmp_path, monkeypatch):
    """In the limit of threads, and in the plan, also after the read of a file of another day."""
    import dask

    grids = {"left": _transform(0, 0), "right": _transform(250, 0)}
    for k, name in enumerate(grids):
        _write(tmp_path / f"{name}_red.tif", k, grids[name])
    server = Server(tmp_path)
    files = f"{server.url}/{{}}_{{}}.tif".format
    items = [
        _item(name, f"2023-07-{day:02}T0{hour}:00:00Z", files, grid)
        for day in range(1, 13)
        for hour, (name, grid) in enumerate(grids.items())
    ]
    for item in items[1::2]:  # the first file is the same for all days, the second one is not
        day = item["properties"]["datetime"][8:10]
        item["assets"]["red"]["href"] += f"?day={day}"
    start, tell = _ahead._ReadAhead.start, _ahead._Sequence.next
    told = []

    def tells(self, *args):
        told.append(0)
        return tell(self, *args)

    def started(self, *args):
        if told:
            told[-1] += 1
        return start(self, *args)

    monkeypatch.setattr(_ahead._Sequence, "next", tells)
    monkeypatch.setattr(_ahead._ReadAhead, "start", started)
    monkeypatch.setattr(_ahead, "_AHEAD", _ahead._ReadAhead())

    def compute():
        terrio.clear_http_cache()
        chunks = {"time": 1, "y": 512, "x": 512}
        cube = txr.open_stac(items, ["red"], chunks=chunks, merge_days=True).red
        assert cube.sizes["time"] == cube.data.npartitions == 12
        return cube.values

    try:
        with dask.config.set(scheduler="sync"):
            planned = compute()
            assert not told  # nothing is guessed next to the plan
            with terrio.thread_limit(2):
                np.testing.assert_array_equal(compute(), planned)
        assert max(told) == 2
    finally:
        server.close()
        terrio.clear_http_cache()


def test_the_window_of_an_overview_is_fetched_ahead_when_it_has_the_room(tmp_path):
    """Then its read asks for nothing. Without an overview near, a coarse window can be large."""
    _write(tmp_path / "a.tif", 1, _transform(0, 0))
    with rio.open(tmp_path / "a.tif", "r+") as dst:
        dst.build_overviews([2, 4], rio.enums.Resampling.average)
    server = Server(tmp_path)
    try:
        for level, room, is_fetched in (
            (None, 1.0, True),
            (1, 1 / 16, True),
            (None, 1 / 16, False),
            (None, 0.6, False),
        ):
            size = SIZE if level is None else -(-SIZE // 4)
            whole = (0, 0, size, size)
            terrio.clear_http_cache()
            raster = _stac._opened_ahead(
                f"{server.url}/a.tif", (0, 0, SIZE, SIZE), [],
                lambda raster, whole=whole, level=level: (None, whole, level),
                int(SIZE * SIZE * 2 * room),
            )  # fmt: skip
            server.log.clear()
            raster.read([1], window=whole, overview=level)
            assert (not server.log) == is_fetched
        with pytest.raises(terrio.InvalidArgumentError):
            raster._prefetch_window((0, 0, 1, 1), 2)
    finally:
        server.close()
        terrio.clear_http_cache()


@pytest.mark.parametrize("when", ["2023-07-01T00:00:00Z", "2023-07-09T00:00:00Z"])
@pytest.mark.parametrize("proj", [True, False])
@pytest.mark.parametrize("area", [None, (X0 + 400, Y0 - 1900, X0 + 2600, Y0 - 250)])
@pytest.mark.parametrize("resampling", ["nearest", "bilinear", "cubic", "average"])
def test_items_in_another_crs_are_reprojected_onto_the_cubes_grid(
    items, next_zone, when, proj, area, resampling
):
    other = next_zone(when, proj=proj)
    # The other zone's item first and last, in time and in the list.
    cube = [other, *items] if when < "2023-07-02" else [*items, other]
    for item in cube:
        item["assets"]["red"]["raster:bands"] = [{"nodata": 0, "scale": 0.5, "offset": -3}]
    kw = dict(geometry=area, crs="EPSG:32631", dst_crs="EPSG:32631", resampling=resampling)
    native = txr.open_stac(items, ["red"], geometry=area, crs="EPSG:32631")
    ds = txr.open_stac(cube, ["red", "nir"], chunks={"y": 64, "x": 64}, **kw)
    z = int(np.flatnonzero(ds.id.values == "z")[0])
    expected = _reprojected(ds, other["assets"]["red"]["href"], resampling)
    assert (expected != 0).sum() > 5000
    assert (expected == 0).sum() > 4000
    red = ds.red.compute()
    np.testing.assert_array_equal(red[z], expected)
    np.testing.assert_array_equal(
        ds.nir[z], _reprojected(ds, other["assets"]["nir"]["href"], resampling)
    )
    # The items on the lattice are read as without it, whatever the chunks.
    rest = red.isel(time=[k for k in range(4) if k != z])
    for k, name in enumerate(rest.id.values):
        alone = native.red[int(np.flatnonzero(native.id.values == name)[0])]
        shared = rest[k].sel(x=alone.x, y=alone.y)
        np.testing.assert_array_equal(shared, alone)
    whole = txr.open_stac(cube, ["red"], chunks=-1, **kw)
    np.testing.assert_array_equal(whole.red, red)
    masked = txr.open_stac(cube, ["red"], masked=True, **kw).red
    scaled = txr.open_stac(cube, ["red"], mask_and_scale=True, **kw).red
    floats = np.where(red == 0, np.nan, red.values.astype("float32"))
    np.testing.assert_array_equal(masked, floats)
    np.testing.assert_allclose(scaled, floats * 0.5 - 3)


def test_items_on_both_sides_of_the_date_line(tmp_path):
    from terrio.rio.warp import transform

    (x,), (y,) = transform("EPSG:4326", "EPSG:32660", [179.99], [-17.0])
    west = Affine(10.0, 0.0, round(x, -1), 0.0, -10.0, round(y, -1))
    (x,), (y,) = transform("EPSG:4326", "EPSG:32701", [-180.0], [-17.0])
    east = Affine(10.0, 0.0, round(x, -1), 0.0, -10.0, round(y, -1))
    cube = []
    for name, grid, crs in (("w", west, "EPSG:32660"), ("e", east, "EPSG:32701")):
        _write(tmp_path / f"{name}.tif", 1, grid, crs=crs)
        href = str(tmp_path / f"{name}.tif")
        cube.append(_item(name, "2023-07-05T00:00:00Z", lambda n, b, h=href: h, grid, crs=crs))
    for crs, other in (("EPSG:32660", 0), ("EPSG:32701", 1)):
        ds = txr.open_stac(cube, ["red"], dst_crs=crs)
        assert max(ds.sizes.values()) < 500
        red = ds.red.compute()
        assert all((red[k] != 0).sum() > 38000 for k in range(2))
        np.testing.assert_array_equal(
            red[other], _reprojected(ds, tmp_path / ("e.tif", "w.tif")[other])
        )


def test_the_union_holds_every_pixel_of_an_item_in_another_crs(items, next_zone):
    other = next_zone("2023-07-01T00:00:00Z")
    ds = txr.open_stac([*items, other], ["red"], dst_crs="EPSG:32631")
    inside = ds.red[0].values
    assert (inside != 0).sum() == pytest.approx(SIZE * SIZE - 35, rel=0.01)
    # Nothing reaches the cube's edges the item sets (they are a pixel out).
    assert not inside[:, -1].any()
    assert not inside[-1].any()


def test_a_cube_of_very_many_chunks_warns_and_opens(items, next_zone, monkeypatch):
    far = next_zone("2023-07-01T00:00:00Z")  # moved 500 km away
    far["properties"]["proj:transform"][2] += 500_000
    kw = dict(dst_crs="EPSG:32631", chunks=(1, 64, 64))
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        small = txr.open_stac(items, ["red"], **kw)
    monkeypatch.setattr("terrio.xarray._stac._MANY_CHUNKS", 10_000)
    with pytest.warns(UserWarning, match="chunks per asset.*pass geometry"):
        ds = txr.open_stac([*items, far], ["red"], **kw)
    assert ds.sizes["x"] > 50_000
    # Any part of it is read as from a small cube.
    part = ds.red.sel(x=small.x, y=small.y)[1:]
    np.testing.assert_array_equal(part, small.red)


def test_a_chunk_an_item_in_another_crs_misses_opens_no_file(items, next_zone, monkeypatch):
    other = next_zone("2023-07-01T00:00:00Z")
    ds = txr.open_stac([*items, other], ["red"], dst_crs="EPSG:32631", chunks=(1, 20, 20))
    opened = []
    real = _io._RasterPool.acquire
    monkeypatch.setattr(
        _io._RasterPool, "acquire", lambda self: opened.append(self.path) or real(self)
    )
    assert not ds.red[0, :20, :20].values.any()
    assert opened == []
    assert ds.red[0, 100:120, 100:120].values.any()
    assert len(opened) == 1


def test_a_cube_with_reprojected_items_pickles(items, next_zone):
    import pickle

    other = next_zone("2023-07-01T00:00:00Z")
    ds = txr.open_stac([*items, other], ["red"], dst_crs="EPSG:32631", masked=True)
    np.testing.assert_array_equal(pickle.loads(pickle.dumps(ds)).red, ds.red)


def test_dst_crs_must_be_the_crs_of_an_item(items, next_zone):
    other = next_zone("2023-07-01T00:00:00Z")
    with pytest.raises(
        ValueError, match=r"no item is in dst_crs \(EPSG:4326\).*EPSG:32631, EPSG:32632"
    ):
        txr.open_stac([*items, other], ["red"], dst_crs="EPSG:4326")
    # Items of one CRS on two lattices stay an error.
    shifted = _item("e", "2023-07-08T10:00:00Z", lambda n, b: "e.tif", _transform(0, 0, X0 + 5.0))
    with pytest.raises(ValueError, match=r"item 'e'.*off the pixel lattice"):
        txr.open_stac([*items, shifted, other], ["red"], dst_crs="EPSG:32631")
    with pytest.raises(ValueError, match="resampling"):
        txr.open_stac([*items, other], ["red"], dst_crs="EPSG:32631", resampling="gauss")
    # Without items in another CRS, `dst_crs` changes nothing.
    same = txr.open_stac(items, ["red"], dst_crs=32631)
    xr.testing.assert_identical(same.compute(), txr.open_stac(items, ["red"]).compute())


def test_a_reprojected_file_of_another_type_is_an_error(items, next_zone, tmp_path):
    other = next_zone("2023-07-09T00:00:00Z")
    grid = Affine(*other["properties"]["proj:transform"])
    _write(tmp_path / "f.tif", 3, grid, crs="EPSG:32632", dtype="float32")
    other["assets"]["red"]["href"] = str(tmp_path / "f.tif")
    with pytest.raises(ValueError, match="data type float32"):
        txr.open_stac([*items, other], ["red"], dst_crs="EPSG:32631").red.compute()


def test_the_items_read_as_they_are_set_the_nodata_and_the_chunks(items, next_zone, tmp_path):
    other = next_zone("2023-07-01T00:00:00Z")  # the earliest
    with rio.open(other["assets"]["red"]["href"]) as src:
        profile = {**src.profile, "blockxsize": 48, "blockysize": 48, "nodata": 9}
        pixels = src.read()
    with rio.open(tmp_path / "z.tif", "w", **profile) as dst:
        dst.write(pixels)
    other["assets"]["red"]["href"] = str(tmp_path / "z.tif")
    ds = txr.open_stac([other, *items], ["red"], dst_crs="EPSG:32631")
    assert ds.red.attrs["_FillValue"] == 0
    with warnings.catch_warnings():
        warnings.simplefilter("error")  # 48 pixel chunks are smaller than the cube's items' tiles
        with pytest.raises(UserWarning, match="tiles of 64 x 64"):
            txr.open_stac([other, *items], ["red"], dst_crs="EPSG:32631", chunks=(1, 48, 48))


def test_masked_keeps_valid_pixels_at_the_cubes_nodata_value(items, next_zone):
    # The file's 35 zeros are valid: this item's nodata is another value.
    other = next_zone("2023-07-09T00:00:00Z")
    other["assets"]["red"]["raster:bands"] = [{"nodata": 65535}]
    red = txr.open_stac([*items, other], ["red"], dst_crs="EPSG:32631", masked=True).red[3].values
    assert (red == 0).sum() == pytest.approx(35, abs=10)
    del other["assets"]["red"]["raster:bands"]
    usual = txr.open_stac([*items, other], ["red"], dst_crs="EPSG:32631", masked=True).red[3]
    np.testing.assert_array_equal(np.where(red == 0, np.nan, red), usual)


def test_an_item_whose_box_but_no_pixel_is_in_the_area_is_dropped(items, next_zone):
    other = next_zone("2023-07-09T00:00:00Z")
    whole = txr.open_stac([*items, other], ["red"], dst_crs="EPSG:32631").red[3].values
    rows, cols = np.nonzero(whole)
    # The corner of the item's box that its turned grid leaves empty, on the items' pixels.
    corner = [
        (X0 + 10 * c, Y0 - 10 * r - 30, X0 + 10 * c + 30, Y0 - 10 * r)
        for r in (rows.min() + 1, rows.max() - 4)
        for c in (cols.min() + 1, cols.max() - 4)
    ]
    empty = [b for b in corner if not whole[_block(b)].any()]
    assert len(empty) >= 2
    far = copy.deepcopy(items[0])  # in the cube's CRS, away from the areas
    far["properties"]["proj:transform"] = list(_transform(5000, 5000))[:6]
    for area in empty:
        kw = dict(geometry=area, crs="EPSG:32631", dst_crs="EPSG:32631")
        with pytest.raises(NoDataInBounds):
            txr.open_stac([far, other], ["red"], **kw)


def _block(b):
    """Bounds on the items' lattice as (row, col) slices."""
    return (
        slice(round((Y0 - b[3]) / 10), round((Y0 - b[1]) / 10)),
        slice(round((b[0] - X0) / 10), round((b[2] - X0) / 10)),
    )


@pytest.mark.parametrize("nodata", [None, 65535])  # of the reprojected item, if not the others'
def test_a_masked_cube_with_reprojected_items_is_written_and_read_back(
    items, next_zone, tmp_path, nodata
):
    other = next_zone("2023-07-09T00:00:00Z")
    if nodata is not None:
        other["assets"]["red"]["raster:bands"] = [{"nodata": nodata}]
    # Cubic gives valid pixels the nodata value, 0. They stay 0 when the floats are written, and
    # move off it when they are packed with 0 as the fill value.
    kw = dict(dst_crs="EPSG:32631", resampling="cubic", masked=True)
    ds = txr.open_stac([*items, other], ["red"], **kw)
    packed = nodata is None
    assert ("_FillValue" in ds.red.encoding) == packed
    assert bool((ds.red == 0).any()) != packed
    _written_and_read_back(ds, tmp_path / "cube.nc")


WORLD = ("EPSG:4326", Affine(1.8, 0.0, -180.0, 0.0, -0.9, 90.0))
POLE = ("EPSG:3031", Affine(40000.0, 0.0, -4e6, 0.0, -40000.0, 4e6))
UTM31 = ("EPSG:32631", Affine(1000.0, 0.0, 1.2e6, 0.0, -1000.0, 4.6e6))


@pytest.mark.parametrize(
    "big, crs, grid",
    [
        (WORLD, *UTM31),
        (WORLD, "EPSG:32631", Affine(1000.0, 0.0, -2e5, 0.0, -1000.0, 1e5)),
        (WORLD, "EPSG:3031", Affine(1000.0, 0.0, 0.0, 0.0, -1000.0, 1e6)),
        (POLE, "EPSG:3857", Affine(1000.0, 0.0, -1.9e7, 0.0, -1000.0, -9e6)),
    ],
)
def test_an_item_its_edges_do_not_bound_in_the_cubes_crs_is_read(tmp_path, big, crs, grid):
    cube = []
    for name, (c, g) in (("big", big), ("home", (crs, grid))):
        _write(tmp_path / f"{name}.tif", 1, g, crs=c)
        href = str(tmp_path / f"{name}.tif")
        kw = dict(crs=c, bbox=[-180, -90, 180, 90])
        cube.append(_item(name, "2023-07-05T00:00:00Z", lambda n, b, h=href: h, g, **kw))
    area = (grid.c, grid.f - 200_000, grid.c + 200_000, grid.f)
    kw = dict(geometry=area, crs=crs, dst_crs=crs, chunks=(1, 100, 100))
    ds = txr.open_stac(cube, ["red"], **kw)
    assert list(ds.id.values) == ["big", "home"]
    expected = _reprojected(ds, tmp_path / "big.tif")
    assert (expected != 0).mean() > 0.9
    np.testing.assert_array_equal(ds.red[0], expected)


def test_an_item_too_large_for_the_cubes_crs_needs_an_area(items):
    world = _item("w", "2023-07-05T00:00:00Z", lambda n, b: "w.tif", WORLD[1], crs=WORLD[0])
    with pytest.raises(ValueError, match="item 'w' has no bounds in EPSG:32631.*pass geometry"):
        txr.open_stac([*items, world], ["red"], dst_crs="EPSG:32631")


def test_an_area_whose_edges_do_not_bound_it_in_an_items_crs_keeps_the_item(items, tmp_path):
    world = _item("w", "2023-07-01T00:00:00Z", lambda n, b: str(tmp_path / "w.tif"), WORLD[1])
    world["properties"]["proj:code"] = WORLD[0]
    _write(tmp_path / "w.tif", 1, WORLD[1], crs=WORLD[0])
    ds = txr.open_stac([world, *items], ["red"], geometry=(-180, -90, 180, 90), dst_crs=WORLD[0])
    assert set(ds.id.values) == {"w", "a", "b", "c"}


@pytest.mark.parametrize("proj", ["grid", "crs", "none"])  # what its metadata gives
def test_an_item_in_dst_crs_the_area_misses_sets_the_grid(items, next_zone, cog_dir, proj):
    name, when, col, row = ITEMS[0]
    home = _item(
        name,
        when,
        lambda n, b: str(cog_dir / f"{n}_{b}.tif"),
        _transform(col, row),
        proj=proj == "grid",
    )
    if proj == "crs":
        home["properties"]["proj:code"] = "EPSG:32631"
    other = next_zone("2023-07-09T00:00:00Z")
    area = (X0 + 800, Y0 - 1500, X0 + 1500, Y0 - 800)
    kw = dict(geometry=area, crs="EPSG:32631", dst_crs="EPSG:32631")
    both = txr.open_stac([home, other], ["red"], **kw)
    home["bbox"] = [10.0, 10.0, 11.0, 11.0]  # now its footprint misses the area
    ds = txr.open_stac([home, other], ["red"], **kw)
    assert list(ds.id.values) == ["z"]
    xr.testing.assert_equal(
        ds.red[0].compute(), both.red[list(both.id.values).index("z")].compute()
    )
    assert ds.red.values.any()
    with pytest.raises(ValueError, match=r"no item is in dst_crs.*EPSG:32631, EPSG:32632"):
        txr.open_stac([home, other], ["red"], **{**kw, "dst_crs": "EPSG:3857"})


@pytest.mark.parametrize("framed", [False, True])
@pytest.mark.parametrize("resampling", ["nearest", "average", "max", "mode"])
def test_the_edge_pixels_of_a_turned_item_are_read(tmp_path, framed, resampling):
    from terrio.rio.warp import transform

    # Near the pole a pixel of the cube is long and flat on the item's turned grid: the methods
    # that gather the pixels under it reach further than the item's own box.
    (x,), (y,) = transform("EPSG:4326", "EPSG:32634", [22.0], [83.9])
    home = Affine(20.0, 0.0, round(x, -1), 0.0, -20.0, round(y, -1))
    turned = Affine.translation(22.0, 83.9) * Affine.rotation(20) * Affine.scale(2e-4, -2e-4)
    cube = []
    for name, crs, grid in (("home", "EPSG:32634", home), ("turned", "EPSG:4326", turned)):
        _write(tmp_path / f"{name}.tif", 1, grid, crs=crs, size=60)
        href = str(tmp_path / f"{name}.tif")
        kw = dict(crs=crs, size=60, bbox=[20, 83, 24, 85])
        cube.append(_item(name, "2023-07-05T00:00:00Z", lambda n, b, h=href: h, grid, **kw))
    frame = (home.c - 2000, home.f - 4000, home.c + 4000, home.f + 4000)
    kw = dict(dst_crs="EPSG:32634", resampling=resampling, chunks=(1, 50, 50))
    ds = txr.open_stac(cube, ["red"], geometry=frame if framed else None, crs="EPSG:32634", **kw)
    expected = _reprojected(ds, tmp_path / "turned.tif", resampling)
    assert (expected != 0).sum() > 300
    np.testing.assert_array_equal(ds.red[1], expected)


@pytest.mark.parametrize("cube_crs", ["EPSG:32760", "EPSG:4326", "EPSG:3857"])
def test_items_and_areas_past_the_antimeridian(tmp_path, cube_crs):
    from terrio.rio.warp import transform

    # One place, at 179.99 degrees west: in UTM, and past the edge of two world CRSs.
    (x,), (y,) = transform("EPSG:4326", "EPSG:32760", [-179.99], [-17.0])
    grids = {
        "EPSG:32760": Affine(10.0, 0.0, round(x, -1), 0.0, -10.0, round(y, -1)),
        "EPSG:4326": Affine(1e-4, 0.0, 180.01, 0.0, -1e-4, -17.0),
    }
    grids.setdefault(cube_crs, Affine(10.0, 0.0, 20_038_620.0, 0.0, -10.0, -1_920_830.0))
    cube = []
    for crs, grid in grids.items():
        href = str(tmp_path / f"{crs[5:]}.tif")
        _write(tmp_path / f"{crs[5:]}.tif", 1, grid, crs=crs, size=60)
        kw = dict(crs=crs, size=60, bbox=[-180, -18, -179, -16])
        cube.append(_item(crs[5:], "2023-07-05T00:00:00Z", lambda n, b, h=href: h, grid, **kw))
    # And one far away, left out from its footprint alone: its file does not exist.
    kw = dict(crs="EPSG:32633", size=60, bbox=[14, 46, 15, 47])
    far = Affine(10.0, 0.0, 500_000, 0.0, -10.0, 5_200_000)
    cube.append(_item("far", "2023-07-05T00:00:00Z", lambda n, b: "missing.tif", far, **kw))
    t = grids[cube_crs]
    frame = (t.c, t.f + 60 * t.e, t.c + 60 * t.a, t.f)
    ds = txr.open_stac(cube, ["red"], geometry=frame, crs=cube_crs, dst_crs=cube_crs)
    assert sorted(ds.id.values) == sorted(c[5:] for c in grids)
    for other in (c[5:] for c in grids if c != cube_crs):
        expected = _reprojected(ds, tmp_path / f"{other}.tif", "nearest")
        assert (expected != 0).sum() > 1000
        np.testing.assert_array_equal(ds.red[list(ds.id.values).index(other)], expected)


@pytest.mark.parametrize("resampling", ["nearest", "average"])
@pytest.mark.parametrize(
    "crs, grid",
    [
        # Near the antimeridian, where a step of one pixel comes back from the other side.
        ("EPSG:4326", (1e-4, 179.9975, -17.0)),
        ("EPSG:4326", (1e-4, 179.994, -17.0)),
        ("EPSG:3857", (10.0, 20_036_908.0, -1_920_830.0)),
    ],
)
def test_an_item_at_the_antimeridian_needs_no_area(tmp_path, crs, grid, resampling):
    from terrio.rio.warp import transform

    (x,), (y,) = transform("EPSG:4326", "EPSG:32760", [179.99], [-17.0])
    home = Affine(20.0, 0.0, round(x, -1), 0.0, -20.0, round(y, -1))
    step, left, top = grid
    cube = []
    for name, code, t in (
        ("home", "EPSG:32760", home),
        ("edge", crs, Affine(step, 0.0, left, 0.0, -step, top)),
    ):
        href = str(tmp_path / f"{name}.tif")
        _write(tmp_path / f"{name}.tif", 1, t, crs=code, size=60)
        kw = dict(crs=code, size=60, bbox=[-180, -18, 180, -16])
        cube.append(_item(name, "2023-07-05T00:00:00Z", lambda n, b, h=href: h, t, **kw))
    ds = txr.open_stac(cube, ["red"], dst_crs="EPSG:32760", resampling=resampling)
    assert ds.sizes["x"] < 200 and ds.sizes["y"] < 200
    expected = _reprojected(ds, tmp_path / "edge.tif", resampling)
    assert (expected != 0).sum() > 500
    np.testing.assert_array_equal(ds.red[list(ds.id.values).index("edge")], expected)


def test_bounds_stretched_by_a_projection_are_bounds():
    # The last of the 20 steps up to the pole makes most of the height, without a jump.
    box = _stac._bounds_in("EPSG:4326", "EPSG:3857", (0.0, 0.0, 1.0, 89.999999))
    assert box is not None and box[0] < 1 and box[1] < 1 and box[3] > 1e8
    assert _stac._bounds_in("EPSG:4326", "EPSG:3857", (179.0, 0.0, 181.0, 1.0)) is None


@pytest.mark.parametrize("scheduler", ["synchronous", "threads"])
@pytest.mark.parametrize("masked", [False, True])
def test_a_block_of_several_time_steps_reads_them_at_once(
    items, next_zone, monkeypatch, masked, scheduler
):
    cube = [*items, next_zone("2023-07-05T00:00:00Z")]
    kw = dict(dst_crs="EPSG:32631", masked=masked)
    one = txr.open_stac(cube, ["red"], chunks=(1, 64, 64), **kw).red.compute()
    for chunks in (-1, (2, 64, 100), (3, 150, 64)):
        red = txr.open_stac(cube, ["red"], chunks=chunks, **kw).red
        np.testing.assert_array_equal(red.compute(scheduler=scheduler), one)

    # Each read waits for the others: reads one after the other would break the barrier.
    together = threading.Barrier(len(cube), timeout=20)
    options = []
    real = _io._RasterPool.acquire

    def acquire(self):
        together.wait()
        options.append(_terrio.config_get("AWS_NO_SIGN_REQUEST"))
        return real(self)

    red = txr.open_stac(cube, ["red"], chunks=-1, **kw).red
    monkeypatch.setattr(_io._RasterPool, "acquire", acquire)
    with rio.Env(AWS_NO_SIGN_REQUEST="YES"):
        np.testing.assert_array_equal(red.compute(scheduler="synchronous"), one)
    assert options == ["YES"] * len(cube)


def test_an_error_in_one_of_several_reads_is_raised(items, tmp_path):
    grid = Affine(*items[2]["properties"]["proj:transform"])
    _write(tmp_path / "f.tif", 3, grid, dtype="float32")
    items[2]["assets"]["red"]["href"] = str(tmp_path / "f.tif")
    with pytest.raises(ValueError, match="data type float32"):
        txr.open_stac(items, ["red"], chunks=-1).red.compute()


@pytest.mark.parametrize("whole_process", [False, True])
@pytest.mark.parametrize("limit, reads, native", [(1, 1, 1), (2, 2, 1), (6, 3, 2)])
def test_several_reads_share_the_thread_limit(
    items, monkeypatch, limit, reads, native, whole_process
):
    at_once, most, limits = 0, 0, set()
    started, real = threading.Condition(), _stac._AssetReader._read

    def read(self, *args):
        nonlocal at_once, most
        with started:
            at_once += 1
            most = max(most, at_once)
            limits.add(_terrio._scoped_thread_limit())
            started.notify_all()
            # Until the others have started, however long a busy machine takes to start them.
            started.wait_for(lambda: most >= reads, timeout=30)
        try:
            time.sleep(0.05)  # for one read too many to start
            return real(self, *args)
        finally:
            with started:
                at_once -= 1

    assert len(items) == 3
    red = txr.open_stac(items, ["red"], chunks=-1).red
    monkeypatch.setattr(_stac._AssetReader, "_read", read)
    if whole_process:  # `set_max_threads` can be called once per process
        monkeypatch.setattr(_terrio, "max_threads", lambda: limit)
    with contextlib.nullcontext() if whole_process else terrio.thread_limit(limit):
        red.compute(scheduler="synchronous")
    assert most == reads
    assert limits == {None if whole_process and reads == 1 else native}


def test_several_reads_are_cancelled_with_the_callers_scope(items):
    red = txr.open_stac(items, ["red"], chunks=-1).red
    token = terrio.CancelToken()
    token.cancel()
    with terrio.cancel_scope(token), pytest.raises(terrio.errors.CancelledError):
        red.compute(scheduler="synchronous")


def test_no_read_starts_after_an_error(items, monkeypatch):
    started, first = [], threading.Event()

    def read(self, step, box):
        started.append(step)
        if step == 0:
            first.set()
        if step == 1:
            assert first.wait(20)  # its thread may start after this one
            raise ValueError("step 1")
        time.sleep(1 if step == 0 else 0.05)  # the first read is the last to end

    red = txr.open_stac([copy.deepcopy(items[0]) for _ in range(12)], ["red"], chunks=-1).red
    monkeypatch.setattr(_stac, "_BLOCK_THREADS", 2)
    monkeypatch.setattr(_stac._AssetReader, "_read", read)
    with pytest.raises(ValueError, match="step 1"):
        red.compute(scheduler="synchronous")
    assert sorted(started) == [0, 1]


@pytest.fixture
def one_read_left(monkeypatch):
    """The other blocks of the process hold all the reads but one."""
    left = threading.BoundedSemaphore(1)
    monkeypatch.setattr(_stac, "_BLOCK_READS", left)
    monkeypatch.setattr(_stac, "_EXTRA_READS", 0)
    return left


@pytest.mark.parametrize("masked", [False, True])
@pytest.mark.parametrize("coarser", [1, 3])
@pytest.mark.parametrize("budget_reads", [0, 1, 2.5, 4])
def test_reads_past_the_shared_ones_start_while_they_hold_under_the_byte_budget(
    items, monkeypatch, budget_reads, coarser, masked
):
    lock, now, most = threading.Lock(), [0], [0]

    def read(self, item, box):
        with lock:
            now[0] += 1
            most[0] = max(most[0], now[0])
        time.sleep(0.2)  # the other reads start meanwhile, if they may
        with lock:
            now[0] -= 1

    cube = [copy.deepcopy(items[0]) for _ in range(8)]
    red = txr.open_stac(cube, ["red"], chunks=-1).red
    if coarser != 1:  # each read holds a source window of about 9 times its pixels: none fits
        size = abs(float(red.x[1] - red.x[0])) * coarser
        red = txr.open_stac(cube, ["red"], resolution=size, chunks=-1, masked=masked).red
    elif masked:
        red = txr.open_stac(cube, ["red"], chunks=-1, masked=True).red
    one = red.dtype.itemsize * red.shape[1] * red.shape[2]  # the bytes of one step's pixels
    # A masked read holds its float32 pixels, its uint16 ones and the valid mask: 7 / 4 of them.
    held = 7 / 4 if masked else 1
    monkeypatch.setattr(_stac, "_BLOCK_READS", threading.BoundedSemaphore(1))
    monkeypatch.setattr(_stac, "_EXTRA_READS", 3)
    monkeypatch.setattr(_stac, "_EXTRA_BYTES", int(budget_reads * one))
    monkeypatch.setattr(_stac, "_READ_OVERHEAD", 0)  # the fixture's reads are small
    monkeypatch.setattr(_stac._AssetReader, "_read", read)
    red.compute(scheduler="synchronous")
    # The shared read, then those the budget fits.
    assert most[0] == (1 + min(3, int(budget_reads / held)) if coarser == 1 else 1)
    assert (_stac._EXTRA.count, _stac._EXTRA.nbytes) == (0, 0)  # all given back


def test_a_read_waiting_for_its_turn_does_not_start_after_an_error(
    items, monkeypatch, one_read_left
):
    started = []

    def read(self, step, box):
        started.append(step)
        time.sleep(0.3)  # the other reads are waiting by then
        raise ValueError("bad file")

    red = txr.open_stac(items, ["red"], chunks=-1).red
    monkeypatch.setattr(_stac._AssetReader, "_read", read)
    with pytest.raises(ValueError, match="bad file"):
        red.compute(scheduler="synchronous")
    assert len(started) == 1
    assert one_read_left.acquire(blocking=False)  # given back


def test_a_read_waiting_for_its_turn_is_cancelled(items, one_read_left):
    red = txr.open_stac(items, ["red"], chunks=-1).red
    one_read_left.acquire()
    late = threading.Timer(10, one_read_left.release)
    late.start()
    try:
        with terrio.cancel_scope(timeout=0.2), pytest.raises(terrio.errors.CancelledError):
            red.compute(scheduler="synchronous")
        assert late.is_alive()  # it did not wait for the other blocks' read
    finally:
        late.cancel()


@pytest.mark.parametrize(
    "options",
    [
        {},
        {"masked": True},
        {"mask_and_scale": True},
        {"resolution": 40},
        {"resolution": 40, "masked": True},
        {"merge_days": True},
        {"merge_days": True, "masked": True},
    ],
)
def test_a_read_holds_no_more_than_it_is_counted_for(pyramids, monkeypatch, options):
    import tracemalloc

    # `nir` has 20 m pixels, enlarged to `red`'s 10 m; `z` is reprojected from the next zone.
    ds = txr.open_stac(pyramids, ["red", "nir"], dst_crs="EPSG:32631", **options)
    held = []  # (the most NumPy held at once, the bytes counted), per read or merged step
    merging = bool(options.get("merge_days"))
    real = _stac._AssetReader._merge if merging else _stac._AssetReader._read

    def traced(self, *args, **kwargs):
        tracemalloc.reset_peak()
        before = tracemalloc.get_traced_memory()[0]
        result = real(self, *args, **kwargs)
        if merging:  # the step's pixels, items and their mask of pixels still missing
            out, boxes = args[0], args[1]
            counted = sum(self._held(item, box) for item, box in boxes) + out.size
        else:
            counted = self._held(*args[:2])
        held.append((tracemalloc.get_traced_memory()[1] - before, counted))
        return result

    monkeypatch.setattr(_stac._AssetReader, "_merge" if merging else "_read", traced)
    tracemalloc.start()
    try:
        ds.compute(scheduler="synchronous")  # one read at a time: each peak is its own
    finally:
        tracemalloc.stop()
    assert held
    assert all(peak <= counted for peak, counted in held), held


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="forks with threads running")
def test_a_forked_child_does_not_wait_for_its_parents_reads(items):
    red = txr.open_stac(items, ["red"], chunks=-1).red
    for _ in range(16):
        _stac._BLOCK_READS.acquire()
    for _ in range(_stac._EXTRA_READS):
        assert _stac._EXTRA.take(0)
    try:
        child = os.fork()
        if not child:
            signal.alarm(20)  # a child that waits forever is killed
            status = 1
            try:
                red.compute(scheduler="synchronous")
                status = 0
            finally:
                os._exit(status)
        assert os.waitpid(child, 0)[1] == 0
    finally:
        for _ in range(16):
            _stac._BLOCK_READS.release()
        for _ in range(_stac._EXTRA_READS):
            _stac._EXTRA.give(0)


@pytest.mark.parametrize("chunks", [(1, 64, 64), (1, 100, 350), (-1, 300, 70)])
@pytest.mark.parametrize("zone_first", [True, False])
@pytest.mark.parametrize("options", [{}, {"masked": True}, {"mask_and_scale": True}])
@pytest.mark.parametrize("nodata", [True, False])
def test_merged_days_hold_the_first_valid_pixel_of_their_items(
    items, next_zone, tmp_path, chunks, zone_first, options, nodata
):
    # 5 July: "a", "c" and the next zone's item, overlapping; 3 July: "b" alone.
    other = next_zone("2023-07-05T09:00:00Z" if zone_first else "2023-07-05T12:00:00Z")
    cube = [other, *copy.deepcopy(items)]
    for k, item in enumerate(cube):  # each with its own scale, and one with its own nodata
        band = {"nodata": 0 if k else 4000, "scale": 0.5 + k, "offset": -k}
        if not nodata:  # nor in the files: each item covers its whole extent
            del band["nodata"]
            path = tmp_path / f"{item['id']}.tif"
            with rio.open(item["assets"]["red"]["href"]) as src:
                profile, pixels = {**src.profile, "nodata": None}, src.read()
            with rio.open(path, "w", **profile) as dst:
                dst.write(pixels)
            item["assets"]["red"]["href"] = str(path)
        item["assets"]["red"]["raster:bands"] = [band]
    kw = dict(dst_crs="EPSG:32631", **options)
    steps = txr.open_stac(cube, ["red"], **{**kw, "masked": True}).red.compute()
    merged = txr.open_stac(cube, ["red"], merge_days=True, chunks=chunks, **kw)
    assert list(merged.id.values) == ["b", "z,a,c" if zone_first else "a,c,z"]
    first = "2023-07-05T09:00" if zone_first else "2023-07-05T10:30"
    assert str(merged.time.values[1]).startswith(first)
    # The items in the cube's CRS come first, whatever their times.
    by_id = {str(i): steps[k].values for k, i in enumerate(steps.id.values)}
    expected = by_id["a"]
    for name in ("c", "z"):
        expected = np.where(np.isnan(expected), by_id[name], expected)
    assert np.isnan(expected).any()
    assert all((expected == by_id[name]).sum() > 1000 for name in ("a", "c", "z"))
    if not options:
        expected = np.nan_to_num(expected, nan=0)
        by_id["b"] = np.nan_to_num(by_id["b"], nan=0)
    np.testing.assert_array_equal(merged.red[1], expected)
    np.testing.assert_array_equal(merged.red[0], by_id["b"])


def _one_day(tmp_path, pixels, nodata=None):
    """Items of one day on one grid, one for each array of pixels, in time order."""
    day = []
    for k, data in enumerate(pixels):
        path, grid = str(tmp_path / f"{k}.tif"), _transform(0, 0)
        profile = dict(driver="GTiff", height=SIZE, width=SIZE, count=1, crs="EPSG:32631")
        tiles = dict(tiled=True, blockxsize=64, blockysize=64)
        with rio.open(
            path, "w", dtype=data.dtype, transform=grid, nodata=nodata, **profile, **tiles
        ) as dst:
            dst.write(data, 1)
        day.append(_item(str(k), f"2023-07-05T10:30:0{k}Z", lambda n, b, path=path: path, grid))
    return day


def test_a_merged_item_is_read_only_where_pixels_are_missing(tmp_path, monkeypatch):
    pixels = [np.full((SIZE, SIZE), k + 1, "uint16") for k in range(3)]
    pixels[0][:5, :7] = 0
    reads, real = [], _stac._AssetReader._read

    def read(self, item, box, merged=False):
        reads.append((item, box))
        return real(self, item, box, merged)

    monkeypatch.setattr(_stac._AssetReader, "_read", read)
    ds = txr.open_stac(_one_day(tmp_path, pixels, 0), ["red"], merge_days=True, chunks=-1)
    red = ds.red.values[0]
    assert (red[:5, :7] == 2).all() and (red == 1).sum() == SIZE * SIZE - 35
    assert reads == [(0, (0, SIZE, 0, SIZE)), (1, (0, 5, 0, 7))]  # the third is not read


@pytest.mark.parametrize("masked", [False, True])
@pytest.mark.parametrize("nodata", [None, -9999.0, np.nan])
def test_a_nan_gives_way_to_the_next_item_of_the_day(tmp_path, nodata, masked):
    first, second = (np.full((SIZE, SIZE), v, "float32") for v in (1.0, 2.0))
    first[:10] = np.nan
    second[:5] = np.nan
    day = _one_day(tmp_path, (first, second), nodata)
    red = txr.open_stac(day, ["red"], merge_days=True, masked=masked, chunks=(1, 64, 64)).red[0]
    assert np.isnan(red[:5]).all()  # not 0, which no file has there
    assert (red[5:10] == 2).all() and (red[10:] == 1).all()


def test_no_other_item_of_a_day_is_read_after_an_error(tmp_path, monkeypatch):
    # Two days of two items, each needed. The error comes while the other day's first is read.
    day = _one_day(tmp_path, [np.zeros((SIZE, SIZE), "uint16")] * 2, 0)
    cube = [*day, *copy.deepcopy(day)]
    for k, item in enumerate(cube):
        item["id"] = str(k)
        item["properties"]["datetime"] = f"2023-07-0{5 + k // 2}T10:30:0{k}Z"
    started, first, failed = [], threading.Event(), threading.Event()
    real = _stac._AssetReader._read

    def read(self, item, box, merged=False):
        started.append(item)
        if item == 0:
            first.set()
        if item == 2:
            assert first.wait(20)  # its thread may start after this one
            failed.set()
            raise ValueError("bad file")
        assert failed.wait(20)
        time.sleep(0.2)
        return real(self, item, box, merged)

    red = txr.open_stac(cube, ["red"], merge_days=True, chunks=-1).red
    monkeypatch.setattr(_stac._AssetReader, "_read", read)
    with pytest.raises(ValueError, match="bad file"):
        red.compute(scheduler="synchronous")
    assert sorted(started) == [0, 2]


def test_each_asset_of_a_day_starts_with_its_items_in_the_cubes_crs(items, next_zone):
    here, there = items[0], next_zone("2023-07-05T10:30:05Z")

    def asset(item, name):
        props = {k: v for k, v in item["properties"].items() if k.startswith("proj:")}
        return {**item["assets"][name], **props}

    # One item has "red" in the cube's CRS and "nir" in the other, the next one the opposite.
    one, two = copy.deepcopy(here), copy.deepcopy(there)
    one["assets"] = {"red": asset(here, "red"), "nir": asset(there, "nir")}
    two["assets"] = {"red": asset(there, "red"), "nir": asset(here, "nir")}
    kw = dict(dst_crs="EPSG:32631")
    whole = txr.open_stac(items[:1], ["red", "nir"], **kw).compute()
    day = txr.open_stac([one, two], ["red", "nir"], merge_days=True, **kw).compute()
    day = day.sel(x=whole.x, y=whole.y)
    for name in ("red", "nir"):
        valid = whole[name].values[0] != 0
        assert (day[name].values[0][valid] == whole[name].values[0][valid]).all()


@pytest.mark.parametrize("masked", [False, True])
@pytest.mark.parametrize("chunks", [-1, (1, 64, 64)])
def test_a_day_of_one_item_has_the_cubes_nodata_too(tmp_path, chunks, masked):
    pixels = [np.full((SIZE, SIZE), k + 1, "uint16") for k in range(2)]
    pixels[1][:5] = 9999
    first, other = _one_day(tmp_path, pixels, 0)
    other["assets"]["red"]["raster:bands"] = [{"nodata": 9999}]
    other["properties"]["datetime"] = "2023-07-06T10:30:00Z"
    kw = dict(chunks=chunks, masked=masked)
    each = txr.open_stac([first, other], ["red"], **kw).red
    days = txr.open_stac([first, other], ["red"], merge_days=True, **kw).red
    assert each.data.name != days.data.name  # not the same pixels, so not the same dask keys
    none = np.nan if masked else 0
    np.testing.assert_array_equal(days[1, :5], np.full((5, SIZE), none))
    np.testing.assert_array_equal(each[1, :5], np.full((5, SIZE), none if masked else 9999))
    np.testing.assert_array_equal(days[:, 5:], each[:, 5:])


def test_the_solar_day_counts_fractions_of_a_second(tmp_path):
    # At 0.001 degrees east, solar time is 0.24 s ahead of UTC: both are on 6 July.
    grid, path = Affine(1e-5, 0.0, 0.0, 0.0, -1e-5, 1e-3), str(tmp_path / "a.tif")
    _write(path, 0, grid, crs="EPSG:4326")
    whens = ("2023-07-05T23:59:59.900Z", "2023-07-06T00:00:00.100Z")
    cube = [
        _item(str(k), when, lambda n, b: path, grid, crs="EPSG:4326")
        for k, when in enumerate(whens)
    ]
    assert list(txr.open_stac(cube, ["red"], merge_days=True).id.values) == ["0,1"]


def test_days_are_solar_days_at_the_cube(tmp_path):
    # 23:50 and 00:10 UTC at 177 degrees east: one pass, around noon there.
    cube = []
    for k, when in enumerate(("05T23:50:00Z", "06T00:10:00Z", "06T23:50:00Z")):
        path, grid = str(tmp_path / f"{k}.tif"), _transform(150 * k, 0)
        _write(path, k, grid, crs="EPSG:32660")
        cube.append(
            _item(str(k), f"2023-07-{when}", lambda n, b, path=path: path, grid, crs="EPSG:32660")
        )
    ds = txr.open_stac(cube, ["red"], merge_days=True)
    assert list(ds.id.values) == ["0,1", "2"]
    assert [str(t)[:16] for t in ds.time.values] == ["2023-07-05T23:50", "2023-07-06T23:50"]


@pytest.fixture(scope="module")
def pyramids(tmp_path_factory):
    """Items with overviews, or none, whose sizes give overviews of uneven pixels.

    `red` has pixels of 10 m and `nir` of 20 m. `z` is in the next UTM zone.
    """
    from terrio.rio.warp import transform

    d = tmp_path_factory.mktemp("pyramids")
    (x,), (y,) = transform("EPSG:32631", "EPSG:32632", [X0 + 600.0], [Y0 - 300.0])
    zone = round(x, -1), round(y, -1)
    out = []
    for k, (name, corner, size, factors) in enumerate(
        [
            ("a", (X0, Y0), 204, [2, 4]),
            ("b", (X0 + 1530, Y0 + 70), 202, [2, 4, 8]),  # 51 pixels for 202
            ("c", (X0 + 500, Y0 - 1000), 200, []),
            ("z", zone, 206, [2, 4]),
        ]
    ):
        crs = "EPSG:32632" if name == "z" else "EPSG:32631"
        item = _item(
            name,
            f"2023-07-0{k + 1}T10:30:00Z",
            lambda n, b: str(d / f"{n}_{b}.tif"),
            Affine(10.0, 0.0, corner[0], 0.0, -10.0, corner[1]),
            crs=crs,
            size=size,
        )
        for j, (band, res) in enumerate((("red", 10), ("nir", 20))):
            grid = Affine(float(res), 0.0, corner[0], 0.0, -float(res), corner[1])
            n = size * 10 // res
            _write(d / f"{name}_{band}.tif", 70 + 10 * k + j, grid, crs=crs, size=n)
            item["assets"][band].update({"proj:transform": list(grid)[:6], "proj:shape": [n, n]})
            if factors:
                with rio.open(d / f"{name}_{band}.tif", "r+") as dst:
                    dst.build_overviews(factors, rio.enums.Resampling.average)
        out.append(item)
    return out


# Per resolution, the level each band is read from where it has overviews: the coarsest whose
# pixels are not larger (None: the full resolution). Without a resolution, `red` sets the grid.
LEVELS = {
    None: (None, None),
    5: (None, None),
    10: (None, None),
    15: (None, None),
    20: (0, None),
    30: (0, None),
    40: (1, 0),
    (50, 25): (0, None),
    90: (1, 1),
}


@pytest.mark.parametrize("resolution", LEVELS)
@pytest.mark.parametrize("resampling", ["nearest", "bilinear", "average", "max", "sum"])
@pytest.mark.parametrize("area", [None, (X0 + 400, Y0 - 1900, X0 + 2600, Y0 - 250)])
def test_each_band_is_warped_to_the_cubes_pixels_from_the_overview_next_to_them(
    pyramids, resolution, resampling, area
):
    from terrio.rio.warp import Resampling, reproject

    kw = dict(geometry=area, crs="EPSG:32631", dst_crs="EPSG:32631", resampling=resampling)
    # `nir`, of larger pixels, first: the order of the bands does not matter.
    ds = txr.open_stac(pyramids, ["nir", "red"], resolution=resolution, chunks=-1, **kw)
    sizes = resolution if isinstance(resolution, tuple) else (resolution or 10,) * 2
    grid = ds.terrio.transform()
    assert (grid.a, -grid.e) == sizes
    assert (grid.c / grid.a).is_integer() and (grid.f / grid.e).is_integer()
    for j, band in enumerate(("red", "nir")):
        for k, item in enumerate(pyramids):
            path = item["assets"][band]["href"]
            level = LEVELS[resolution][j]
            if item["id"] == "c" or resampling == "sum":
                level = None
            elif (item["id"], band, resolution) == ("b", "red", 90):
                level = 2  # it alone has one of 80 m
            expected = np.zeros((ds.sizes["y"], ds.sizes["x"]), "uint16")
            with rio.open(path, **({} if level is None else {"overview_level": level})) as src:
                reproject(
                    src.read(1),
                    expected,
                    src_transform=src.transform,
                    src_crs=src.crs,
                    src_nodata=0,
                    dst_transform=grid,
                    dst_crs=ds.terrio.crs,
                    dst_nodata=0,
                    resampling=Resampling[resampling],
                )
            assert (expected != 0).sum() > 100
            np.testing.assert_array_equal(ds[band][k], expected, f"{item['id']} {band}")
    small = txr.open_stac(
        pyramids, ["nir", "red"], resolution=resolution, chunks={"y": 64, "x": 64}, **kw
    )
    xr.testing.assert_identical(small.compute(), ds.compute())
    masked = txr.open_stac(pyramids, ["nir", "red"], resolution=resolution, masked=True, **kw)
    for band in ("red", "nir"):
        values = ds[band].where(ds[band] != 0).astype("float32")
        np.testing.assert_array_equal(masked[band], values, band)


def test_a_day_at_a_coarser_resolution_starts_with_its_items_in_the_cubes_crs(pyramids):
    pyramids = copy.deepcopy(pyramids)
    for k, item in enumerate(pyramids):  # z first in time
        item["properties"]["datetime"] = f"2023-07-01T10:30:0{(k + 1) % 4}Z"
    kw = dict(dst_crs="EPSG:32631", resolution=40)
    items = txr.open_stac(pyramids, ["red"], **kw).red.compute()
    assert list(items.id.values) == ["z", "a", "b", "c"]
    # The grid does not depend on the items' order.
    day = txr.open_stac(pyramids[::-1], ["red"], merge_days=True, **kw).red
    expected = np.zeros(items.shape[1:], "uint16")
    for k in (1, 2, 3, 0):  # z, in the other zone, last
        expected = np.where(expected == 0, items[k], expected)
    np.testing.assert_array_equal(day[0], expected)


def test_without_an_area_a_coarser_cube_covers_the_items_to_whole_pixels(pyramids):
    ds = txr.open_stac(pyramids[:1], ["red"], resolution=20)
    assert (ds.sizes["x"], ds.sizes["y"]) == (102, 102)
    # 500,000 to 502,040 m and 4,600,000 to 4,597,960 m: from pixel 5,555 and to row 51,112.
    ds = txr.open_stac(pyramids[:1], ["red"], resolution=90)
    assert (ds.sizes["x"], ds.sizes["y"]) == (24, 24)
    assert ds.terrio.bounds() == (499950, 4597920, 502110, 4600080)


def test_a_coarser_resolution_needs_dst_crs_for_several_crss(pyramids):
    with pytest.raises(ValueError, match="pass dst_crs"):
        txr.open_stac(pyramids, ["red"], resolution=20)


def test_bands_of_larger_pixels_are_enlarged_to_the_finest_ones(pyramids):
    red = txr.open_stac(pyramids[:1], ["red"])
    nir = txr.open_stac(pyramids[:1], ["nir"]).nir
    ds = txr.open_stac(pyramids[:1], ["nir", "red"])
    xr.testing.assert_identical(ds.red.compute(), red.red.compute())
    assert ds.terrio.transform() == red.terrio.transform()
    # Each 20 m pixel is four of 10 m.
    np.testing.assert_array_equal(ds.nir, nir.values.repeat(2, axis=1).repeat(2, axis=2))
    xr.testing.assert_identical(
        txr.open_stac(pyramids[:1], ["nir", "red"], resolution=10).compute(), ds.compute()
    )


@pytest.mark.parametrize("resolution", [None, 5, 40])
@pytest.mark.parametrize("merge_days", [False, True])
def test_each_band_has_its_own_resampling(pyramids, resolution, merge_days):
    def cube(resampling):
        kw = dict(dst_crs="EPSG:32631", resolution=resolution, merge_days=merge_days)
        return txr.open_stac(pyramids, ["red", "nir"], resampling=resampling, **kw).compute()

    nearest, average, cubic = cube("nearest"), cube("average"), cube("cubic")
    assert not nearest.nir.equals(average.nir) and not nearest.red.equals(cubic.red)
    for resampling, red, nir in (
        ({"nir": "average"}, nearest, average),
        ({"*": "cubic", "nir": "nearest"}, cubic, nearest),
        ({"red": rio.enums.Resampling.cubic, "nir": "average", "*": "max"}, cubic, average),
        ({}, nearest, nearest),
    ):
        ds = cube(resampling)
        xr.testing.assert_identical(ds.red, red.red)
        xr.testing.assert_identical(ds.nir, nir.nir)


@pytest.mark.parametrize("merge_days", [False, True])
@pytest.mark.parametrize("masked", [False, True])
@pytest.mark.parametrize("chunks", [-1, 101])
@pytest.mark.parametrize("down, across", [(2, 2), (3, 1), (1, 4)])
def test_nearest_copies_pixels_that_are_whole_numbers_of_the_cubes(
    pyramids, monkeypatch, down, across, chunks, masked, merge_days
):
    items = copy.deepcopy(pyramids[:3])  # they overlap
    if merge_days:
        for k, item in enumerate(items):
            item["properties"]["datetime"] = f"2023-07-01T10:30:0{k}Z"
    kw = dict(masked=masked, merge_days=merge_days)
    cube = txr.open_stac(items, ["red"], **kw).compute()
    t = cube.terrio.transform()
    fine = rio.Affine(t.a / across, 0, t.c, 0, t.e / down, t.f)
    like = _grid("EPSG:32631", fine, cube.sizes["y"] * down, cube.sizes["x"] * across)
    part = dict(y=slice(5, -4), x=slice(3, -7))  # across pixels of the files

    def no_warp(**_):
        raise AssertionError("warped")

    monkeypatch.setattr(txr._stac._terrio, "RegionWarp", no_warp)
    ds = txr.open_stac(
        items, ["red"], like=like.isel(part), chunks={"y": chunks, "x": chunks}, **kw
    )
    assert ds.sizes["time"] == (1 if merge_days else 3)
    expected = cube.red.values.repeat(down, axis=1).repeat(across, axis=2)
    np.testing.assert_array_equal(ds.red, expected[:, part["y"], part["x"]])


@pytest.mark.parametrize("off", [-1e-3, -1e-4, 1e-4, 1e-3])
def test_pixels_copied_to_a_grid_slightly_off_are_not_shifted(pyramids, off):
    cube = txr.open_stac(pyramids[:1], ["red"]).compute()
    t = cube.terrio.transform()
    fine = rio.Affine(t.a / 2, 0, t.c + off, 0, t.e / 2, t.f + off)
    like = _grid("EPSG:32631", fine, cube.sizes["y"] * 2, cube.sizes["x"] * 2)
    ds = txr.open_stac(pyramids[:1], ["red"], like=like)
    np.testing.assert_array_equal(ds.red, cube.red.values.repeat(2, axis=1).repeat(2, axis=2))


# No float32 is either value. NumPy 1 refuses to write the second one to a file.
@pytest.mark.parametrize(
    "nodata, from_item", [(-9999.9, False), (-9999.9, True), (-3.40282346638529e38, True)]
)
@pytest.mark.parametrize("resampling", ["nearest", "bilinear"])
def test_a_nodata_the_data_type_rounds_masks_resampled_pixels(
    tmp_path, nodata, resampling, from_item
):
    grid = Affine(20.0, 0.0, X0, 0.0, -20.0, Y0)
    path = tmp_path / "a_red.tif"
    pixels = np.arange(1, 2501, dtype="float32").reshape(50, 50)
    pixels[10:20, 10:20] = nodata
    profile = dict(driver="GTiff", width=50, height=50, count=1, dtype="float32", transform=grid)
    with rio.open(
        path, "w", crs="EPSG:32631", nodata=None if from_item else nodata, **profile
    ) as dst:
        dst.write(pixels, 1)
    item = _item("a", "2023-07-01T10:30:00Z", lambda n, b: str(path), grid, size=50)
    item["assets"]["red"]["raster:bands"] = [{"nodata": nodata}] if from_item else []
    # Between the file's pixels: none is copied.
    like = _grid("EPSG:32631", Affine(8.0, 0.0, X0, 0.0, -8.0, Y0), 125, 125)
    ds = txr.open_stac([item], ["red"], like=like, masked=True, resampling=resampling)
    assert int(ds.red.isnull().sum()) == 25 * 25
    assert float(ds.red.min()) >= 1


def test_a_resampling_of_a_band_not_read_is_an_error(pyramids):
    with pytest.raises(ValueError, match=r"assets that are not read: \['scl'\]"):
        txr.open_stac(pyramids[:1], ["red", "nir"], resampling={"scl": "nearest"})
    with pytest.raises(ValueError, match="'gauss' is not supported"):
        txr.open_stac(pyramids[:1], ["red"], resampling={"red": "gauss"})


def _grid(crs, transform, height, width):
    da = xr.DataArray(
        np.zeros((height, width), "uint8"),
        dims=("y", "x"),
        coords={
            "y": transform.f + transform.e * (np.arange(height) + 0.5),
            "x": transform.c + transform.a * (np.arange(width) + 0.5),
        },
    )
    return da.terrio.write_crs(crs)


# Per grid: its CRS, transform, shape, and the levels `red` and `nir` are read from. The last ones
# are in a CRS that no item is in.
GRIDS = {
    "the lattice": ("EPSG:32631", (10, 0, X0 + 400, 0, -10, Y0 - 250), (165, 220), (None, None)),
    "between pixels": ("EPSG:32631", (10, 0, X0 + 403, 0, -10, Y0 - 254), (165, 220), (None, None)),
    "upwards": ("EPSG:32631", (10, 0, X0 + 400, 0, 10, Y0 - 1900), (165, 220), (None, None)),
    "coarser": ("EPSG:32631", (40, 0, X0 + 403, 0, -40, Y0 - 254), (41, 55), (1, 0)),
    "next zone": ("EPSG:32632", (10, 0, 2600, 0, -10, 4616000), (200, 260), (None, None)),
    "EPSG:3035": ("EPSG:3035", (12, 0, 3735900, 0, -12, 2076800), (180, 210), (None, None)),
    "degrees": ("EPSG:4326", (1e-4, 0, 3.004, 0, -1e-4, 41.548), (180, 260), (None, None)),
}


@pytest.mark.parametrize("name", GRIDS)
@pytest.mark.parametrize("resampling", ["nearest", "bilinear", "average"])
def test_a_cube_takes_the_grid_of_another_array(pyramids, name, resampling):
    from terrio.rio.warp import Resampling, reproject

    crs, transform, shape, levels = GRIDS[name]
    transform = Affine(*map(float, transform))
    like = _grid(crs, transform, *shape)
    ds = txr.open_stac(pyramids, ["red", "nir"], like=like, resampling=resampling, chunks=-1)
    xr.align(ds, like, join="exact")
    assert ds.terrio.crs == like.terrio.crs
    assert ds.terrio.transform().almost_equals(transform, 1e-6)
    seen = 0
    for j, band in enumerate(("red", "nir")):
        for k, when in enumerate(ds.id.values):
            level = levels[j] if when != "c" else None
            path = next(i for i in pyramids if i["id"] == when)["assets"][band]["href"]
            expected = np.zeros(shape, "uint16")
            with rio.open(path, **({} if level is None else {"overview_level": level})) as src:
                reproject(
                    src.read(1),
                    expected,
                    src_transform=src.transform,
                    src_crs=src.crs,
                    src_nodata=0,
                    dst_transform=ds.terrio.transform(),
                    dst_crs=crs,
                    dst_nodata=0,
                    resampling=Resampling[resampling],
                )
            seen += (expected != 0).sum()
            np.testing.assert_array_equal(ds[band][k], expected, f"{when} {band}")
    assert seen > 1000
    small = txr.open_stac(
        pyramids, ["red", "nir"], like=like, resampling=resampling, chunks={"y": 64, "x": 64}
    )
    xr.testing.assert_identical(small.compute(), ds.compute())


def test_a_cube_like_a_part_of_another_is_that_part(pyramids):
    ds = txr.open_stac(pyramids, ["red", "nir"], dst_crs="EPSG:32631")
    part = ds.isel(x=slice(30, 150), y=slice(20, 99))
    again = txr.open_stac(pyramids[:3], ["red", "nir"], like=part).compute()
    expected = part.sel(time=again.time).compute()
    for band in ("red", "nir"):
        np.testing.assert_array_equal(again[band], expected[band])
    xr.align(again, part.red.isel(time=0), join="exact", exclude=["time"])


@pytest.mark.parametrize("columns", [slice(5, 6), slice(5, 60, 3), slice(59, 5, -1)])
@pytest.mark.parametrize("rows", [slice(7, 8), slice(10, 30, 2), slice(None, None, -1)])
def test_each_pixel_is_the_one_at_its_coordinates(pyramids, columns, rows):
    # Of the item without overviews: a coarser grid would take their averages.
    cube = txr.open_stac(pyramids[2:3], ["red"]).compute()
    part = cube.isel(x=columns, y=rows)
    ds = txr.open_stac(pyramids[2:3], ["red"], like=part)
    np.testing.assert_array_equal(ds.red, part.red)
    xr.align(ds, part, join="exact")


def test_a_grid_of_uneven_coordinates_is_an_error(pyramids):
    like = txr.open_stac(pyramids[:1], ["red"]).red.isel(time=0)
    nowhere = like.assign_coords(x=np.full(like.sizes["x"], np.nan))
    for uneven in (like.isel(x=[0, 1, 3]), like.isel(y=[4, 4, 4]), nowhere):
        with pytest.raises(ValueError, match="like needs evenly spaced x and y coordinates"):
            txr.open_stac(pyramids[:1], ["red"], like=uneven)
    rounded = like.assign_coords(x=like.x.astype("float32"), y=like.y.astype("float32"))
    np.testing.assert_array_equal(txr.open_stac(pyramids[:1], ["red"], like=rounded).red[0], like)


def test_a_day_like_another_cube(pyramids):
    pyramids = copy.deepcopy(pyramids)
    for k, item in enumerate(pyramids):
        item["properties"]["datetime"] = f"2023-07-01T10:30:0{k}Z"
    crs, transform, shape, _ = GRIDS["EPSG:3035"]
    like = _grid(crs, Affine(*map(float, transform)), *shape)
    items = txr.open_stac(pyramids, ["red"], like=like).red.compute()
    day = txr.open_stac(pyramids, ["red"], like=like, merge_days=True, masked=True).red
    expected = np.zeros(shape, "uint16")
    for step in items:
        expected = np.where(expected == 0, step, expected)
    np.testing.assert_array_equal(day[0].fillna(0), expected)


def test_a_grid_that_cannot_be_taken_is_an_error(pyramids):
    like = _grid("EPSG:32631", Affine(10.0, 0.0, X0, 0.0, -10.0, Y0), 20, 30)
    for other in (
        {"geometry": (X0, Y0 - 100, X0 + 100, Y0)},
        {"crs": "EPSG:32631"},
        {"dst_crs": "EPSG:32631"},
        {"resolution": 10},
    ):
        with pytest.raises(ValueError, match="like sets the grid"):
            txr.open_stac(pyramids, ["red"], like=like, **other)
    with pytest.raises(ValueError, match="like has no CRS"):
        txr.open_stac(
            pyramids,
            ["red"],
            like=xr.DataArray(like.values, like.coords, like.dims).drop_vars("spatial_ref"),
        )
    with pytest.raises(ValueError, match="like needs x and y coordinates"):
        txr.open_stac(pyramids, ["red"], like=like.drop_vars(["x", "y"]))
    with pytest.raises(NoDataInBounds):
        txr.open_stac(pyramids, ["red"], like=like.assign_coords(x=like.x + 1e6))
    # The pixel size of a single row or column is only known from a written transform.
    whole = txr.open_stac(pyramids, ["red"], like=like).red
    for part in ({"x": slice(5, 6)}, {"y": slice(5, 6)}, {"x": slice(5, 6), "y": slice(5, 6)}):
        with pytest.raises(ValueError, match="like is one pixel wide or high"):
            txr.open_stac(pyramids, ["red"], like=like.isel(part))
        written = like.terrio.write_transform(like.terrio.transform()).isel(part)
        ds = txr.open_stac(pyramids[:1], ["red"], like=written)
        np.testing.assert_array_equal(ds.red, whole.sel(time=ds.time).isel(part))


def test_a_band_alone_is_enlarged_to_a_finer_resolution(pyramids):
    nir = txr.open_stac(pyramids[:1], ["nir"])
    ds = txr.open_stac(pyramids[:1], ["nir"], resolution=10)
    assert ds.terrio.bounds() == nir.terrio.bounds()
    np.testing.assert_array_equal(ds.nir, nir.nir.values.repeat(2, axis=1).repeat(2, axis=2))


def test_a_day_merges_bands_of_two_pixel_sizes(pyramids):
    pyramids = copy.deepcopy(pyramids)
    for k, item in enumerate(pyramids):
        item["properties"]["datetime"] = f"2023-07-01T10:30:0{k}Z"
    kw = dict(dst_crs="EPSG:32631")
    items = txr.open_stac(pyramids, ["red", "nir"], **kw).compute()
    day = txr.open_stac(pyramids, ["red", "nir"], merge_days=True, **kw)
    for band in ("red", "nir"):
        expected = np.zeros(items.red.shape[1:], "uint16")
        for step in items[band]:
            expected = np.where(expected == 0, step, expected)
        np.testing.assert_array_equal(day[band][0], expected, band)


def test_the_finest_pixels_set_the_grid_when_the_area_has_no_item_in_dst_crs(pyramids):
    # Only `z`, in the other zone, is there: the cube takes the lattice of one the area misses.
    cube = [{**item, "bbox": [20.0, 41.5, 20.4, 41.9]} for item in pyramids[:3]] + pyramids[3:]
    kw = dict(geometry=(X0 + 900, Y0 - 1500, X0 + 1500, Y0 - 900), crs="EPSG:32631")
    for resolution, size in ((None, 10), (5, 5), (20, 20)):
        ds = txr.open_stac(cube, ["nir", "red"], dst_crs="EPSG:32631", resolution=resolution, **kw)
        assert ds.terrio.resolution() == (size, -size)
        assert ds.red.all() and ds.nir.all()


@pytest.mark.parametrize("pixel, span", [(20, 2 * TILE), (15, TILE * 3 // 2)])
def test_chunks_follow_the_tiles_of_an_enlarged_band(tmp_path, pixel, span):
    import dask

    red, grid, size = _transform(0, 0), _transform(0, 0, size=float(pixel)), SIZE * 10 // pixel
    item = _item("a", "2023-07-01T10:30:00Z", lambda n, b: str(tmp_path / f"{b}.tif"), red)
    _write(tmp_path / "red.tif", 1, red)
    _write(tmp_path / "nir.tif", 2, grid, size=size)
    item["assets"]["nir"].update({"proj:transform": list(grid)[:6], "proj:shape": [size, size]})
    with pytest.warns(UserWarning, match=f"tiles of {span} x {span}"):
        txr.open_stac([item], ["red", "nir"], chunks={"y": TILE, "x": TILE})
    # From pixel 20 of the cube: a short first chunk, then whole tiles.
    area = (X0 + 200, Y0 - 1900, X0 + 1900, Y0 - 200)
    with dask.config.set({"array.chunk-size": 2 * span**2}):
        nir = txr.open_stac([item], ["red", "nir"], geometry=area, crs="EPSG:32631").nir
    for sizes in nir.chunks[1:]:
        assert len(sizes) > 1 and all((20 + e) % span == 0 for e in np.cumsum(sizes)[:-1]), sizes


def test_a_rotated_item_is_an_error_at_a_coarser_resolution_too(items):
    grid = Affine(10.0, 1.0, X0, 1.0, -10.0, Y0)
    items[0]["properties"]["proj:transform"] = list(grid)[:6]
    with pytest.raises(ValueError, match="item 'a', asset 'red' has a rotated grid"):
        txr.open_stac(items, ["red"], resolution=30)
