"""`to_raster(append_dim=...)` onto the bands of an existing Zarr store (as xarray's `to_zarr`).

Each case writes the first bands of an array as a store, appends the others, and compares the
store with the one written whole from all the bands: the same files, byte for byte, and the same
pixels read back with terrio and with zarr-python.
"""

import os

import numpy as np
import pytest
from packaging.version import Version

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")
zarr = pytest.importorskip("zarr")

import terrio  # noqa: E402
import terrio.xarray as txr  # noqa: E402,F401
from terrio import _terrio  # noqa: E402

HEIGHT, WIDTH = 20, 30

# xarray writes Zarr stores with zarr-python 3 from release 2025.1 on.
xarray_writes_zarr3 = pytest.mark.skipif(
    Version(xr.__version__) < Version("2025.1"), reason="xarray before 2025.1 needs zarr-python 2"
)
NAN = float("nan")


def _array(bands, dtype, nodata, *, seed=0):
    """A georeferenced array of `bands`, HEIGHT by WIDTH, a block of it empty (nodata)."""
    rng = np.random.default_rng(seed)
    ys = 4100000.0 - 30.0 * (np.arange(HEIGHT) + 0.5)
    xs = 500000.0 + 30.0 * (np.arange(WIDTH) + 0.5)
    values = rng.integers(1, 100, (bands, HEIGHT, WIDTH)).astype(dtype)
    if nodata is not None:
        # Whole chunks of the fill value are left out of the store, and read as it.
        values[1::2, :8, :8] = nodata
    coords = {"band": np.arange(1, bands + 1), "y": ys, "x": xs}
    da = xr.DataArray(values, dims=("band", "y", "x"), coords=coords, name="data")
    da = da.terrio.write_crs("EPSG:32631")
    return da if nodata is None else da.terrio.write_nodata(nodata)


def _files(path):
    return {
        str(p.relative_to(path)): p.read_bytes() for p in sorted(path.rglob("*")) if p.is_file()
    }


def _read_terrio(path):
    with terrio.rio.open(str(path)) as src:
        return src.read()


def _read_zarr(path):
    group = zarr.open_group(str(path), mode="r")
    return np.asarray(group[os.path.basename(path)[: -len(".zarr")]][...])


# dtype, nodata, store options
STORES = [
    ("uint16", 0, {"blocksize": "1,8,8"}),
    ("float32", NAN, {"blocksize": "2,8,8", "compress": "zstd"}),
    ("int16", -1, {"blocksize": "3,4,16", "format": "ZARR_V3", "compress": "gzip"}),
    ("uint8", None, {"blocksize": "2,10,10", "format": "ZARR_V3", "compress": "zstd"}),
    ("uint8", None, {"blocksize": "2,8,8"}),
    ("float64", -9999.0, {"blocksize": "4,8,8", "compress": "zlib"}),
    ("uint32", 5, {"blocksize": "2,8,8", "compress": "lz4"}),
    ("int32", 0, {"blocksize": "1,10,10", "format": "ZARR_V3", "shard_size": "2,20,20"}),
    ("float32", NAN, {"blocksize": "1,8,8", "format": "ZARR_V3", "shard_size": "3,16,16"}),
]
# Bands in the store, bands appended: on a chunk boundary or not, less than a chunk, many.
BANDS = [(2, 1), (3, 2), (4, 3), (5, 4), (6, 1)]
SOURCES = ["numpy", "dask", "dask one chunk"]


def _source(da, how):
    if how == "dask":
        return da.chunk({"band": 1, "y": 7, "x": 9})
    return da.chunk() if how == "dask one chunk" else da


@pytest.mark.parametrize(("old", "new"), BANDS)
@pytest.mark.parametrize("how", SOURCES)
@pytest.mark.parametrize(("dtype", "nodata", "options"), STORES)
def test_appended_bands_make_the_store_written_whole(
    tmp_path, dtype, nodata, options, old, new, how
):
    whole = _array(old + new, dtype, nodata)
    (tmp_path / "whole").mkdir()
    (tmp_path / "app").mkdir()
    whole.terrio.to_raster(str(tmp_path / "whole" / "s.zarr"), **options)
    path = tmp_path / "app" / "s.zarr"
    whole.isel(band=slice(0, old)).terrio.to_raster(str(path), **options)
    _source(whole.isel(band=slice(old, None)), how).terrio.to_raster(str(path), append_dim="band")
    # A store made with fewer bands than a shard holds has shards of those bands: the files differ.
    if int(options.get("shard_size", "0").split(",")[0]) <= old:
        assert _files(path) == _files(tmp_path / "whole" / "s.zarr")
    np.testing.assert_array_equal(_read_terrio(path), whole.values)
    np.testing.assert_array_equal(_read_zarr(path), whole.values)


@pytest.mark.parametrize("how", ["numpy", "dask"])
def test_bands_appended_twice_make_the_store_written_whole(tmp_path, how):
    options = {"blocksize": "3,8,8", "format": "ZARR_V3", "compress": "zstd"}
    whole = _array(9, "int16", -1)
    (tmp_path / "whole").mkdir()
    (tmp_path / "app").mkdir()
    whole.terrio.to_raster(str(tmp_path / "whole" / "s.zarr"), **options)
    path = tmp_path / "app" / "s.zarr"
    whole.isel(band=slice(0, 2)).terrio.to_raster(str(path), **options)
    for part in (slice(2, 3), slice(3, 9)):
        _source(whole.isel(band=part), how).terrio.to_raster(str(path), append_dim="band")
    assert _files(path) == _files(tmp_path / "whole" / "s.zarr")


def test_a_south_up_array_is_appended_north_up(tmp_path):
    whole = _array(4, "uint16", 0)
    path = tmp_path / "s.zarr"
    whole.isel(band=slice(0, 2)).terrio.to_raster(str(path), blocksize="2,8,8")
    part = whole.isel(band=slice(2, 4), y=slice(None, None, -1))
    part.terrio.to_raster(str(path), append_dim="band")
    np.testing.assert_array_equal(_read_terrio(path), whole.values)


@xarray_writes_zarr3
@pytest.mark.parametrize(("zarr_format", "consolidated"), [(2, True), (2, False), (3, False)])
def test_a_store_written_by_xarray_without_a_band_coordinate_takes_bands(
    tmp_path, zarr_format, consolidated
):
    whole = _array(5, "float32", NAN)
    path = str(tmp_path / "x.zarr")
    # No coordinate array for the bands, as terrio's own stores have none.
    ds = whole.isel(band=slice(0, 3)).drop_vars("band").to_dataset(name="data")
    ds["data"].attrs["grid_mapping"] = "spatial_ref"
    ds["data"].encoding = {"chunks": (2, 8, 8), "compressors": None}
    ds.to_zarr(path, zarr_format=zarr_format, consolidated=consolidated)
    whole.isel(band=slice(3, 5)).terrio.to_raster(path, append_dim="band")
    with xr.open_zarr(path, decode_coords="all", consolidated=consolidated) as got:
        assert got["data"].shape == (5, HEIGHT, WIDTH)
        np.testing.assert_array_equal(got["data"].values, whole.values)


def test_a_delayed_append_runs_when_computed_and_checks_the_store_again(tmp_path):
    whole = _array(5, "uint16", 0)
    path = tmp_path / "s.zarr"
    whole.isel(band=slice(0, 3)).terrio.to_raster(str(path), blocksize="2,8,8")
    delayed = (
        whole.isel(band=slice(3, 5))
        .chunk({"band": 1, "y": 8})
        .terrio.to_raster(str(path), append_dim="band", compute=False)
    )
    np.testing.assert_array_equal(_read_terrio(path), whole.values[:3])
    delayed.compute()
    np.testing.assert_array_equal(_read_terrio(path), whole.values)
    # The store changed since the write was scheduled: the bands go after those it holds now.
    first = whole.isel(band=slice(0, 1))
    again = first.chunk({"y": 8}).terrio.to_raster(str(path), append_dim="band", compute=False)
    first.terrio.to_raster(str(path), append_dim="band")
    again.compute()
    np.testing.assert_array_equal(
        _read_terrio(path), np.concatenate([whole.values, first.values, first.values])
    )


_FAILS_TO_WRITE = """
import resource, signal, sys
import numpy as np
import xarray as xr
import terrio.xarray
signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
resource.setrlimit(resource.RLIMIT_FSIZE, (200_000, resource.RLIM_INFINITY))
w = xr.DataArray(
    np.ones((3, 512, 512), "uint16"), dims=("band", "y", "x"),
    coords={
        "band": [4, 5, 6],
        "y": 4100000.0 - 30.0 * np.arange(512),
        "x": 500000.0 + 30.0 * np.arange(512),
    },
).terrio.write_crs("EPSG:32631")
try:
    w.terrio.to_raster(sys.argv[1], append_dim="band")
except Exception:
    sys.exit(0)
sys.exit("the write did not fail")
"""


def test_a_write_that_fails_in_the_last_chunk_leaves_the_bands_it_held(tmp_path):
    if not hasattr(pytest.importorskip("resource"), "RLIMIT_FSIZE"):
        pytest.skip("needs RLIMIT_FSIZE")
    import subprocess
    import sys

    rng = np.random.default_rng(1)
    values = rng.integers(1, 1000, (3, 512, 512)).astype("uint16")
    ys, xs = 4100000.0 - 30.0 * np.arange(512), 500000.0 + 30.0 * np.arange(512)
    whole = xr.DataArray(
        values, dims=("band", "y", "x"), coords={"band": [1, 2, 3], "y": ys, "x": xs}
    ).terrio.write_crs("EPSG:32631")
    path = tmp_path / "b.zarr"
    # Four bands to a chunk: three are in a chunk that is not full, which an append writes again.
    whole.terrio.to_raster(str(path), blocksize="4,256,256")
    done = subprocess.run(
        [sys.executable, "-c", _FAILS_TO_WRITE, str(path)], capture_output=True, text=True
    )
    assert done.returncode == 0, done.stderr
    # What was there is read as it was, and a later append takes the bands.
    np.testing.assert_array_equal(_read_terrio(path), values)
    whole.assign_coords(band=[4, 5, 6]).terrio.to_raster(str(path), append_dim="band")
    np.testing.assert_array_equal(_read_terrio(path), np.concatenate([values, values]))


def test_a_computation_that_fails_leaves_the_store_as_it_was(tmp_path):
    import dask
    import dask.array as dka

    whole = _array(5, "uint16", 0)
    path = tmp_path / "s.zarr"
    whole.isel(band=slice(0, 3)).terrio.to_raster(str(path), blocksize="2,8,8")
    before = _read_terrio(path)

    # The last band block fails, after the one before it (which holds the band that was already
    # in the store's last chunk) was written.
    def fail(block, block_info=None):
        if block_info[0]["chunk-location"][0] == 1:
            raise RuntimeError("no pixels")
        return block

    bad = whole.isel(band=slice(3, 5)).chunk({"band": 1, "y": 8, "x": 8})
    bad = bad.copy(data=dka.map_blocks(fail, bad.data, dtype=bad.dtype))
    files = _files(path)
    with dask.config.set(scheduler="synchronous"), pytest.raises(RuntimeError, match="no pixels"):
        bad.terrio.to_raster(str(path), append_dim="band")
    assert _files(path) != files
    # The new shape is written last: the store reads as it did, and takes the bands afterwards.
    np.testing.assert_array_equal(_read_terrio(path), before)
    np.testing.assert_array_equal(_read_zarr(path), before)
    whole.isel(band=slice(3, 5)).terrio.to_raster(str(path), append_dim="band")
    np.testing.assert_array_equal(_read_terrio(path), whole.values)


def _store(tmp_path, bands=3, **options):
    path = tmp_path / "s.zarr"
    if not path.exists():
        _array(bands, "uint16", 0).terrio.to_raster(str(path), **{"blocksize": "2,8,8", **options})
    return path


def _refused(tmp_path, part, match, error=ValueError, **append):
    path = _store(tmp_path)
    before, files = _read_terrio(path), _files(path)
    with pytest.raises(error, match=match):
        part.terrio.to_raster(str(path), **{"append_dim": "band", **append})
    assert _files(path) == files
    np.testing.assert_array_equal(_read_terrio(path), before)


def test_a_dimension_that_is_not_the_leading_one_is_refused(tmp_path):
    part = _array(1, "uint16", 0)
    _refused(tmp_path, part, "leading dimension", append_dim="y")
    _refused(tmp_path, part, "leading dimension", append_dim="time")
    _refused(tmp_path, part.isel(band=0), "leading dimension")


def test_append_dim_and_region_together_are_refused(tmp_path):
    _refused(tmp_path, _array(1, "uint16", 0), "cannot be used together", region="auto")


def test_tags_and_creation_options_are_refused(tmp_path):
    _refused(tmp_path, _array(1, "uint16", 0), "pixels only", tags={"a": "b"})
    _refused(tmp_path, _array(1, "uint16", 0), "pixels only", compress="zstd")


def test_a_path_that_is_not_a_plain_local_one_is_refused(tmp_path):
    part = _array(1, "uint16", 0)
    for path in ("s3://bucket/s.zarr", "file:///s.zarr", "/vsimem/s.zarr"):
        with pytest.raises(ValueError, match="plain path"):
            part.terrio.to_raster(path, append_dim="band")


def test_an_array_that_is_not_the_stores_is_refused(tmp_path):
    part = _array(1, "uint16", 0)
    _refused(tmp_path, part.astype("float32"), "holds uint16")
    _refused(tmp_path, part.terrio.write_nodata(7), "nodata")
    _refused(tmp_path, part.terrio.write_crs("EPSG:32632"), "CRS")
    _refused(tmp_path, part.assign_coords(x=part.x + 30.0), "grid")
    _refused(tmp_path, part.isel(x=slice(0, 20)), "within the store")
    _refused(tmp_path, part.isel(y=slice(0, 16)), "within the store")


def test_a_store_of_one_band_is_refused(tmp_path):
    path = tmp_path / "s.zarr"
    _array(1, "uint16", 0).terrio.to_raster(str(path), blocksize="8,8")
    with pytest.raises(terrio.errors.UnsupportedError, match="band dimension"):
        _array(1, "uint16", 0).terrio.to_raster(str(path), append_dim="band")


def _xarray_store(tmp_path, zarr_format, extra, *, second=False):
    """A store written by xarray whose bands have `extra` coordinates, or a second raster."""
    path = str(tmp_path / "x.zarr")
    coords = {k: v for k, v in extra.items() if k != "cloud"}
    ds = _array(3, "uint16", None).assign_coords(coords).to_dataset(name="data")
    ds["data"].attrs["grid_mapping"] = "spatial_ref"
    if second:
        ds["other"] = ds["data"].copy()
    if "cloud" in extra:
        ds["cloud"] = ("band", np.arange(3.0))
    encoding = {
        name: {"chunks": (1, 8, 8), "compressors": None} for name in ds if ds[name].ndim == 3
    }
    ds.to_zarr(path, zarr_format=zarr_format, mode="w", encoding=encoding, consolidated=False)
    return path


@xarray_writes_zarr3
@pytest.mark.parametrize("zarr_format", [2, 3])
@pytest.mark.parametrize(
    ("extra", "second", "target"),
    [
        ({"band": ["red", "green", "blue"]}, False, ""),
        ({"band": np.arange(1, 4)}, False, ""),
        ({"wavelength": ("band", [0.66, 0.56, 0.48])}, False, ""),
        ({"cloud": ("band", [1.0, 2.0, 3.0])}, False, ""),
        ({}, True, "/data"),
    ],
    ids=[
        "string-band-names",
        "band-coordinate",
        "auxiliary-coordinate",
        "variable-of-bands",
        "second-raster",
    ],
)
def test_a_store_with_another_array_along_the_bands_is_refused(
    tmp_path, zarr_format, extra, second, target
):
    path = _xarray_store(tmp_path, zarr_format, extra, second=second)
    files = _files(tmp_path / "x.zarr")
    kwargs = {"driver": "Zarr"} if second else {}
    with pytest.raises(terrio.errors.UnsupportedError, match="another array of its group"):
        _array(1, "uint16", None).terrio.to_raster(path + target, append_dim="band", **kwargs)
    assert _files(tmp_path / "x.zarr") == files
    with xr.open_zarr(path, consolidated=False) as got:
        assert got["data"].shape == (3, HEIGHT, WIDTH)


@xarray_writes_zarr3
def test_a_zarr_v3_group_with_consolidated_metadata_is_refused(tmp_path):
    whole = _array(3, "uint16", 0).drop_vars("band")
    path = str(tmp_path / "x.zarr")
    ds = whole.to_dataset(name="data")
    ds["data"].attrs["grid_mapping"] = "spatial_ref"
    ds["data"].encoding = {"chunks": (1, 8, 8)}
    ds.to_zarr(path, zarr_format=3, consolidated=True)
    with pytest.raises(terrio.errors.UnsupportedError, match="consolidated"):
        _array(1, "uint16", 0).terrio.to_raster(path, append_dim="band")


@pytest.mark.parametrize(
    "consolidated", ["[]", "5", "null", '{"metadata": "x"}', '{"metadata": []}']
)
def test_a_consolidated_file_that_is_not_metadata_is_left_alone(tmp_path, consolidated):
    whole = _array(5, "uint16", 0)
    path = tmp_path / "s.zarr"
    whole.isel(band=slice(0, 3)).terrio.to_raster(str(path), blocksize="2,8,8")
    (path / ".zmetadata").write_text(consolidated)
    whole.isel(band=slice(3, 5)).terrio.to_raster(str(path), append_dim="band")
    assert (path / ".zmetadata").read_text() == consolidated
    np.testing.assert_array_equal(_read_terrio(path), whole.values)


def test_the_writer_refuses_no_band(tmp_path):
    path = _store(tmp_path)
    with pytest.raises(ValueError, match="no band"):
        _terrio.ZarrWriter.append(str(path), 0)


def _xarray_first_bands(whole, path, zarr_format, **kwargs):
    """The first 3 bands of `whole`, written by xarray at `path` with no band coordinate."""
    ds = whole.isel(band=slice(0, 3)).drop_vars("band").to_dataset(name="data")
    ds["data"].attrs["grid_mapping"] = "spatial_ref"
    ds["data"].encoding = {"chunks": (2, 8, 8), "compressors": None}
    ds.to_zarr(path, zarr_format=zarr_format, **kwargs)


@xarray_writes_zarr3
@pytest.mark.filterwarnings("ignore::UserWarning")
@pytest.mark.parametrize("zarr_format", [2, 3])
def test_an_array_of_a_store_inside_a_store_with_its_own_consolidated_metadata_is_refused(
    tmp_path, zarr_format
):
    whole = _array(5, "float32", NAN)
    path = tmp_path / "x.zarr"
    xr.Dataset().to_zarr(str(path), zarr_format=zarr_format, consolidated=False)
    _xarray_first_bands(whole, str(path / "g"), zarr_format, consolidated=True)
    before = _files(path)
    with pytest.raises(terrio.errors.UnsupportedError, match="a group above its array"):
        whole.isel(band=slice(3, 5)).terrio.to_raster(
            str(path / "g" / "data"), driver="Zarr", append_dim="band"
        )
    assert _files(path) == before


@xarray_writes_zarr3
@pytest.mark.parametrize("zarr_format", [2, 3])
def test_a_band_coordinate_in_a_group_above_the_array_is_refused(tmp_path, zarr_format):
    whole = _array(5, "float32", NAN)
    path = tmp_path / "x.zarr"
    xr.Dataset(coords={"band": [1, 2, 3]}).to_zarr(
        str(path), zarr_format=zarr_format, consolidated=False
    )
    _xarray_first_bands(whole, str(path), zarr_format, group="g", consolidated=False)
    before = _files(path)
    with pytest.raises(terrio.errors.UnsupportedError, match="another array of its group"):
        whole.isel(band=slice(3, 5)).terrio.to_raster(
            str(path / "g" / "data"), driver="Zarr", append_dim="band"
        )
    assert _files(path) == before


@pytest.mark.skipif(os.name == "nt", reason="symbolic links need a privilege on Windows")
def test_consolidated_metadata_that_is_a_link_is_refused(tmp_path):
    whole = _array(5, "uint16", 0)
    path = tmp_path / "s.zarr"
    whole.isel(band=slice(0, 3)).terrio.to_raster(str(path), blocksize="2,8,8")
    target = tmp_path / "elsewhere.json"
    (path / ".zmetadata").rename(target)
    (path / ".zmetadata").symlink_to(target)
    before = target.read_bytes()
    with pytest.raises(terrio.errors.UnsupportedError, match="symbolic link"):
        whole.isel(band=slice(3, 5)).terrio.to_raster(str(path), append_dim="band")
    assert target.read_bytes() == before


def test_an_append_past_the_band_limit_is_refused(tmp_path):
    import json

    whole = _array(5, "uint16", 0)
    path = tmp_path / "s.zarr"
    whole.isel(band=slice(0, 3)).terrio.to_raster(str(path), blocksize="2,8,8")
    # 65535 bands declared: the chunks not written read as the fill value.
    for document, key in ((path / "s" / ".zarray", None), (path / ".zmetadata", "s/.zarray")):
        meta = json.loads(document.read_text())
        (meta["metadata"][key] if key else meta)["shape"][0] = 65535
        document.write_text(json.dumps(meta))
    before = _files(path)
    with pytest.raises(terrio.errors.UnsupportedError, match="65536 bands"):
        whole.isel(band=slice(3, 5)).terrio.to_raster(str(path), append_dim="band")
    assert _files(path) == before


@xarray_writes_zarr3
@pytest.mark.parametrize("zarr_format", [2, 3])
@pytest.mark.parametrize(("stored", "other"), [("time", "band"), ("band", "time")])
def test_an_array_whose_leading_dimension_is_not_the_stores_is_refused(
    tmp_path, zarr_format, stored, other
):
    whole = _array(5, "float32", NAN).rename(band=stored)
    path = tmp_path / "x.zarr"
    ds = whole.isel({stored: slice(0, 3)}).drop_vars(stored).to_dataset(name="data")
    ds["data"].attrs["grid_mapping"] = "spatial_ref"
    ds["data"].encoding = {"chunks": (2, 8, 8), "compressors": None}
    ds.to_zarr(str(path), zarr_format=zarr_format, consolidated=False)
    before = _files(path)
    wrong = whole.isel({stored: slice(3, 5)}).rename({stored: other})
    with pytest.raises(ValueError, match=f"not the store's leading dimension '{stored}'"):
        wrong.terrio.to_raster(str(path), append_dim=other)
    assert _files(path) == before
    # The same name, case aside, is taken.
    upper = stored.upper()
    whole.isel({stored: slice(3, 5)}).rename({stored: upper}).terrio.to_raster(
        str(path), append_dim=upper
    )
    np.testing.assert_array_equal(_read_terrio(path), whole.values)


def test_a_time_series_is_appended_to_a_store_terrio_wrote_from_one(tmp_path):
    whole = _array(5, "uint16", 0).rename(band="time")
    path = tmp_path / "s.zarr"
    whole.isel(time=slice(0, 3)).terrio.to_raster(str(path), blocksize="2,8,8")
    whole.isel(time=slice(3, 5)).terrio.to_raster(str(path), append_dim="time")
    np.testing.assert_array_equal(_read_terrio(path), whole.values)
