"""`to_raster(region=...)` into an existing Zarr store, as xarray's `to_zarr(region=...)` does.

Each case writes a store, then a region of it, and reads the result back with terrio and with
zarr-python: it must be the array of the store with the region replaced.
"""

import json
import os
import tempfile

import numpy as np
import pytest
from packaging.version import Version

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")
zarr = pytest.importorskip("zarr")

import terrio  # noqa: E402
import terrio.xarray as txr  # noqa: E402,F401
from terrio import _terrio  # noqa: E402
from terrio.rio.errors import RasterioIOError  # noqa: E402

HEIGHT, WIDTH = 20, 30


def _symlinks_work():
    """Whether this platform lets the tests make symbolic links (Windows may not)."""
    with tempfile.TemporaryDirectory() as folder:
        try:
            os.symlink(folder, os.path.join(folder, "link"), target_is_directory=True)
        except (OSError, NotImplementedError):
            return False
    return True


needs_symlinks = pytest.mark.skipif(not _symlinks_work(), reason="no symbolic links here")

# xarray writes Zarr stores with zarr-python 3 from release 2025.1 on.
xarray_writes_zarr3 = pytest.mark.skipif(
    Version(xr.__version__) < Version("2025.1"), reason="xarray before 2025.1 needs zarr-python 2"
)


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


@xarray_writes_zarr3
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


def test_a_block_still_computing_when_a_write_fails_does_not_overwrite_a_retry(tmp_path):
    import time

    import dask
    import dask.array as dka

    base = _array(None, "uint16", 0)
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, blocksize="8,8")

    def fail_first(block, block_info=None):
        if block_info[None]["array-location"][0][0] == 0:
            raise RuntimeError("a block that cannot be computed")
        time.sleep(0.5)  # still computing when the write fails
        return np.full_like(block, 500)

    data = dka.map_blocks(fail_first, base.chunk({"y": 8, "x": 30}).data, dtype=np.uint16)
    with dask.config.set(scheduler="threads", num_workers=4):
        with pytest.raises(RuntimeError, match="cannot be computed"):
            base.copy(data=data).terrio.to_raster(path, region="auto")
    base.copy(data=np.full(base.shape, 700, np.uint16)).terrio.to_raster(path, region="auto")
    time.sleep(1.0)
    np.testing.assert_array_equal(_read_terrio(path)[0], np.full(base.shape, 700, np.uint16))


@xarray_writes_zarr3
def test_a_group_of_several_rasters_is_written_by_the_path_of_one(tmp_path):
    base = _array(None, "float32", float("nan"))
    path = str(tmp_path / "g.zarr")
    ds = xr.Dataset({"temp": base, "precip": base.copy(data=base.values + 1)})
    for var in ds.data_vars:
        ds[var].attrs["grid_mapping"] = "spatial_ref"
        ds[var].encoding = {"chunks": (8, 8)}
    ds.to_zarr(path)
    corner = base.isel(y=slice(0, 8), x=slice(0, 8))
    part = corner.copy(data=corner.values + 100)
    with pytest.raises(terrio.errors.UnsupportedError, match="several arrays"):
        part.terrio.to_raster(path, region="auto")
    part.terrio.to_raster(path + "/precip", region="auto", driver="Zarr")
    with xr.open_zarr(path) as got:
        np.testing.assert_array_equal(got["temp"].values, base.values)
        expected = (base + 1).values
        expected[:8, :8] = part.values
        np.testing.assert_array_equal(got["precip"].values, expected)


@xarray_writes_zarr3
def test_an_array_scaled_otherwise_than_the_store_is_refused(tmp_path):
    base = _array(None, "int16", -1)
    path = str(tmp_path / "x.zarr")
    ds = base.to_dataset(name="data")
    ds["data"].attrs.update(grid_mapping="spatial_ref", scale_factor=0.1)
    ds["data"].encoding = {"chunks": (8, 8)}
    ds.to_zarr(path)
    part = _part(dtype="int16", nodata=-1).copy()
    part.encoding["scale_factor"] = 0.5
    with pytest.raises(ValueError, match="scale_factor"):
        part.terrio.to_raster(path, region="auto")
    part.encoding["scale_factor"] = 0.1
    part.terrio.to_raster(path, region="auto")


@xarray_writes_zarr3
def test_a_scale_that_is_only_an_attribute_of_the_array_is_refused(tmp_path):
    """Pixels are encoded by the array's encoding: an attribute would be written unscaled."""
    base = _array(None, "int16", -1)
    path = str(tmp_path / "x.zarr")
    ds = base.to_dataset(name="data")
    ds["data"].attrs.update(grid_mapping="spatial_ref", scale_factor=0.01, add_offset=5.0)
    ds["data"].encoding = {"chunks": (8, 8)}
    ds.to_zarr(path)
    before = _read_terrio(path)
    part = _part(dtype="int16", nodata=-1).copy()
    for key, value in (("scale_factor", 0.01), ("add_offset", 5.0)):
        if key == "add_offset":
            part.encoding["scale_factor"] = 0.01
        part.attrs[key] = value
        with pytest.raises(ValueError, match=f"{key} in its attributes but not in its encoding"):
            part.terrio.to_raster(path, region="auto")
        part.attrs.pop(key)
    np.testing.assert_array_equal(_read_terrio(path), before)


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
    corner = base.isel(y=slice(0, 8), x=slice(0, 8))
    part = corner.copy(data=corner.values + 1)
    part.terrio.to_raster(path, region="auto")
    expected = _north_up(base)[0].copy()
    expected[:8, :8] = part.values
    np.testing.assert_array_equal(_read_terrio(path)[0], expected)


def test_a_sharded_store_with_other_chunk_keys_is_refused(tmp_path):
    import json

    path = tmp_path / "s.zarr"
    _array(None, "uint16", 0).terrio.to_raster(
        str(path), blocksize="8,8", format="ZARR_V3", shard_size="16,16"
    )
    document = path / "s" / "zarr.json"
    meta = json.loads(document.read_text())
    meta["chunk_key_encoding"] = {"name": "v2", "configuration": {"separator": "."}}
    document.write_text(json.dumps(meta))
    with pytest.raises(terrio.errors.UnsupportedError, match="chunk keys"):
        _terrio.ZarrWriter.open(str(path))


@needs_symlinks
def test_a_store_with_a_symbolic_link_in_it_is_refused_and_the_target_left_alone(tmp_path):
    path = tmp_path / "s.zarr"
    _array(None, "uint16", 0).terrio.to_raster(str(path), blocksize="8,8")
    target = tmp_path / "other.txt"
    target.write_text("not a chunk")
    chunk = path / "s" / "0.0"
    chunk.unlink()
    chunk.symlink_to(target)
    with pytest.raises(terrio.errors.UnsupportedError, match="symbolic link"):
        _part().terrio.to_raster(str(path), region="auto")
    assert target.read_text() == "not a chunk"


@needs_symlinks
def test_a_store_whose_array_directory_is_a_symbolic_link_is_refused(tmp_path):
    path = tmp_path / "s.zarr"
    _array(None, "uint16", 0).terrio.to_raster(str(path), blocksize="8,8")
    # The array's directory is a link to a directory elsewhere.
    elsewhere = tmp_path / "elsewhere"
    (path / "s").rename(elsewhere)
    (path / "s").symlink_to(elsewhere, target_is_directory=True)
    before = {p.name: p.read_bytes() for p in elsewhere.iterdir()}
    with pytest.raises(
        terrio.errors.UnsupportedError, match="array's directory is a symbolic link"
    ):
        _part().terrio.to_raster(str(path), region="auto")
    assert {p.name: p.read_bytes() for p in elsewhere.iterdir()} == before


@needs_symlinks
def test_a_store_that_is_reached_by_a_symbolic_link_takes_a_region(tmp_path):
    made = tmp_path / "made.zarr"
    base = _array(None, "uint16", 0)
    base.terrio.to_raster(str(made), blocksize="8,8")
    link = tmp_path / "s.zarr"
    link.symlink_to(made, target_is_directory=True)
    _part().terrio.to_raster(str(link), region="auto")
    expected = _north_up(base)[0].copy()
    expected[:8, :8] = _part().values
    np.testing.assert_array_equal(_read_zarr(str(made)), expected)
    np.testing.assert_array_equal(_read_terrio(str(link))[0], expected)


def test_a_boolean_store_is_refused(tmp_path):
    path = str(tmp_path / "b.zarr")
    zarr.create_array(path, shape=(16, 16), chunks=(8, 8), dtype="bool", zarr_format=2)
    with pytest.raises(terrio.errors.UnsupportedError, match="boolean"):
        _terrio.ZarrWriter.open(path)
    # Every spelling of the byte order the reader maps to a boolean.
    for spelling in ("b1", "|b1", "=b1", "<b1"):
        document = tmp_path / "b.zarr" / ".zarray"
        meta = document.read_text()
        document.write_text(meta.replace('"|b1"', f'"{spelling}"') if spelling != "|b1" else meta)
        with pytest.raises(terrio.errors.UnsupportedError, match="boolean"):
            _terrio.ZarrWriter.open(path)
        document.write_text(meta)
    v3 = str(tmp_path / "b3.zarr")
    zarr.create_array(v3, shape=(16, 16), chunks=(8, 8), dtype="bool", zarr_format=3)
    with pytest.raises(terrio.errors.UnsupportedError, match="boolean"):
        _terrio.ZarrWriter.open(v3)


@pytest.mark.skipif(
    not hasattr(os, "geteuid") or os.geteuid() == 0,
    reason="needs permissions that bind: POSIX, and not root",
)
def test_a_store_with_a_directory_that_cannot_be_listed_is_refused(tmp_path):
    path = tmp_path / "s.zarr"
    _array(None, "uint16", 0).terrio.to_raster(str(path), blocksize="8,8", format="ZARR_V3")
    hidden = path / "s" / "c" / "0"
    hidden.chmod(0)
    try:
        with pytest.raises(terrio.errors.UnsupportedError, match="cannot all be listed"):
            _terrio.ZarrWriter.open(str(path))
    finally:
        hidden.chmod(0o755)
    _terrio.ZarrWriter.open(str(path))


def test_a_zarr_v3_store_with_dotted_chunk_keys_takes_a_region_of_an_array_without_nodata(tmp_path):
    import json

    base = _array(None, "uint16", None)
    path = tmp_path / "s.zarr"
    base.terrio.to_raster(str(path), blocksize="8,8", format="ZARR_V3")
    array = path / "s"
    meta = json.loads((array / "zarr.json").read_text())
    meta["chunk_key_encoding"] = {"name": "v2", "configuration": {"separator": "."}}
    (array / "zarr.json").write_text(json.dumps(meta))
    for chunk in sorted((array / "c").glob("*/*")):
        chunk.rename(array / f"{chunk.parent.name}.{chunk.name}")
    for parent in (array / "c").glob("*"):
        parent.rmdir()
    (array / "c").rmdir()
    assert _terrio.ZarrWriter.open(str(path)).zarr_format == 3
    corner = base.isel(y=slice(8, 16), x=slice(8, 16))
    part = corner.copy(data=corner.values + 1)
    part.terrio.to_raster(str(path), region="auto")
    expected = _north_up(base)[0].copy()
    expected[8:16, 8:16] = part.values
    assert not (array / "c").exists()
    assert (array / "1.1").is_file()
    np.testing.assert_array_equal(_read_zarr(str(path)), expected)
    np.testing.assert_array_equal(_read_terrio(str(path))[0], expected)


def test_an_exact_64bit_integer_fill_value_is_preserved_and_out_of_range_is_refused(tmp_path):
    path = str(tmp_path / "u.zarr")
    zarr.create_array(
        path,
        shape=(16, 16),
        chunks=(8, 8),
        dtype="uint64",
        fill_value=9007199254740993,
        zarr_format=2,
    )
    writer = _terrio.ZarrWriter.open(path)
    # All-fill chunk (2^53 + 1) is omitted; adjacent valid chunk (2^53) is written.
    writer.write_block(np.full((1, 8, 8), 9007199254740993, dtype=np.uint64), 0, 0, 0)
    writer.write_block(np.full((1, 8, 8), 9007199254740992, dtype=np.uint64), 0, 0, 8)
    writer.finish()
    assert not (tmp_path / "u.zarr" / "0.0").exists()
    assert (tmp_path / "u.zarr" / "0.1").exists()
    arr = zarr.open_array(path, mode="r")[:]
    assert np.all(arr[:8, :8] == 9007199254740993)
    assert np.all(arr[:8, 8:16] == 9007199254740992)

    ok = str(tmp_path / "ok.zarr")
    zarr.create_array(
        ok,
        shape=(16, 16),
        chunks=(8, 8),
        dtype="uint64",
        fill_value=9007199254740992,
        zarr_format=2,
    )
    _terrio.ZarrWriter.open(ok)

    # An out-of-range integer fill value that the array's 64-bit integer type cannot represent
    # is still refused.
    bad = tmp_path / "bad.zarr"
    bad.mkdir()
    (bad / ".zarray").write_text(
        json.dumps(
            {
                "zarr_format": 2,
                "shape": [16, 16],
                "chunks": [8, 8],
                "dtype": "<i8",
                "compressor": None,
                "fill_value": 18446744073709551614,
                "order": "C",
                "filters": None,
            }
        )
    )
    with pytest.raises(terrio.errors.UnsupportedError, match="fill value"):
        _terrio.ZarrWriter.open(str(bad))


def test_an_array_without_nodata_is_refused_by_a_zarr_v2_store_that_has_one(tmp_path):
    region = {"y": slice(0, 8), "x": slice(0, 8)}
    _refused(tmp_path, _part().terrio.write_nodata(None), region, "nodata")


@xarray_writes_zarr3
def test_a_store_whose_rows_are_stored_south_first_is_refused(tmp_path):
    ys = 4100000.0 - 30.0 * (np.arange(32) + 0.5)
    xs = 500000.0 + 30.0 * (np.arange(16) + 0.5)
    values = np.arange(32 * 16, dtype="uint16").reshape(32, 16)
    stored = xr.DataArray(values, dims=("y", "x"), coords={"y": ys[::-1], "x": xs}, name="d")
    stored = stored.terrio.write_crs("EPSG:32631")
    ds = stored.to_dataset()
    ds["d"].attrs["grid_mapping"] = "spatial_ref"
    ds["d"].encoding = {"chunks": (8, 8)}
    path = str(tmp_path / "asc.zarr")
    ds.to_zarr(path, zarr_format=3)
    # The northernmost 8 rows, which are the last 8 rows as stored.
    north = xr.DataArray(
        values[24:] + 1,
        dims=("y", "x"),
        coords={"y": ys[:8][::-1], "x": xs},
        name="d",
    ).terrio.write_crs("EPSG:32631")
    before = zarr.open_group(path, mode="r")["d"][...]
    with pytest.raises(terrio.errors.UnsupportedError, match="south first"):
        north.terrio.to_raster(path + "/d", region="auto", driver="Zarr")
    np.testing.assert_array_equal(zarr.open_group(path, mode="r")["d"][...], before)


@pytest.mark.parametrize("as_text", [True, False], ids=["NaN-text", "xarray-base64"])
@xarray_writes_zarr3
def test_a_text_fill_value_is_compared_with_the_arrays_nodata(tmp_path, as_text):
    import json

    ys = 4100000.0 - 30.0 * (np.arange(16) + 0.5)
    xs = 500000.0 + 30.0 * (np.arange(16) + 0.5)
    da = xr.DataArray(
        np.zeros((16, 16), dtype="float32"), dims=("y", "x"), coords={"y": ys, "x": xs}, name="d"
    ).terrio.write_crs("EPSG:32631")
    ds = da.to_dataset()
    ds["d"].attrs["grid_mapping"] = "spatial_ref"
    ds["d"].encoding = {"chunks": (8, 8)}
    path = tmp_path / "f.zarr"
    ds.to_zarr(str(path), zarr_format=3)
    document = path / "d" / "zarr.json"
    meta = json.loads(document.read_text())
    if as_text:
        meta["attributes"]["_FillValue"] = "NaN"
    else:
        assert meta["attributes"]["_FillValue"] == "AAAAAAAA+H8="  # xarray's own text for NaN
    document.write_text(json.dumps(meta))
    part = da.isel(y=slice(0, 8), x=slice(0, 8)).terrio.write_nodata(-1.0)
    with pytest.raises(ValueError, match="nodata"):
        part.terrio.to_raster(str(path), region="auto")
    part.terrio.write_nodata(float("nan")).terrio.to_raster(str(path), region="auto")


def test_coordinates_that_are_not_on_the_grid_between_their_ends_are_refused(tmp_path):
    base = _array(None, "uint16", 0)
    path = str(tmp_path / "s.zarr")
    base.terrio.to_raster(path, blocksize="8,8")
    part = _part()
    xs = part.x.values.copy()
    xs[3] += 12.0
    bad = part.assign_coords(x=xs)
    with pytest.raises(ValueError, match="not evenly spaced"):
        bad.terrio.to_raster(path, region="auto")


@pytest.mark.parametrize("name", ["file://{}", "/vsis3/bucket/{}", "/vsimem/{}", "https://host/{}"])
def test_a_path_that_is_not_a_plain_local_one_is_refused(tmp_path, name):
    path = tmp_path / "s.zarr"
    _array(None, "uint16", 0).terrio.to_raster(str(path), blocksize="8,8")
    with pytest.raises(ValueError, match="plain path"):
        _part().terrio.to_raster(name.format(path), region="auto", driver="Zarr")


def test_a_delayed_region_write_goes_to_the_store_it_was_scheduled_for(tmp_path, monkeypatch):
    a, b = tmp_path / "a", tmp_path / "b"
    a.mkdir()
    b.mkdir()
    base = _array(None, "uint16", 0)
    base.terrio.to_raster(str(a / "s.zarr"), blocksize="8,8")
    # The same shape, dtype and chunks, a grid shifted by 8 rows.
    shifted = base.copy(data=base.values + 1).assign_coords(y=base.y.values - 8 * 30.0)
    shifted.terrio.to_raster(str(b / "s.zarr"), blocksize="8,8")
    before_b = _read_terrio(str(b / "s.zarr"))
    monkeypatch.chdir(a)
    part = _part().chunk({"y": 4, "x": 4})
    delayed = part.terrio.to_raster("s.zarr", region="auto", compute=False)
    monkeypatch.chdir(b)
    delayed.compute()
    np.testing.assert_array_equal(_read_terrio(str(b / "s.zarr")), before_b)
    expected = _north_up(base)[0].copy()
    expected[:8, :8] = part.values
    np.testing.assert_array_equal(_read_terrio(str(a / "s.zarr"))[0], expected)


def test_a_delayed_region_write_checks_the_store_again_when_it_runs(tmp_path):
    import shutil

    path = str(tmp_path / "s.zarr")
    base = _array(None, "uint16", 0)
    base.terrio.to_raster(path, blocksize="8,8")
    delayed = _part().chunk({"y": 4, "x": 4}).terrio.to_raster(path, region="auto", compute=False)
    shutil.rmtree(path)
    _array(None, "float32", float("nan")).terrio.to_raster(path, blocksize="8,8")
    before = _read_terrio(path)
    with pytest.raises(ValueError, match="holds float32"):
        delayed.compute()
    np.testing.assert_array_equal(_read_terrio(path), before)
