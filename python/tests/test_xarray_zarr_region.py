"""`to_raster(region=...)` into an existing Zarr store, as xarray's `to_zarr(region=...)` does.

Each case writes a store, then a region of it, and reads the result back with terrio and with
zarr-python: it must be the array of the store with the region replaced.
"""

import os

import numpy as np
import pytest

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")
zarr = pytest.importorskip("zarr")

import terrio  # noqa: E402
import terrio.xarray as txr  # noqa: E402,F401
from terrio import _terrio  # noqa: E402
from terrio.rio.errors import RasterioIOError  # noqa: E402

HEIGHT, WIDTH = 20, 30


def _array(bands, dtype, nodata, *, seed=0, flip_y=False):
    """A georeferenced array of `bands` (None for a 2-D one), HEIGHT by WIDTH."""
    rng = np.random.default_rng(seed)
    ys = 4100000.0 - 30.0 * (np.arange(HEIGHT) + 0.5)
    xs = 500000.0 + 30.0 * (np.arange(WIDTH) + 0.5)
    if flip_y:
        ys = ys[::-1]
    shape = (HEIGHT, WIDTH) if bands is None else (bands, HEIGHT, WIDTH)
    dims = ("y", "x") if bands is None else ("band", "y", "x")
    coords = (
        {"y": ys, "x": xs} if bands is None else {"band": np.arange(1, bands + 1), "y": ys, "x": xs}
    )
    values = rng.integers(1, 100, shape).astype(dtype)
    da = xr.DataArray(values, dims=dims, coords=coords, name="data").terrio.write_crs("EPSG:32631")
    return da if nodata is None else da.terrio.write_nodata(nodata)


def _read_terrio(path):
    with terrio.rio.open(path) as src:
        out = src.read()
    return out


def _read_zarr(path):
    group = zarr.open_group(path, mode="r")
    return np.asarray(group[os.path.basename(path)[: -len(".zarr")]][...])


def _north_up(da):
    """The pixels of `da` as the store holds them: bands, rows north to south."""
    values = np.asarray(da.values)
    values = values[np.newaxis] if values.ndim == 2 else values
    return values[:, ::-1] if da.y[0] < da.y[-1] else values


# bands, dtype, nodata, store options, rows and columns of a chunk (or shard)
STORES = [
    (None, "uint16", 0, {"blocksize": "8,8"}, (8, 8)),
    (3, "float32", float("nan"), {"blocksize": "1,8,8", "compress": "zstd"}, (8, 8)),
    (None, "int16", -1, {"blocksize": "4,16", "format": "ZARR_V3", "compress": "gzip"}, (4, 16)),
    (2, "uint8", None, {"blocksize": "2,10,10", "format": "ZARR_V3", "compress": "zstd"}, (10, 10)),
    (None, "float64", -9999.0, {"blocksize": "8,8", "compress": "zlib"}, (8, 8)),
    (None, "uint32", 5, {"blocksize": "8,8", "compress": "lz4"}, (8, 8)),
    (
        3,
        "int32",
        0,
        {"blocksize": "1,10,10", "format": "ZARR_V3", "shard_size": "1,20,20"},
        (20, 20),
    ),
    (
        None,
        "float32",
        float("nan"),
        {"blocksize": "8,8", "format": "ZARR_V3", "shard_size": "16,16"},
        (16, 16),
    ),
    (None, "uint8", 0, {"blocksize": "8,8", "georeferencing_convention": "CF"}, (8, 8)),
]


def _regions(ur, uc):
    """Rows and columns of regions of whole chunks: the start, the next, the end (ragged), all."""
    last_r, last_c = (HEIGHT - 1) // ur * ur, (WIDTH - 1) // uc * uc
    regions = [
        (slice(0, ur), slice(0, uc)),
        (slice(ur, min(2 * ur, HEIGHT)), slice(uc, min(2 * uc, WIDTH))),
        (slice(last_r, HEIGHT), slice(last_c, WIDTH)),
        (slice(0, HEIGHT), slice(0, WIDTH)),
    ]
    return [(r, c) for r, c in regions if r.start < HEIGHT and c.start < WIDTH]


@pytest.mark.parametrize("bands,dtype,nodata,options,unit", STORES)
@pytest.mark.parametrize("lazy", [False, True], ids=["numpy", "dask"])
def test_a_region_replaces_the_chunks_it_covers_and_leaves_the_rest(
    tmp_path, bands, dtype, nodata, options, unit, lazy
):
    base = _array(bands, dtype, nodata)
    expected = _north_up(base).copy()
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, **options)
    assert _read_terrio(path).shape == expected.shape
    for k, (rows, cols) in enumerate(_regions(*unit)):
        part = _array(bands, dtype, nodata, seed=k + 1).isel(y=rows, x=cols)
        # The region's pixels, on the grid of the base (its coordinates are those of the store).
        part = part.assign_coords(y=base.y[rows], x=base.x[cols])
        part = part.chunk({"y": 5, "x": 7}) if lazy else part
        region = {"y": rows, "x": cols}
        if bands is not None:
            region["band"] = slice(0, bands)
        part.terrio.to_raster(path, region=region)
        expected[:, rows, cols] = _north_up(part)
        got_terrio, got_zarr = _read_terrio(path), _read_zarr(path)
        got_zarr = got_zarr[np.newaxis] if got_zarr.ndim == 2 else got_zarr
        np.testing.assert_array_equal(got_terrio, expected)
        np.testing.assert_array_equal(got_zarr, expected)


def test_auto_and_left_out_dimensions_give_the_region_of_the_arrays_grid(tmp_path):
    base = _array(3, "uint16", 0)
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, blocksize="1,8,8")
    expected = _north_up(base).copy()
    part = _array(3, "uint16", 0, seed=9).isel(y=slice(8, 16), x=slice(16, 30))
    part = part.assign_coords(y=base.y[8:16], x=base.x[16:30])
    # The bands are left out: the whole dimension.
    part.terrio.to_raster(path, region={"y": slice(8, 16), "x": slice(16, None)})
    expected[:, 8:16, 16:30] = _north_up(part)
    np.testing.assert_array_equal(_read_terrio(path), expected)
    other = part.copy(data=part.values + 1)
    other.terrio.to_raster(path, region="auto")
    expected[:, 8:16, 16:30] = _north_up(other)
    np.testing.assert_array_equal(_read_terrio(path), expected)
    # One band of the store: written when its bands are given.
    one = other.isel(band=slice(1, 2))
    one.terrio.to_raster(path, region={"band": slice(1, 2), "y": slice(8, 16), "x": slice(16, 30)})
    expected[1:2, 8:16, 16:30] = _north_up(one)
    np.testing.assert_array_equal(_read_terrio(path), expected)


def test_a_south_up_array_goes_to_the_rows_it_covers(tmp_path):
    base = _array(None, "float32", float("nan"), flip_y=True)
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, blocksize="8,8")
    expected = _north_up(base).copy()
    # Rows 8 to 16 of the store (north-up) are rows 4 to 12 of the array (south-up).
    part = _array(None, "float32", float("nan"), seed=4, flip_y=True).isel(
        y=slice(4, 12), x=slice(0, 16)
    )
    part = part.assign_coords(y=base.y[4:12], x=base.x[0:16])
    part.chunk({"y": 4, "x": 9}).terrio.to_raster(
        path, region={"y": slice(8, 16), "x": slice(0, 16)}
    )
    expected[:, 8:16, 0:16] = _north_up(part)
    np.testing.assert_array_equal(_read_terrio(path), expected)


def test_a_store_written_by_xarray_takes_a_region(tmp_path):
    base = _array(None, "float32", float("nan"))
    path = str(tmp_path / "x.zarr")
    ds = base.to_dataset(name="data")
    ds["data"].attrs["grid_mapping"] = "spatial_ref"
    ds["data"].encoding = {"chunks": (8, 8)}
    ds.to_zarr(path)
    part = _array(None, "float32", float("nan"), seed=3).isel(y=slice(8, 16), x=slice(8, 24))
    part = part.assign_coords(y=base.y[8:16], x=base.x[8:24])
    part.chunk({"y": 4, "x": 8}).terrio.to_raster(path, region="auto")
    expected = base.values.copy()
    expected[8:16, 8:24] = part.values
    with xr.open_zarr(path, decode_coords="all") as got:
        np.testing.assert_array_equal(got["data"].values, expected)
        assert got["data"].terrio.crs == base.terrio.crs
    np.testing.assert_array_equal(_read_terrio(path)[0], expected)


def test_a_delayed_region_write_runs_when_computed(tmp_path):
    base = _array(None, "uint16", 0)
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, blocksize="8,8")
    part = (
        _array(None, "uint16", 0, seed=2)
        .isel(y=slice(0, 8), x=slice(0, 8))
        .assign_coords(y=base.y[:8], x=base.x[:8])
    )
    delayed = part.chunk({"y": 4, "x": 4}).terrio.to_raster(path, region="auto", compute=False)
    np.testing.assert_array_equal(_read_terrio(path)[0], _north_up(base)[0])
    delayed.compute()
    expected = _north_up(base)[0].copy()
    expected[:8, :8] = part.values
    np.testing.assert_array_equal(_read_terrio(path)[0], expected)


def test_a_computation_that_fails_leaves_a_store_that_reads(tmp_path):
    import dask.array as dka

    base = _array(None, "uint16", 0)
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, blocksize="8,8")
    old = _north_up(base)[0]

    def fail_late(block, block_info=None):
        if block_info[None]["array-location"][0][0] >= 8:
            raise RuntimeError("a block that cannot be computed")
        return block + 1

    part = base.isel(y=slice(0, 16)).assign_coords(y=base.y[:16])
    data = dka.map_blocks(fail_late, part.chunk({"y": 8, "x": 30}).data, dtype=np.uint16)
    with pytest.raises(RuntimeError, match="cannot be computed"):
        part.copy(data=data).terrio.to_raster(path, region="auto")
    got = _read_terrio(path)[0]
    # Each block of 8 rows is as it was or as written, and the rest is as it was.
    for rows in (slice(0, 8), slice(8, 16)):
        assert np.array_equal(got[rows], old[rows]) or np.array_equal(got[rows], old[rows] + 1)
    np.testing.assert_array_equal(got[16:], old[16:])


def test_a_group_of_several_rasters_is_written_by_the_path_of_one(tmp_path):
    base = _array(None, "float32", float("nan"))
    path = str(tmp_path / "g.zarr")
    ds = xr.Dataset({"temp": base, "precip": base + 1})
    for var in ds.data_vars:
        ds[var].attrs["grid_mapping"] = "spatial_ref"
        ds[var].encoding = {"chunks": (8, 8)}
    ds.to_zarr(path)
    part = (base.isel(y=slice(0, 8), x=slice(0, 8)) + 100).astype("float32")
    with pytest.raises(terrio.errors.UnsupportedError, match="several arrays"):
        part.terrio.to_raster(path, region="auto")
    part.terrio.to_raster(path + "/precip", region="auto", driver="Zarr")
    with xr.open_zarr(path) as got:
        np.testing.assert_array_equal(got["temp"].values, base.values)
        expected = (base + 1).values
        expected[:8, :8] = part.values
        np.testing.assert_array_equal(got["precip"].values, expected)


def test_an_array_scaled_otherwise_than_the_store_is_refused(tmp_path):
    base = _array(None, "int16", -1)
    path = str(tmp_path / "x.zarr")
    ds = base.to_dataset(name="data")
    ds["data"].attrs.update(grid_mapping="spatial_ref", scale_factor=0.1)
    ds["data"].encoding = {"chunks": (8, 8)}
    ds.to_zarr(path)
    part = _part(dtype="int16", nodata=-1).copy()
    part.attrs["scale_factor"] = 0.5
    with pytest.raises(ValueError, match="scale_factor"):
        part.terrio.to_raster(path, region="auto")
    part.attrs["scale_factor"] = 0.1
    part.terrio.to_raster(path, region="auto")


def _refused(tmp_path, part, region, match, **kw):
    path = str(tmp_path / "s.zarr")
    base = _array(None, "uint16", 0)
    if not os.path.exists(path):
        base.terrio.to_raster(path, blocksize="8,8", **kw)
    before = _read_terrio(path)
    with pytest.raises((ValueError, terrio.errors.UnsupportedError), match=match):
        part.terrio.to_raster(path, region=region)
    np.testing.assert_array_equal(_read_terrio(path), before)


def _part(rows=None, cols=None, dtype="uint16", nodata=0):
    rows, cols = rows or slice(0, 8), cols or slice(0, 8)
    base = _array(None, "uint16", 0)
    part = (
        _array(None, dtype, nodata)
        .isel(y=rows, x=cols)
        .assign_coords(y=base.y[rows], x=base.x[cols])
    )
    return part


@pytest.mark.parametrize(
    "rows,cols,region,match",
    [
        (slice(4, 12), slice(0, 8), {"y": slice(4, 12), "x": slice(0, 8)}, "whole chunks of 8"),
        (slice(0, 8), slice(0, 12), {"y": slice(0, 8), "x": slice(0, 12)}, "whole chunks of 8"),
        (slice(0, 8), slice(0, 8), {"y": slice(0, 9), "x": slice(0, 8)}, "not the array's 8"),
        (
            slice(8, 16),
            slice(0, 8),
            {"y": slice(16, 24), "x": slice(0, 8)},
            "not the array's 8 within the store's 20",
        ),
        (slice(0, 8), slice(0, 8), {"y": slice(0, 8, 2), "x": slice(0, 8)}, "step of 1"),
        (slice(0, 8), slice(0, 8), {"y": slice(0, 8)}, "not the array's 8 within the store's 30"),
        (slice(0, 8), slice(0, 8), {"z": slice(0, 8)}, "dict of dimensions"),
        (slice(0, 8), slice(0, 8), "nearest", "dict of dimensions"),
        (slice(0, 8), slice(0, 8), {"y": slice(8, 16), "x": slice(0, 8)}, "grid"),
    ],
)
def test_a_region_that_is_not_whole_chunks_or_not_the_arrays_is_refused(
    tmp_path, rows, cols, region, match
):
    _refused(tmp_path, _part(rows, cols), region, match)


def test_an_array_that_is_not_the_stores_kind_is_refused(tmp_path):
    region = {"y": slice(0, 8), "x": slice(0, 8)}
    _refused(tmp_path, _part(dtype="float32"), region, "holds uint16")
    _refused(tmp_path, _part(nodata=7), region, "nodata")
    _refused(tmp_path, _part().terrio.write_crs("EPSG:32632"), region, "CRS")


def test_a_cast_to_the_stores_type_is_accepted(tmp_path):
    base = _array(None, "uint16", 0)
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, blocksize="8,8")
    part = _part(dtype="float32")
    part.terrio.to_raster(path, region={"y": slice(0, 8), "x": slice(0, 8)}, dtype="uint16")
    np.testing.assert_array_equal(_read_terrio(path)[0, :8, :8], part.values.astype("uint16"))


def test_a_store_that_cannot_take_blocks_is_refused_and_left_alone(tmp_path):
    region = {"y": slice(0, 8), "x": slice(0, 8)}
    part = _part()
    missing = str(tmp_path / "missing.zarr")
    with pytest.raises(RasterioIOError, match="missing.zarr"):
        part.terrio.to_raster(missing, region=region)
    assert not os.path.exists(missing)
    _refused(tmp_path, part, region, "overviews", overview_levels="2")
    other = tmp_path / "blosc"
    other.mkdir()
    blosc = str(other / "b.zarr")
    _array(None, "uint16", 0).terrio.to_raster(blosc, blocksize="8,8", compress="blosc")
    with pytest.raises(terrio.errors.UnsupportedError, match="compressed other than"):
        part.terrio.to_raster(blosc, region=region)
    tif = str(other / "a.tif")
    _array(None, "uint16", 0).terrio.to_raster(tif)
    with pytest.raises(ValueError, match="existing Zarr store"):
        part.terrio.to_raster(tif, region=region)
    with pytest.raises(ValueError, match="on this machine"):
        part.terrio.to_raster("s3://bucket/s.zarr", region=region)
    with pytest.raises(ValueError, match="pixels only"):
        part.terrio.to_raster(blosc, region=region, compress="zstd")


def test_a_store_that_existed_is_never_removed(tmp_path):
    path = str(tmp_path / "s.zarr")
    _array(None, "uint16", 0).terrio.to_raster(path, blocksize="8,8")
    writer = _terrio.ZarrWriter.open(path)
    with pytest.raises(terrio.errors.TerrioError, match="existed before"):
        writer.remove()
    assert os.path.isdir(path)


@pytest.mark.parametrize("version", ["ZARR_V2", "ZARR_V3"])
def test_a_store_without_attributes_takes_a_region(tmp_path, version):
    import json

    base = _array(None, "uint16", 0).drop_vars("spatial_ref")
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, blocksize="8,8", format=version)
    meta = tmp_path / "s.zarr" / "s" / ("zarr.json" if version == "ZARR_V3" else ".zattrs")
    # Optional in Zarr v3: a store whose array document has no attributes.
    if version == "ZARR_V3":
        document = json.loads(meta.read_text())
        document.pop("attributes")
        meta.write_text(json.dumps(document))
    else:
        meta.unlink()
    part = (base.isel(y=slice(0, 8), x=slice(0, 8)) + 1).astype("uint16")
    part.terrio.to_raster(path, region="auto")
    expected = _north_up(base)[0].copy()
    expected[:8, :8] = part.values
    np.testing.assert_array_equal(_read_terrio(path)[0], expected)
