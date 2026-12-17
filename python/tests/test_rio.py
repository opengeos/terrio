"""Tests of terrio.rio, the rasterio-compatible API, on synthetic data (rasterio not needed).

`test_rio_vs_rasterio.py` compares the same API with rasterio when it is installed.
"""

import gc
import io
import json
import math
import os
import subprocess
import sys
import tempfile
import warnings
import zipfile

import numpy as np
import pytest
from affine import Affine

import terrio
import terrio.rio as rio
from terrio.rio import features, merge, warp
from terrio.rio import shutil as rio_shutil
from terrio.rio.enums import ColorInterp, MaskFlags, Resampling
from terrio.rio.errors import (
    CRSError,
    DriverCapabilityError,
    DriverRegistrationError,
    RasterBlockError,
    RasterioIOError,
    UnsupportedOperation,
    WindowError,
)
from terrio.rio.io import (
    _EXTENSIONS,
    BufferedDatasetWriter,
    DatasetWriter,
    ZipMemoryFile,
    get_writer_for_driver,
)
from terrio.rio.sample import sample_gen
from terrio.rio.windows import Window

T = rio.transform.from_origin(500000, 4100000, 30, 30)


@pytest.fixture
def dem(tmp_path):
    """A tiled int16 GeoTIFF with nodata, tags, a description and overviews."""
    path = str(tmp_path / "dem.tif")
    yy, xx = np.mgrid[0:203, 0:301]
    data = ((xx * 3 + yy * 7) % 1000).astype("int16")[np.newaxis].repeat(2, axis=0)
    data[1] += 1
    data[:, 10:20, 30:60] = -9999
    profile = dict(
        driver="GTiff",
        width=301,
        height=203,
        count=2,
        dtype="int16",
        crs="EPSG:32611",
        transform=T,
        nodata=-9999,
        tiled=True,
        blockxsize=64,
        blockysize=32,
        compress="deflate",
    )
    with rio.open(path, "w", **profile) as dst:
        dst.write(data)
        dst.update_tags(source="test", note="a<b&c")
        dst.update_tags(1, band="one")
        dst.set_band_description(1, "elevation")
        dst.set_band_unit(1, "m")
        dst.scales = (0.5, 1.0)
        dst.offsets = (10.0, 0.0)
        dst.build_overviews([2, 4], Resampling.nearest)
    return path, data


def test_open_metadata(dem):
    path, _ = dem
    with rio.open(path) as ds:
        assert not ds.closed and ds.mode == "r" and ds.driver == "GTiff"
        assert (ds.width, ds.height, ds.count, ds.shape) == (301, 203, 2, (203, 301))
        assert ds.dtypes == ("int16", "int16")
        assert ds.nodata == -9999 and ds.nodatavals == (-9999, -9999)
        assert ds.crs.to_epsg() == 32611 and ds.crs == "EPSG:32611"
        assert ds.transform == T
        assert ds.bounds == (500000, 4100000 - 203 * 30, 500000 + 301 * 30, 4100000)
        assert ds.res == (30.0, 30.0)
        assert ds.indexes == (1, 2)
        assert ds.block_shapes == [(32, 64), (32, 64)]
        assert ds.overviews(1) == [2, 4]
        assert ds.tags() == {"source": "test", "note": "a<b&c", "AREA_OR_POINT": "Area"}
        assert ds.tags(1) == {"band": "one"}
        assert ds.descriptions == ("elevation", None)
        assert ds.units == ("m", None)
        assert ds.scales == (0.5, 1.0) and ds.offsets == (10.0, 0.0)
        assert ds.colorinterp == (ColorInterp.gray, ColorInterp.undefined)
        assert ds.mask_flag_enums == ([MaskFlags.nodata], [MaskFlags.nodata])
        p = ds.profile
        assert p["blockxsize"] == 64 and p["blockysize"] == 32 and p["tiled"] is True
        assert p["compress"] == "deflate" and p["interleave"] == "pixel"
        assert ds.meta["count"] == 2
        with pytest.raises(ValueError):
            ds.colormap(1)
    assert ds.closed


def test_reads(dem):
    path, data = dem
    with rio.open(path) as ds:
        assert np.array_equal(ds.read(), data)
        assert np.array_equal(ds.read(2), data[1])
        assert np.array_equal(ds.read([2, 1]), data[[1, 0]])
        w = Window(5, 7, 40, 30)
        assert np.array_equal(ds.read(1, window=w), data[0, 7:37, 5:45])
        assert np.array_equal(ds.read(1, window=((7, 37), (5, 45))), data[0, 7:37, 5:45])
        m = ds.read(1, masked=True)
        assert m.mask.sum() == 10 * 30 and m.fill_value == -9999
        b = ds.read(1, window=Window(-5, -5, 20, 20), boundless=True)
        assert b.shape == (20, 20) and (b[:5] == -9999).all()
        assert np.array_equal(b[5:, 5:], data[0, :15, :15])
        assert ds.read(1, out_shape=(101, 150)).shape == (101, 150)
        up = ds.read(1, window=Window(0, 0, 2, 2), out_shape=(4, 4))
        assert np.array_equal(up, np.repeat(np.repeat(data[0, :2, :2], 2, 0), 2, 1))
        assert ds.read(1, out_dtype="float32").dtype == np.float32
        assert ds.read_masks(1)[15, 40] == 0 and ds.read_masks(1)[0, 0] == 255
        assert ds.dataset_mask().shape == (203, 301)
        with pytest.raises(IndexError):
            ds.read(3)
        with pytest.raises(ValueError):
            ds.read([])


def test_sample_index_xy(dem):
    path, data = dem
    with rio.open(path) as ds:
        x, y = ds.xy(10, 20)
        assert (x, y) == (500000 + 20.5 * 30, 4100000 - 10.5 * 30)
        assert ds.index(x, y) == (10, 20)
        vals = list(ds.sample([(x, y), (0, 0)]))
        assert vals[0].tolist() == data[:, 10, 20].tolist()
        assert vals[1].tolist() == [-9999, -9999]
        w = ds.window(500300, 4099100, 501200, 4099700)
        assert w == Window(10.0, 10.0, 30.0, 20.0)
        assert ds.window_transform(w) == Affine(30, 0, 500300, 0, -30, 4099700)
        assert ds.window_bounds(w) == (500300, 4099100, 501200, 4099700)
        blocks = list(ds.block_windows(1))
        assert blocks[0] == ((0, 0), Window(0, 0, 64, 32))
        assert len(blocks) == 7 * 5


@pytest.mark.parametrize("masked", [False, True])
@pytest.mark.parametrize("batch, max_read", [(1 << 16, 1 << 24), (100, 1 << 24), (1 << 16, 0)])
def test_sample_reads_each_block_once_in_any_order(dem, monkeypatch, masked, batch, max_read):
    monkeypatch.setattr("terrio.rio.sample.BATCH", batch)
    monkeypatch.setattr("terrio.rio.sample.MAX_READ", max_read)
    path, data = dem
    rng = np.random.default_rng(0)
    # Some are outside the raster, and some are there twice.
    rows, cols = rng.integers(-5, 210, 500), rng.integers(-5, 310, 500)
    with rio.open(path) as ds:
        reads = []

        class Counted:
            def __getattr__(self, name):
                return getattr(ds, name)

            def read(self, indexes, window, masked):
                reads.append(window)
                return ds.read(indexes, window=window, masked=masked)

        points = (ds.xy(row, col) for row, col in zip(rows, cols, strict=True))
        values = list(sample_gen(Counted(), points, masked=masked))
        if batch > 500 and max_read:
            assert len(reads) == 7 * 5  # the file's blocks
        blocks = [(w.row_off // 32, w.col_off // 64) for w in reads[:35]]
        assert batch < 500 or blocks == sorted(blocks)
        for row, col, value in zip(rows, cols, values, strict=True):
            inside = 0 <= row < ds.height and 0 <= col < ds.width
            assert np.ma.getdata(value).tolist() == (
                data[:, row, col].tolist() if inside else [-9999, -9999]
            )
            assert isinstance(value, np.ma.MaskedArray) == masked
            assert value.base is None or value.base.size == value.size  # not its whole block


def test_write_roundtrip_profiles(tmp_path):
    data = np.arange(3 * 50 * 60, dtype="uint8").reshape(3, 50, 60)
    path = str(tmp_path / "rgb.tif")
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=60,
        height=50,
        count=3,
        dtype="uint8",
        crs="EPSG:4326",
        transform=rio.transform.from_origin(0, 50, 1, 1),
    ) as dst:
        dst.write(data)
    with rio.open(path) as ds:
        assert ds.colorinterp == (ColorInterp.red, ColorInterp.green, ColorInterp.blue)
        assert ds.profile["interleave"] == "pixel" and ds.profile["blockysize"] == 45
        assert np.array_equal(ds.read(), data)

    path = str(tmp_path / "band.tif")
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=60,
        height=50,
        count=2,
        dtype="float32",
        nodata=np.nan,
        interleave="band",
        tiled=True,
        blockxsize=32,
        blockysize=16,
        compress="lzw",
        predictor=3,
    ) as dst:
        dst.write(data[:2].astype("float32"))
    with rio.open(path) as ds:
        p = ds.profile
        assert (p["interleave"], p["blockxsize"], p["blockysize"], p["compress"]) == (
            "band",
            32,
            16,
            "lzw",
        )
        assert ds.tags(ns="IMAGE_STRUCTURE")["PREDICTOR"] == "3"
        assert math.isnan(ds.nodata)
        assert np.array_equal(ds.read(), data[:2].astype("float32"))


def test_write_misuse(tmp_path):
    path = str(tmp_path / "x.tif")
    with pytest.raises(TypeError):
        rio.open(path, "w", driver="GTiff", height=10, count=1, dtype="uint8")
    with pytest.raises(TypeError):
        rio.open(path, "w", driver="GTiff", width=10, height=10, count=1, dtype="foo")
    with pytest.raises(ValueError):
        rio.open(path, "w", driver="GTiff", width=10, height=10, count=1, dtype="uint8", nodata=300)
    with pytest.raises(RasterBlockError):
        rio.open(
            path,
            "w",
            driver="GTiff",
            width=40,
            height=40,
            count=1,
            dtype="uint8",
            tiled=True,
            blockxsize=10,
            blockysize=10,
        )
    with pytest.raises(ValueError):
        rio.open(path, "x")
    with pytest.raises(RasterioIOError):
        rio.open(str(tmp_path / "missing.tif"))
    with rio.open(path, "w", driver="GTiff", width=4, height=4, count=1, dtype="uint8") as dst:
        with pytest.raises(UnsupportedOperation):
            dst.read()
        with pytest.raises(ValueError):
            dst.write(np.zeros((2, 4, 4), "uint8"))


# The names of JPEG 2000 drivers, which the driver allow-list and `driver=` of a read take as JP2.
JPEG_2000_NAMES = ["JP2", "JP2OpenJPEG", "jp2openjpeg", "JPEG2000", "JP2KAK", "JP2ECW", "JP2MrSID"]
JP2_PIXELS = (np.arange(48 * 64) % 251).astype("uint8").reshape(1, 48, 64)
JP2_PROFILE = dict(width=64, height=48, count=1, dtype="uint8", crs="EPSG:32611", transform=T)


def _assert_written_as_jp2(path):
    """Asserts that `path` reads back as terrio's JP2, with `JP2_PIXELS`, its CRS and transform."""
    with rio.open(path) as ds:
        assert ds.driver == "JP2"
        assert np.array_equal(ds.read(), JP2_PIXELS)
        assert ds.crs.to_epsg() == 32611 and ds.transform == T


@pytest.mark.parametrize("driver", [None, *JPEG_2000_NAMES])
def test_jpeg_2000_is_written_by_extension_and_by_each_jpeg_2000_driver_name(tmp_path, driver):
    """A `.jp2` path opened for writing without a driver takes `JP2OpenJPEG` from its extension,
    and writes JPEG 2000, as each name of a JPEG 2000 driver does: all but `JP2` were refused with
    DriverCapabilityError. The file reads back as terrio's JP2."""
    path = str(tmp_path / "a.jp2")
    kwargs = {} if driver is None else {"driver": driver}
    with rio.open(path, "w", **JP2_PROFILE, **kwargs) as dst:
        dst.write(JP2_PIXELS)
    _assert_written_as_jp2(path)


@pytest.mark.parametrize("driver", [None, "JP2OpenJPEG", "JPEG2000"])
def test_shutil_copy_writes_jpeg_2000_by_extension_and_by_driver_name(tmp_path, driver):
    """`shutil.copy` to a `.jp2` path writes JPEG 2000 with the driver its extension gives,
    `JP2OpenJPEG`, or with a JPEG 2000 name given: it raised DriverRegistrationError."""
    src = str(tmp_path / "src.tif")
    with rio.open(src, "w", driver="GTiff", **JP2_PROFILE) as dst:
        dst.write(JP2_PIXELS)
    out = str(tmp_path / "copy.jp2")
    rio_shutil.copy(src, out, driver=driver)
    _assert_written_as_jp2(out)


def test_each_driver_of_the_extension_table_writes_when_terrio_writes_the_extension():
    """`driver_from_extension` names the driver that `open(..., "w")` and `shutil.copy` write with
    when none is given: each name in its table is accepted by `get_writer_for_driver` when a raster
    driver of this build writes pixel files with that extension, and refused when none does (`.img`
    without the `gdal` feature, and `.vrt` which references existing files rather than taking pixel
    writes). `.jp2`'s `JP2OpenJPEG` was refused."""
    rasters = [d for d in terrio.drivers() if d["kind"] == "raster"]
    for ext, driver in _EXTENSIONS.items():
        claiming = [d for d in rasters if ext[1:] in d["extensions"]]
        assert claiming, ext
        if any(d["write"] for d in claiming) and driver != "VRT":
            assert issubclass(get_writer_for_driver(driver), DatasetWriter), (ext, driver)
        else:
            with pytest.raises(DriverCapabilityError):
                get_writer_for_driver(driver)


@pytest.mark.parametrize("driver", ["OpenJPEG", "HDF5", "ESRI Shapefile"])
def test_a_name_no_raster_driver_writes_is_refused_before_writing(tmp_path, driver):
    """A name of no driver, of a raster driver that only reads (HDF5) or of a vector driver is
    refused by `open(..., "w")` and `shutil.copy`, and nothing is written."""
    src = str(tmp_path / "src.tif")
    with rio.open(src, "w", driver="GTiff", **JP2_PROFILE) as dst:
        dst.write(JP2_PIXELS)
    out = tmp_path / "a.jp2"
    with pytest.raises(DriverCapabilityError, match=f"Writer does not exist for driver: {driver}"):
        rio.open(str(out), "w", driver=driver, **JP2_PROFILE)
    with pytest.raises(DriverRegistrationError, match=f"Unrecognized driver: {driver}"):
        rio_shutil.copy(src, str(out), driver=driver)
    assert sorted(p.name for p in tmp_path.iterdir()) == ["src.tif"]


@pytest.mark.parametrize(
    "driver,canonical",
    [(" GTiff ", "GTiff"), ("GTiff ", "GTiff"), (" JP2OpenJPEG ", "JP2"), ("\tCOG", "COG")],
)
def test_padded_driver_names_are_resolved_before_writing(tmp_path, driver, canonical):
    """All writer entry points apply the same native driver-name normalization."""
    expected_cls = BufferedDatasetWriter if canonical in {"JP2", "COG"} else DatasetWriter
    assert get_writer_for_driver(driver) is expected_cls
    source = str(tmp_path / "src.tif")
    for writer in (rio.open, DatasetWriter):
        with writer(source, "w", driver=driver, **JP2_PROFILE) as dst:
            assert dst.driver == canonical
            dst.write(JP2_PIXELS)
    with rio.MemoryFile(ext=".tif") as memfile:
        with memfile.open(driver=driver, **JP2_PROFILE) as dst:
            assert dst.driver == canonical
            dst.write(JP2_PIXELS)
    target = str(tmp_path / "out.tif")
    rio_shutil.copy(source, target, driver=driver)
    with rio.open(target) as src:
        np.testing.assert_array_equal(src.read(), JP2_PIXELS)


def test_update_and_colormap(dem, tmp_path):
    path, data = dem
    with rio.open(path, "r+") as ds:
        ds.write(np.full((10, 10), 7, "int16"), 1, window=Window(0, 0, 10, 10))
        ds.update_tags(edited="yes")
    with rio.open(path) as ds:
        assert (ds.read(1, window=Window(0, 0, 10, 10)) == 7).all()
        assert ds.tags()["edited"] == "yes" and ds.overviews(1) == [2, 4]
        assert np.array_equal(ds.read(2), data[1])

    path = str(tmp_path / "pal.tif")
    with rio.open(path, "w", driver="GTiff", width=8, height=8, count=1, dtype="uint8") as dst:
        dst.write(np.arange(64, dtype="uint8").reshape(1, 8, 8))
        dst.write_colormap(1, {0: (255, 0, 0), 1: (0, 255, 0, 128)})
    with rio.open(path) as ds:
        cmap = ds.colormap(1)
        assert cmap[0] == (255, 0, 0, 255) and cmap[1] == (0, 255, 0, 255) and len(cmap) == 256
        assert ds.colorinterp == (ColorInterp.palette,)
        assert ds.transform == Affine.identity()


def test_memoryfile_and_file_objects(dem):
    path, data = dem
    with open(path, "rb") as f:
        raw = f.read()
    with rio.MemoryFile(raw) as mem, mem.open() as ds:
        assert np.array_equal(ds.read(), data)
    with rio.MemoryFile() as mem:
        with mem.open(driver="GTiff", width=10, height=5, count=1, dtype="uint8") as dst:
            dst.write(np.ones((1, 5, 10), "uint8"))
        assert len(mem) > 0
        buf = mem.read()
    with rio.open(io.BytesIO(buf)) as ds:
        assert ds.read().sum() == 50


def test_memoryfile_names_bytes_by_their_signature():
    """Bytes given without a file name or extension are named for the format they start with.

    PNG, JPEG and WebP bytes, named `.tif`, failed to open, from a MemoryFile or from a file object
    passed to `open`. Other bytes, and a MemoryFile created without bytes, are named `.tif`; an
    extension given is kept.
    """
    data = np.arange(3 * 6 * 8, dtype="uint8").reshape(3, 6, 8)
    for driver, ext in [("PNG", ".png"), ("JPEG", ".jpg"), ("WEBP", ".webp")]:
        with rio.MemoryFile() as mem:
            with mem.open(driver=driver, width=8, height=6, count=3, dtype="uint8") as dst:
                dst.write(data)
            raw = mem.read()
        with rio.MemoryFile(raw) as mem, mem.open() as ds:
            assert os.path.splitext(mem.name)[1] == ext
            assert ds.driver == driver and ds.read().shape == (3, 6, 8)
            if driver != "JPEG":
                assert np.array_equal(ds.read(), data)
        with rio.open(io.BytesIO(raw)) as ds:
            assert ds.driver == driver
        with rio.MemoryFile(raw, ext=".tif") as mem:
            assert mem.name.endswith(".tif")
    for mem in (rio.MemoryFile(b"not a raster"), rio.MemoryFile()):
        with mem:
            assert mem.name.endswith(".tif")


@pytest.fixture
def memfile_tmp(tmp_path, monkeypatch):
    """An empty directory that `tempfile`, and so `MemoryFile`, takes as TMPDIR in the test."""
    path = tmp_path / "tmpdir"
    path.mkdir()
    monkeypatch.setattr(tempfile, "tempdir", str(path))
    return path


def _dem_bytes(dem):
    """The `dem` GeoTIFF's bytes, and the same file as `dem.tif` in a zip archive's bytes."""
    path, _ = dem
    with open(path, "rb") as f:
        raw = f.read()
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("dem.tif", raw)
    return raw, buf.getvalue()


def _open_and_drop(variant, raw, zipped, data, tmp):
    """Makes one MemoryFile (or ZipMemoryFile), uses it, and drops it unclosed on return.

    Returns:
        list: The entries of `tmp` while it was in use.
    """
    if variant == "failed-init":
        with pytest.raises(TypeError):
            rio.MemoryFile("not bytes")
        return []
    if variant == "unopened":
        mf = rio.MemoryFile(raw)
    elif variant == "read":
        ds = rio.MemoryFile(raw).open()
        assert np.array_equal(ds.read(), data)
    elif variant == "written":
        dst = rio.MemoryFile().open(driver="GTiff", width=8, height=4, count=1, dtype="uint8")
        dst.write(np.ones((1, 4, 8), "uint8"))
    elif variant == "zip":
        ds = ZipMemoryFile(zipped).open("dem.tif")
        assert np.array_equal(ds.read(), data)
    else:
        mf = rio.MemoryFile(b"not a raster")
        with pytest.raises(RasterioIOError):
            mf.open()
    return os.listdir(tmp)


@pytest.mark.parametrize(
    "variant", ["unopened", "read", "written", "zip", "failed-open", "failed-init"]
)
def test_memoryfile_dropped_unclosed_leaves_nothing(dem, memfile_tmp, variant):
    """MemoryFiles dropped without `close()` leave nothing in TMPDIR once collected.

    The other tests close every MemoryFile, in `with` blocks. This catches a directory removed by
    `close()` only: 100 MemoryFiles dropped unclosed left 100 directories (424,200 bytes) where
    rasterio's, in GDAL's `/vsimem/`, leave nothing. `failed-init` catches a removal set up only
    once the bytes are written: a constructor failing in between left its directory.
    """
    raw, zipped = _dem_bytes(dem)
    seen = set()
    for _ in range(20):
        seen.update(_open_and_drop(variant, raw, zipped, dem[1], memfile_tmp))
    gc.collect()
    assert sorted(os.listdir(memfile_tmp)) == []
    if variant != "failed-init":
        # Each file had a directory of its own there while in use.
        assert len(seen) == 20 and all(n.startswith("terrio-memfile-") for n in seen)


_EXIT_CHILD = """
import json, os, sys
import numpy as np
import terrio.rio as rio

with open(sys.argv[1], "rb") as f:
    raw = f.read()
unopened = rio.MemoryFile(raw)
reader = rio.MemoryFile(raw).open()
reader.read(1)
writer = rio.MemoryFile().open(driver="GTiff", width=8, height=4, count=1, dtype="uint8")
writer.write(np.ones((1, 4, 8), "uint8"))
failed = rio.MemoryFile(b"not a raster")
try:
    failed.open()
except Exception:
    pass
print(json.dumps(sorted(os.listdir(os.environ["TMPDIR"]))))
"""


def test_memoryfile_unclosed_at_exit_leaves_nothing(dem, tmp_path):
    """A process exiting with MemoryFiles it never closed, a dataset of one still open, leaves
    nothing in its TMPDIR.

    Catches a removal left to garbage collection alone: what is still referenced when the
    interpreter exits is not collected, and an unclosed MemoryFile left its bytes in TMPDIR after
    the process ended. The in-process tests do not see the exit.
    """
    tmpdir = tmp_path / "tmpdir"
    tmpdir.mkdir()
    p = subprocess.run(
        [sys.executable, "-c", _EXIT_CHILD, dem[0]],
        capture_output=True,
        text=True,
        timeout=300,
        env=dict(os.environ, TMPDIR=str(tmpdir)),
    )
    assert p.returncode == 0, p.stderr[-2000:]
    before_exit = json.loads(p.stdout.strip().splitlines()[-1])
    assert len(before_exit) == 4 and all(n.startswith("terrio-memfile-") for n in before_exit)
    assert sorted(os.listdir(tmpdir)) == []


def test_memoryfile_close_twice(dem, memfile_tmp):
    """`close()` twice is fine, and neither it nor the collection of the closed file removes what
    is at the file's path afterwards.

    The other tests close each MemoryFile once. This catches a `close()` that removes its
    directory again each time it is called, or a removal on collection still armed after
    `close()`: once the file is closed, a directory at that path is someone else's.
    """
    raw, _ = _dem_bytes(dem)
    mf = rio.MemoryFile(raw)
    where = os.path.dirname(mf.name)
    assert os.listdir(memfile_tmp) == [os.path.basename(where)]
    mf.close()
    assert mf.closed and os.listdir(memfile_tmp) == []
    os.mkdir(where)
    with open(os.path.join(where, "theirs.txt"), "w") as f:
        f.write("not the MemoryFile's")
    mf.close()
    mf.__exit__(None, None, None)
    assert mf.closed
    with pytest.raises(OSError):
        mf.open()
    del mf
    gc.collect()
    assert os.listdir(where) == ["theirs.txt"]


def test_dataset_outlives_dropped_memoryfile(dem, memfile_tmp):
    """A dataset opened from a MemoryFile dropped unclosed reads on, its file still on disk,
    until the dataset is closed or dropped; then the directory goes.

    rasterio's datasets read on when their MemoryFile is dropped. This catches a removal when
    the MemoryFile is collected while a dataset opened from it is in use (on Linux the open handle
    still reads, so the file's presence is checked as well), a writer then failing to write its
    file when closed, and a closed dataset keeping the directory.
    """
    raw, zipped = _dem_bytes(dem)
    data = dem[1]
    ds = rio.MemoryFile(raw).open()
    gc.collect()
    assert os.path.dirname(os.path.dirname(ds.name)) == str(memfile_tmp)
    assert os.path.isfile(ds.name)
    assert np.array_equal(ds.read(), data)
    window = ds.read(2, window=Window(250, 150, 51, 53))
    assert np.array_equal(window, data[1, 150:203, 250:301])
    del ds
    gc.collect()
    assert os.listdir(memfile_tmp) == []

    zds = ZipMemoryFile(zipped).open("dem.tif")
    gc.collect()
    assert os.path.isfile(zds.name.split("!")[0])
    assert np.array_equal(zds.read(), data)
    zds.close()
    gc.collect()
    assert os.listdir(memfile_tmp) == []
    del zds

    dst = rio.MemoryFile().open(driver="GTiff", width=8, height=4, count=1, dtype="uint8")
    gc.collect()
    assert len(os.listdir(memfile_tmp)) == 1
    dst.write(np.full((1, 4, 8), 3, "uint8"))
    dst.close()
    gc.collect()
    assert os.listdir(memfile_tmp) == []


_FORK_CHILD = """
import gc, json, os, sys
import terrio.rio as rio

with open(sys.argv[1], "rb") as f:
    mf = rio.MemoryFile(f.read())
where = os.path.dirname(mf.name)
out = {}
for how in ("collect", "close", "exit"):
    sys.stdout.flush()
    pid = os.fork()
    if pid == 0:
        if how == "collect":
            del mf
            gc.collect()
        elif how == "close":
            mf.close()
        if how != "exit":
            os._exit(0)
        sys.exit(0)
    out[how] = [os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]), os.path.isdir(where)]
try:
    with mf.open() as ds:
        out["sum"] = int(ds.read(1).sum())
except Exception as e:
    out["sum"] = f"{type(e).__name__}: {e}"
print(json.dumps(out))
"""


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork()")
def test_memoryfile_forked_child_leaves_parent_files(dem, tmp_path):
    """A forked child that drops, closes or exits with its copy of a MemoryFile leaves the
    directory to its parent, which reads on and removes it at its own exit.

    Catches a removal run by every process holding a copy: a forked worker (multiprocessing,
    a server forking after loading) would delete its parent's file. The other tests run in one
    process.
    """
    tmpdir = tmp_path / "tmpdir"
    tmpdir.mkdir()
    p = subprocess.run(
        [sys.executable, "-c", _FORK_CHILD, dem[0]],
        capture_output=True,
        text=True,
        timeout=300,
        env=dict(os.environ, TMPDIR=str(tmpdir)),
    )
    assert p.returncode == 0, p.stderr[-2000:]
    out = json.loads(p.stdout.strip().splitlines()[-1])
    expected = {"collect": [0, True], "close": [0, True], "exit": [0, True]}
    assert out == {**expected, "sum": int(dem[1][0].sum())}
    assert os.listdir(tmpdir) == []


def test_transform_and_windows():
    t = rio.transform.from_bounds(0, 0, 100, 50, 200, 100)
    assert t == Affine(0.5, 0, 0, 0, -0.5, 50)
    assert rio.transform.rowcol(t, 10.2, 40.1) == (19, 20)
    assert rio.transform.xy(t, 0, 0, offset="ul") == (0.0, 50.0)
    assert rio.transform.array_bounds(100, 200, t) == (0, 0, 100, 50)
    with pytest.raises(TypeError):
        rio.transform.guard_transform((0, 1, 0, 0, 0, -1))
    a, b = Window(0, 0, 10, 10), Window(5, 5, 10, 10)
    assert rio.windows.intersection(a, b) == Window(5, 5, 5, 5)
    assert rio.windows.union(a, b) == Window(0, 0, 15, 15)
    assert not rio.windows.intersect(a, Window(20, 20, 1, 1))
    with pytest.raises(WindowError):
        rio.windows.intersection(a, Window(20, 20, 1, 1))
    w = Window(1.6, 2.2, 3.4, 4.6)
    assert w.round_offsets() == Window(1, 2, 3.4, 4.6)
    assert w.round_lengths() == Window(1.6, 2.2, 3, 5)
    assert w.toslices() == (slice(2, 7), slice(1, 5))
    assert Window.from_slices((-3, None), (0, 5), height=10, width=10) == Window(0, 7, 5, 3)


def test_crs():
    c = rio.CRS.from_epsg(32611)
    assert c.to_epsg() == 32611 and c.to_string() == "EPSG:32611"
    assert c.is_projected and not c.is_geographic
    assert c.linear_units == "metre" and c.linear_units_factor == ("metre", 1.0)
    assert c.to_dict() == {
        "proj": "utm",
        "zone": 11,
        "datum": "WGS84",
        "units": "m",
        "no_defs": True,
    }
    g = rio.CRS.from_user_input("EPSG:4326")
    assert g.is_geographic and g == 4326 and g != c
    assert g.units_factor == ("degree", math.pi / 180)
    assert (
        rio.CRS.from_string("+proj=utm +zone=13 +datum=WGS84 +units=m +no_defs").to_epsg() == 32613
    )
    assert rio.CRS.from_wkt(c.to_wkt()) == c
    with pytest.raises(CRSError):
        rio.CRS.from_string("not a crs")
    with pytest.raises(CRSError):
        _ = g.linear_units_factor


@pytest.mark.parametrize("code", [np.int64(4326), np.int32(4326), np.uint16(4326)])
def test_crs_reads_numpy_integer_as_epsg_code(code):
    # File attributes, such as a NetCDF `crs` attribute, come back as NumPy integers.
    assert rio.CRS.from_user_input(code).to_string() == "EPSG:4326"
    assert rio.CRS.from_epsg(4326) == code


@pytest.mark.parametrize("value", [True, np.bool_(True)])
def test_crs_refuses_boolean_as_epsg_code(value):
    with pytest.raises(CRSError, match="CRS is invalid"):
        rio.CRS.from_user_input(value)


def test_features():
    geoms = [
        {
            "type": "Polygon",
            "coordinates": [
                [
                    (500000, 4100000),
                    (500300, 4100000),
                    (500300, 4099700),
                    (500000, 4099700),
                    (500000, 4100000),
                ]
            ],
        },
        ({"type": "Point", "coordinates": (500615, 4099385)}, 5),
    ]
    a = features.rasterize(geoms, out_shape=(30, 30), transform=T)
    assert a.dtype == np.int64 and a[:10, :10].sum() == 100 and a[20, 20] == 5
    m = features.geometry_mask([geoms[0]], (30, 30), T, invert=True)
    assert m.dtype == bool and m.sum() == 100
    arr = np.zeros((6, 6), "uint8")
    arr[1:3, 1:4] = 2
    shapes = list(features.shapes(arr, transform=T))
    assert sorted(v for _, v in shapes) == [0.0, 2.0]
    assert features.bounds(geoms[0]) == (500000, 4099700, 500300, 4100000)


@pytest.mark.parametrize(
    "values, dtype",
    [
        ([3, -7, 300], "int16"),
        ([2**40 + 3, -1, 2**33], "int64"),
        ([2**63 + 5, 1, 2**63 + 9], "uint64"),
        ([1.5, -2.25, float("nan")], "float32"),
        ([1, 2.5, 3], None),
        ([-0.0, 0.0, -0.0], "float64"),
    ],
)
def test_rasterize_overlapping_shapes_match_burning_one_by_one(values, dtype):
    # Later shapes win where they overlap.
    T = Affine(1, 0, 0, 0, -1, 40)

    def square(x, y, size):
        ring = [(x, y), (x + size, y), (x + size, y - size), (x, y - size), (x, y)]
        return {"type": "Polygon", "coordinates": [ring]}

    geoms = [square(2, 38, 20), square(10, 30, 20), square(15, 25, 3)]
    shapes = list(zip(geoms, values, strict=True))
    for all_touched in (False, True):
        got = features.rasterize(
            shapes, out_shape=(40, 40), transform=T, dtype=dtype, all_touched=all_touched
        )
        if dtype is not None:
            assert got.dtype == np.dtype(dtype)
        want = np.zeros((40, 40), dtype=got.dtype)
        for g, v in shapes:
            hit = features.geometry_mask([g], (40, 40), T, all_touched=all_touched, invert=True)
            want[hit] = v
        np.testing.assert_array_equal(got, want)
        np.testing.assert_array_equal(np.signbit(got), np.signbit(want))


def test_rasterize_keeps_the_sign_of_zero_in_object_values():
    # Decimal values give an object raster; -0 and 0 are two values, and the last shape wins.
    from decimal import Decimal

    T = Affine(1, 0, 0, 0, -1, 10)
    first = {"type": "Polygon", "coordinates": [[(0, 10), (6, 10), (6, 4), (0, 4), (0, 10)]]}
    last = {"type": "Polygon", "coordinates": [[(2, 8), (8, 8), (8, 2), (2, 2), (2, 8)]]}
    got = features.rasterize(
        [(first, Decimal("-0")), (last, Decimal("0"))], out_shape=(10, 10), transform=T
    )
    assert math.copysign(1, got[0, 0]) == -1 and math.copysign(1, got[4, 4]) == 1


def test_rasterize_burns_values_as_rasterio():
    # rasterio 1.5.2 (GDAL) burns values through float64: NaN as 0, rounded half away from zero,
    # clamped to an integer dtype's range, overflowing floats to infinity. Recorded with rasterio
    # 1.5.2 on NumPy 2.5.4, except integers above 2**52, which stay exact here (below). Left out:
    # values of 2**64 and above into uint64 (GDAL burns 0, terrio the maximum).
    T = Affine(1, 0, 0, 0, -1, 4)
    left = {"type": "Polygon", "coordinates": [[(0, 0), (2, 0), (2, 4), (0, 4), (0, 0)]]}
    right = {"type": "Polygon", "coordinates": [[(2, 0), (4, 0), (4, 4), (2, 4), (2, 0)]]}
    cases = [
        ((9223372036854775813, 1), "uint64", [9223372036854775813, 1]),
        ((9223372036854775813, -1), "int64", [9223372036854775807, -1]),
        ((300, 1), "uint8", [255, 1]),
        ((2.5, 1), "uint8", [3, 1]),
        ((-2.5, 1), "int16", [-3, 1]),
        ((-1.5, 1), "int16", [-2, 1]),
        ((0.5, 1), "uint8", [1, 1]),
        ((1.5, 1), "uint8", [2, 1]),
        ((-0.4, 1), "uint8", [0, 1]),
        ((math.nan, 1), "int32", [0, 1]),
        ((math.inf, 1), "int32", [2147483647, 1]),
        ((-math.inf, 1), "uint16", [0, 1]),
        ((np.float64(2**63), 1), "int64", [9223372036854775807, 1]),
        ((np.int64(300), 1), "uint8", [255, 1]),
        ((-1, 1), "uint64", [0, 1]),
        ((1e40, 1), "float32", [float("inf"), 1.0]),
        ((-1e40, 1), "float32", [float("-inf"), 1.0]),
        ((math.nan, 1), "float32", [float("nan"), 1.0]),
        ((0.1, 1), "float32", [0.10000000149011612, 1.0]),
        ((9007199254740993, 1), "float64", [9007199254740992.0, 1.0]),
        ((-9223372036854775818, 1), "int64", [-9223372036854775808, 1]),
        ((70000.7, -3), "int16", [32767, -3]),
        ((True, 2), "uint8", [1, 2]),
        # Integers stay exact where GDAL rounds them through float64 (2**52 + 3 as 2**52 + 4,
        # 2**53 + 1 and 2**53 + 3 alike): the differences from rasterio.
        ((2**52 + 3, 1), "int64", [4503599627370499, 1]),
        ((2**53 - 1, 1), "int64", [9007199254740991, 1]),
        ((2**53 + 1, 2**53 + 3), "int64", [9007199254740993, 9007199254740995]),
        # Floats round by adding 0.5 in float64, as in GDAL.
        ((4503599627370495.5, 1), "int64", [4503599627370496, 1]),
    ]
    for values, dtype, expected in cases:
        got = features.rasterize(
            list(zip((left, right), values, strict=True)),
            out_shape=(4, 4),
            transform=T,
            dtype=dtype,
        )
        assert got.dtype == np.dtype(dtype)
        np.testing.assert_array_equal(
            got[0, ::2], np.array(expected, dtype=dtype), err_msg=f"{values} {dtype}"
        )


def test_warp_merge_mask(dem, tmp_path):
    path, data = dem
    with rio.open(path) as ds:
        t, w, h = warp.calculate_default_transform(
            ds.crs, "EPSG:4326", ds.width, ds.height, *ds.bounds
        )
        assert t.a > 0 and w > 0 and h > 0
        dst = np.zeros((2, h, w), "int16")
        warp.reproject(rio.band(ds, [1, 2]), dst, dst_transform=t, dst_crs="EPSG:4326")
        assert (dst != 0).any()
        out, ot = warp.reproject(
            ds.read(1),
            src_transform=ds.transform,
            src_crs=ds.crs,
            dst_crs="EPSG:4326",
            src_nodata=-9999,
        )
        assert out.shape[1:] == (h, w) and ot == t
        xs, ys = warp.transform("EPSG:32611", "EPSG:4326", [500000], [4100000])
        assert abs(xs[0] + 117) < 1e-9 and 37 < ys[0] < 37.1
        with rio.vrt.WarpedVRT(ds, crs="EPSG:4326") as vrt:
            assert vrt.shape == (h, w) and vrt.read().shape == (2, h, w)
        merged, mt = merge.merge([ds, ds], res=60)
        assert merged.shape == (2, 102, 150) and mt.a == 60
        poly = {
            "type": "Polygon",
            "coordinates": [
                [(500300, 4099700), (501000, 4099700), (501000, 4099000), (500300, 4099700)]
            ],
        }
        masked, transform = rio.mask.mask(ds, [poly], crop=True)
        assert masked.shape[0] == 2 and transform.c == 500300


def test_reproject_of_a_band_window_runs_without_affine_matmul(dem, monkeypatch):
    # affine 2, which the requirement allows, has no `@` for transforms.
    path, data = dem
    with rio.open(path) as ds:
        # A destination over a part of the source, so that only a window of it is read.
        t = Affine(T.a, 0.0, T.c + 40 * T.a, 0.0, T.e, T.f + 30 * T.e)
        expected = np.zeros((20, 25), "int16")
        warp.reproject(ds.read(1), expected, src_transform=ds.transform, src_crs=ds.crs,
                       dst_transform=t, dst_crs=ds.crs)  # fmt: skip
        monkeypatch.delattr(Affine, "__matmul__", raising=False)
        monkeypatch.delattr(Affine, "__rmatmul__", raising=False)
        dst = np.zeros((20, 25), "int16")
        warp.reproject(rio.band(ds, 1), dst, dst_transform=t, dst_crs=ds.crs)
    np.testing.assert_array_equal(dst, expected)
    assert (dst != 0).any()


def test_rotated_destination_grids(dem):
    """A rotated output transform is warped, not dropped: by reproject and WarpedVRT alike."""
    path, data = dem
    th = math.radians(30)
    t = Affine(
        40 * math.cos(th), 40 * math.sin(th), 501500, 40 * math.sin(th), -40 * math.cos(th), 4098500
    )
    north_up = Affine(t.a, 0, t.c, 0, t.e, t.f)
    with rio.open(path) as ds:
        dst = np.zeros((2, 64, 64), "int16")
        _, out_t = warp.reproject(rio.band(ds, [1, 2]), dst, dst_transform=t, dst_crs=ds.crs)
        assert out_t == t
        flat = np.zeros((2, 64, 64), "int16")
        warp.reproject(rio.band(ds, [1, 2]), flat, dst_transform=north_up, dst_crs=ds.crs)
        assert (dst != flat).sum() > 1000
        # Output pixel (c, r) is the source pixel under its centre, by nearest neighbour.
        inv = ~ds.transform
        for c, r in [(0, 0), (63, 0), (0, 63), (40, 21)]:
            sc, sr = (int(v) for v in inv * (t * (c + 0.5, r + 0.5)))
            assert dst[0, r, c] == data[0, sr, sc]
        with rio.vrt.WarpedVRT(ds, crs=ds.crs, transform=t, width=64, height=64) as vrt:
            assert vrt.transform == t
            assert np.array_equal(vrt.read(), dst)
            assert np.array_equal(vrt.read(1, window=Window(10, 20, 30, 15)), dst[0, 20:35, 10:40])


def test_warped_vrt_reads_only_the_source_it_needs(dem):
    """A small WarpedVRT over a lazy source warps from the windows it needs, never reading the
    whole source, and gives what warping the source in memory gives."""
    path, _ = dem
    grid = dict(
        crs="EPSG:32611", transform=Affine(17, 0, 501000, 0, -17, 4098000), width=40, height=30
    )
    with rio.open(path) as ds:
        expected = np.zeros((2, 30, 40), "int16")
        warp.reproject(
            ds.read(),
            expected,
            src_transform=ds.transform,
            src_crs=ds.crs,
            src_nodata=-9999,
            dst_transform=grid["transform"],
            dst_crs=grid["crs"],
            dst_nodata=-9999,
            resampling=Resampling.cubic,
        )
        vrt = rio.vrt.WarpedVRT(ds, resampling=Resampling.cubic, **grid)

        def no_full_read(*args, **kwargs):
            raise AssertionError("the whole source was read")

        ds.read = no_full_read
        assert np.array_equal(vrt.read(), expected)


@pytest.mark.parametrize(
    "crs, transform, size",
    [
        ("EPSG:32611", Affine(10, 0, 503010, 0, -10, 4097020), (50, 40)),  # upsampled inside
        ("EPSG:32611", Affine(60, 0, 501000, 0, -60, 4099000), (40, 30)),  # downsampled
        ("EPSG:32611", Affine(10, 0, 508500, 0, -10, 4094100), (90, 70)),  # over the edges
        ("EPSG:32611", Affine(10, 0, 600000, 0, -10, 4000000), (20, 20)),  # outside
        ("EPSG:4326", Affine(0.0002, 0, -116.96, 0, -0.0002, 37.03), (60, 50)),
        ("EPSG:32612", Affine(25, 0, -31000, 0, -25, 4115000), (60, 50)),  # the next zone
    ],
)
@pytest.mark.parametrize(
    "resampling",
    [
        Resampling.nearest,
        Resampling.bilinear,
        Resampling.cubic,
        Resampling.lanczos,
        Resampling.average,
        Resampling.mode,
        Resampling.max,
    ],
)
def test_reproject_of_a_band_reads_only_the_source_it_needs(dem, crs, transform, size, resampling):
    """A band warped into a given grid reads only its source window, as GDAL's warper does,
    and gives what warping the whole band in memory gives."""
    path, _ = dem
    w, h = size
    with rio.open(path) as ds:
        expected = np.zeros((2, h, w), "int16")
        warp.reproject(
            ds.read(),
            expected,
            src_transform=ds.transform,
            src_crs=ds.crs,
            src_nodata=ds.nodata,
            dst_transform=transform,
            dst_crs=crs,
            resampling=resampling,
        )
        full_read = ds.read

        def window_read(*args, **kwargs):
            assert kwargs.get("window") is not None, "the whole band was read"
            return full_read(*args, **kwargs)

        ds.read = window_read
        out = np.zeros((2, h, w), "int16")
        warp.reproject(
            rio.band(ds, [1, 2]), out, dst_transform=transform, dst_crs=crs, resampling=resampling
        )
        assert np.array_equal(out, expected)


def _reproject_band_and_array(path, out_shape, dtype="float32", **kw):
    """`reproject` of a dataset's band, and of its pixels read whole, into arrays of a shape."""
    with rio.open(path) as ds:
        whole = np.zeros(out_shape, dtype)
        src_crs = kw.pop("array_src_crs", ds.crs)
        warp.reproject(ds.read(1), whole, src_transform=ds.transform, src_crs=src_crs, **kw)
        band = np.zeros(out_shape, dtype)
        warp.reproject(rio.band(ds, 1), band, **kw)
    return band, whole


def test_reproject_of_a_band_without_a_crs_or_a_dst_crs(dem, tmp_path):
    """A georeferenced band without a CRS is warped in the destination CRS, and a band warped
    into a dataset's band without `dst_crs` into that dataset's CRS, as rasterio does."""
    path, _ = dem
    t = Affine(10, 0, 503010, 0, -10, 4097020)
    plain = str(tmp_path / "nocrs.tif")
    with rio.open(path) as ds:
        profile = dict(ds.profile, crs=None, count=1)
        with rio.open(plain, "w", **profile) as dst:
            dst.write(ds.read(1), 1)
    band, whole = _reproject_band_and_array(
        plain,
        (40, 50),
        dst_transform=t,
        dst_crs="EPSG:32611",
        array_src_crs="EPSG:32611",
        resampling=Resampling.bilinear,
    )
    assert np.array_equal(band, whole)

    # It was warped into the source's CRS, where the geographic grid covers nothing.
    gt = Affine(0.0002, 0, -116.96, 0, -0.0002, 37.03)
    profile = dict(driver="GTiff", width=60, height=50, count=1, dtype="float32")
    target = str(tmp_path / "geographic.tif")
    with rio.open(target, "w", crs="EPSG:4326", transform=gt, **profile):
        pass
    with rio.open(path) as ds:
        expected = np.zeros((50, 60), "float32")
        warp.reproject(
            ds.read(1),
            expected,
            src_transform=ds.transform,
            src_crs=ds.crs,
            src_nodata=ds.nodata,
            dst_transform=gt,
            dst_crs="EPSG:4326",
            resampling=Resampling.cubic,
        )
        with rio.open(target, "r+") as dst:
            warp.reproject(rio.band(ds, 1), rio.band(dst, 1), resampling=Resampling.cubic)
    with rio.open(target) as dst:
        assert np.array_equal(dst.read(1), expected)
    assert np.count_nonzero(expected != ds.nodata) > 0


@pytest.mark.parametrize("periodic", [None, False, True])
@pytest.mark.parametrize("resampling", [Resampling.bilinear, Resampling.cubic])
def test_reproject_of_a_global_band_across_the_antimeridian(tmp_path, periodic, resampling):
    """A band of a full-turn geographic source warped across its stored edge reads the window
    the warp's `periodic_longitude` needs."""
    path = str(tmp_path / "global.tif")
    yy, xx = np.mgrid[0:180, 0:360]
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=360,
        height=180,
        count=1,
        dtype="float32",
        crs="EPSG:4326",
        transform=Affine(1, 0, -180, 0, -1, 90),
    ) as dst:
        dst.write((xx * 7 + yy * 3).astype("float32"), 1)
    band, whole = _reproject_band_and_array(
        path,
        (20, 40),
        dst_transform=Affine(0.25, 0, 175, 0, -0.25, 10),
        dst_crs="EPSG:4326",
        resampling=resampling,
        periodic_longitude=periodic,
    )
    assert np.array_equal(band, whole)


def test_env_and_session():
    import os

    from terrio import _terrio

    with rio.Env(GDAL_HTTP_TIMEOUT=17, AWS_NO_SIGN_REQUEST=True) as env:
        # GDAL's thread-local options, as rasterio sets them: the process environment is untouched.
        assert _terrio.config_get("GDAL_HTTP_TIMEOUT") == "17"
        assert _terrio.config_get("AWS_NO_SIGN_REQUEST") == "ON"
        assert os.environ.get("GDAL_HTTP_TIMEOUT") != "17"
        assert rio.env.getenv()["GDAL_HTTP_TIMEOUT"] == 17
        assert env.drivers()
    assert _terrio.config_get("GDAL_HTTP_TIMEOUT") != "17"
    s = rio.session.AWSSession(
        aws_access_key_id="a", aws_secret_access_key="b", region_name="us-west-2"
    )
    assert s.get_credential_options() == {
        "AWS_ACCESS_KEY_ID": "a",
        "AWS_SECRET_ACCESS_KEY": "b",
        "AWS_REGION": "us-west-2",
    }


def test_defenv_starts_a_default_environment_once():
    from concurrent.futures import ThreadPoolExecutor

    from terrio import _terrio

    def run():
        # odc-stac starts one per read thread: rasterio.env.defenv(), then hasenv()/getenv().
        assert not rio.env.hasenv()
        before = _terrio.config_get("GDAL_HTTP_TIMEOUT")
        rio.env.defenv(GDAL_HTTP_TIMEOUT=17)
        assert rio.env.hasenv()
        assert _terrio.config_get("GDAL_HTTP_TIMEOUT") == "17"
        rio.env.defenv(GDAL_HTTP_TIMEOUT=99)  # an existing environment is kept, as in rasterio
        assert rio.env.getenv() == {"GDAL_HTTP_TIMEOUT": 17}
        rio.env.delenv()
        assert not rio.env.hasenv()
        assert _terrio.config_get("GDAL_HTTP_TIMEOUT") == before

    with ThreadPoolExecutor(1) as pool:
        pool.submit(run).result()
    assert not rio.env.hasenv()


def test_plot(dem):
    plt = pytest.importorskip("matplotlib.pyplot")
    import matplotlib

    matplotlib.use("Agg")
    from terrio.rio import plot

    path, _ = dem
    with rio.open(path) as ds, warnings.catch_warnings():
        warnings.simplefilter("ignore")
        fig, ax = plt.subplots()
        assert plot.show(ds, ax=ax, title="dem") is ax
        plot.show_hist(ds, ax=ax)
        plt.close(fig)


def test_profile_classes():
    p = rio.profiles.DefaultGTiffProfile(count=3)
    assert p["tiled"] is True and p["count"] == 3 and p["dtype"] == "uint8"
    with pytest.raises(TypeError):
        p["affine"] = Affine.identity()
    assert json.dumps(dict(p))


def test_rotated_gcps_rpcs_masks(tmp_path):
    rot = Affine(10, 2, 500000, 1.5, -10, 4100000)
    data = (np.arange(3 * 40 * 50).reshape(3, 40, 50) % 251).astype("uint8")
    path = str(tmp_path / "rot.tif")
    with rio.open(
        path, "w", width=50, height=40, count=3, dtype="uint8", crs="EPSG:32611", transform=rot
    ) as dst:
        dst.write(data)
    with rio.open(path) as ds:
        assert ds.transform == rot and np.array_equal(ds.read(), data)
        assert ds.res == pytest.approx((math.hypot(10, 1.5), math.hypot(2, 10)))
    from terrio.rio.control import GroundControlPoint
    from terrio.rio.rpc import RPC

    gcps = [
        GroundControlPoint(row=r, col=c, x=500000 + c * 10, y=4100000 - r * 10)
        for r in (0, 40)
        for c in (0, 50)
    ]
    path = str(tmp_path / "gcps.tif")
    with rio.open(
        path, "w", width=50, height=40, count=1, dtype="uint8", gcps=gcps, crs="EPSG:32611"
    ) as dst:
        dst.write(data[:1])
    with rio.open(path) as ds:
        got, crs = ds.gcps
        assert [(g.row, g.col, g.x, g.y) for g in got] == [(g.row, g.col, g.x, g.y) for g in gcps]
        assert crs.to_epsg() == 32611 and ds.crs is None
        out, t = warp.reproject(rio.band(ds, 1), dst_crs="EPSG:32611")
        assert out.shape[-2:] == (40, 50) and t.a == pytest.approx(10.0)
    vals = [float(i) for i in range(92)]
    path = str(tmp_path / "rpc.tif")
    with rio.open(path, "w", driver="GTiff", width=5, height=4, count=1, dtype="uint8") as dst:
        dst.write(np.zeros((1, 4, 5), "uint8"))
        dst.rpcs = RPC.from_tiff_tag(vals)
    with rio.open(path) as ds:
        assert ds.rpcs.to_tiff_tag() == vals
    mask = np.full((40, 50), 255, np.uint8)
    mask[5:9, 3:20] = 0
    path = str(tmp_path / "mask.tif")
    with rio.open(
        path,
        "w",
        width=50,
        height=40,
        count=3,
        dtype="uint8",
        tiled=True,
        blockxsize=16,
        blockysize=16,
    ) as dst:
        dst.write(data)
        dst.write_mask(mask)
    with rio.open(path) as ds:
        assert ds.mask_flag_enums[0] == [MaskFlags.per_dataset]
        assert np.array_equal(ds.dataset_mask(), mask)
        assert ds.read(1, masked=True).mask.sum() == (mask == 0).sum()


def test_per_band_nodata_shutil_stack(tmp_path):
    from terrio.rio import shutil as rshutil
    from terrio.rio.stack import stack

    path = str(tmp_path / "a.tif")
    data = np.arange(2 * 10 * 12, dtype="uint8").reshape(2, 10, 12)
    with rio.open(
        path, "w", width=12, height=10, count=2, dtype="uint8", crs="EPSG:32611", transform=T
    ) as dst:
        dst.write(data)
    with open(path + ".aux.xml", "w") as f:
        f.write(
            '<PAMDataset><PAMRasterBand band="2"><NoDataValue>130</NoDataValue>'
            "</PAMRasterBand></PAMDataset>"
        )
    with rio.open(path) as ds:
        assert ds.nodatavals == (None, 130.0)
        assert ds.read(masked=True).mask.sum() == 1
    assert rshutil.exists(path) and not rshutil.exists(str(tmp_path / "no.tif"))
    copy = str(tmp_path / "b.tif")
    rshutil.copy(path, copy, compress="deflate")
    with rio.open(copy) as ds:
        assert np.array_equal(ds.read(), data) and ds.compression.name == "deflate"
    rshutil.copyfiles(path, str(tmp_path / "c.tif"))
    assert (tmp_path / "c.tif.aux.xml").exists()
    rshutil.delete(str(tmp_path / "c.tif"))
    assert not (tmp_path / "c.tif").exists() and not (tmp_path / "c.tif.aux.xml").exists()
    with pytest.raises(RasterioIOError):
        rshutil.delete(str(tmp_path / "c.tif"))
    arr, t = stack([path, copy], indexes=[1, [1, 2]])
    assert arr.shape == (3, 10, 12) and t == T
    assert np.array_equal(arr[1:], data)


def test_streaming_writes(tmp_path, monkeypatch):
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1000")
    data = (np.arange(2 * 300 * 400) % 65000).astype("uint16").reshape(2, 300, 400)
    mask = np.full((300, 400), 255, np.uint8)
    mask[100:110] = 0
    for kw in (
        {},
        dict(tiled=True, blockxsize=64, blockysize=32, compress="deflate"),
        dict(interleave="band", compress="lzw"),
    ):
        path = str(tmp_path / "s.tif")
        with rio.open(
            path,
            "w",
            width=400,
            height=300,
            count=2,
            dtype="uint16",
            crs="EPSG:32611",
            transform=T,
            nodata=7,
            **kw,
        ) as dst:
            assert isinstance(dst._data, np.memmap)
            for y in range(0, 300, 70):
                dst.write(data[:, y : y + 70], window=Window(0, y, 400, min(70, 300 - y)))
            dst.write_mask(mask)
        assert not [p for p in tmp_path.iterdir() if "terrio-" in p.name]
        with rio.open(path) as ds:
            assert np.array_equal(ds.read(), data) and ds.nodata == 7
            assert np.array_equal(ds.dataset_mask(), mask)
        with rio.open(path, "r+") as ds:
            ds.write(np.zeros((2, 5, 5), "uint16"), window=Window(0, 0, 5, 5))
        with rio.open(path) as ds:
            assert ds.read(1, window=Window(0, 0, 6, 6))[:, 5].tolist() == data[0, :6, 5].tolist()
            assert np.array_equal(ds.dataset_mask(), mask)


def test_disjoint_bounds_mixed_orientations_and_degenerate_lines():
    from terrio.rio.coords import disjoint_bounds

    north = (0, 0, 2, 2)
    south = (0, 2, 2, 0)
    for a, b in [(north, south), (south, north)]:
        with pytest.raises(ValueError, match="same orientation"):
            disjoint_bounds(a, b)
    for box in [north, south]:
        for line, expected in [((0, 1, 2, 1), False), ((0, 3, 2, 3), True)]:
            assert disjoint_bounds(line, box) is expected
            assert disjoint_bounds(box, line) is expected


def test_lazy_tiff_open_rejects_gdal_readable_dangling_ifd(tmp_path):
    """GDAL 3.13.3 tolerates this chain with a warning; Terrio requires valid IFDs."""
    import struct

    import terrio

    gdal = pytest.importorskip("osgeo.gdal")
    path = tmp_path / "dangling-ifd.tif"
    values = np.array([[1, 2], [3, 4]], dtype="uint8")
    dataset = gdal.GetDriverByName("GTiff").Create(str(path), 2, 2, 1, gdal.GDT_Byte)
    dataset.GetRasterBand(1).WriteArray(values)
    dataset = None
    raw = bytearray(path.read_bytes())
    assert raw[:4] == b"II*\x00"
    offset = struct.unpack_from("<I", raw, 4)[0]
    entries = struct.unpack_from("<H", raw, offset)[0]
    struct.pack_into("<I", raw, offset + 2 + 12 * entries, len(raw) + 1024)
    path.write_bytes(raw)
    with gdal.quiet_errors():
        reference = gdal.Open(str(path))
        np.testing.assert_array_equal(reference.ReadAsArray(), values)
    np.testing.assert_array_equal(terrio.open_raster(str(path)).read(1), values)
    with pytest.raises(terrio.errors.TerrioIOError, match="buffer|IFD|directory"):
        terrio.open_raster(str(path), lazy=True)


def test_unsupported_inferred_mask_is_not_advertised_or_copied(tmp_path):
    """An unsupported mask header cannot supply a readable mask to rio copy."""
    import struct

    import terrio
    from terrio.rio import _tiff
    from terrio.rio.enums import MaskFlags
    from terrio.rio.shutil import copy

    path = tmp_path / "unsupported-mask.tif"
    values = np.array([[1, 2], [3, 4]], dtype="uint8")
    with rio.open(path, "w", driver="GTiff", width=2, height=2, count=1, dtype="uint8") as dst:
        dst.write(values, 1)
        dst.write_mask(np.array([[0, 255], [255, 0]], dtype="uint8"))
    raw = bytearray(path.read_bytes())
    assert raw[:4] == b"II*\x00"
    offset = struct.unpack_from("<I", raw, 4)[0]
    changed = False
    while offset:
        count = struct.unpack_from("<H", raw, offset)[0]
        entries = {
            struct.unpack_from("<H", raw, offset + 2 + 12 * i)[0]: offset + 2 + 12 * i
            for i in range(count)
        }
        if 254 in entries and struct.unpack_from("<I", raw, entries[254] + 8)[0] & 4:
            # Internal TIFF masks are one-bit images; tag inference does not check this.
            struct.pack_into("<H", raw, entries[258] + 8, 8)
            changed = True
        offset = struct.unpack_from("<I", raw, offset + 2 + 12 * count)[0]
    assert changed
    path.write_bytes(raw)
    native = terrio.open_raster(str(path), lazy=True)
    assert _tiff.tiff_structure(str(path), native).has_mask
    assert not native.has_mask
    output = tmp_path / "copied.tif"
    copy(path, output)
    for candidate in (path, output):
        with rio.open(candidate) as opened:
            assert opened.mask_flag_enums == ([MaskFlags.all_valid],)
            np.testing.assert_array_equal(opened.read(1), values)
            np.testing.assert_array_equal(opened.read_masks(1), np.full((2, 2), 255, dtype="uint8"))


def test_subdatasets_listed_without_opening_again(tmp_path, monkeypatch):
    """A file's subdatasets come from its open raster, as `info` lists them: no second open."""
    import terrio
    from terrio import _terrio

    t = (480000.0, 30.0, 0.0, 4400000.0, 0.0, -30.0)
    a = terrio.Raster.from_array(np.arange(12, dtype="float32").reshape(3, 4), t, "EPSG:32613")
    nc = str(tmp_path / "groups.nc")
    terrio.write_netcdf_groups({"/g/a": a, "/g/b": a, "/c": a}, nc)
    store = tmp_path / "s.zarr"
    store.mkdir()
    (store / "zarr.json").write_text('{"zarr_format": 3, "node_type": "group", "attributes": {}}')
    array = {
        "zarr_format": 3,
        "node_type": "array",
        "shape": [3, 4],
        "data_type": "float32",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [3, 4]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": 0,
        "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
        "dimension_names": ["y", "x"],
    }
    for name in ("a", "b"):
        (store / name).mkdir()
        (store / name / "zarr.json").write_text(json.dumps(array))
    listed = {p: [s["name"] for s in terrio.info(p)["subdatasets"]] for p in (nc, str(store))}

    calls: list[str] = []
    real_info = _terrio.info
    real_open = _terrio.open_raster
    opens: list[str] = []

    def spy_open(path, *args, **kwargs):
        opens.append(path)
        return real_open(path, *args, **kwargs)

    monkeypatch.setattr(_terrio, "open_raster", spy_open)

    def spy(path, *args, **kwargs):
        calls.append(path)
        return real_info(path, *args, **kwargs)

    monkeypatch.setattr(_terrio, "info", spy)
    for path, names in listed.items():
        assert len(names) >= 2
        with rio.open(path) as src:
            before = len(opens)
            assert src.subdatasets == names
            assert len(opens) == before
        with rio.open(names[0]) as sub:
            before = len(opens)
            assert sub.subdatasets == []
            assert len(opens) == before
    assert calls == []


def test_geopackage_subdatasets_keep_info_fallback(tmp_path):
    gdal = pytest.importorskip("osgeo.gdal")
    import terrio

    path = str(tmp_path / "tables.gpkg")
    source = gdal.GetDriverByName("MEM").Create("", 2, 2, 1, gdal.GDT_Byte)
    source.SetGeoTransform((0, 1, 0, 2, 0, -1))
    source.SetProjection("EPSG:4326")
    for index, name in enumerate(("first", "second")):
        source.GetRasterBand(1).Fill(index + 1)
        options = [f"RASTER_TABLE={name}", "TILE_FORMAT=PNG"]
        if index:
            options.append("APPEND_SUBDATASET=YES")
        target = gdal.Translate(path, source, format="GPKG", creationOptions=options)
        assert target is not None
        target = None
    expected = [item["name"] for item in terrio.info(path)["subdatasets"]]
    assert len(expected) == 2
    with rio.open(path) as dataset:
        assert dataset.subdatasets == expected


@pytest.mark.parametrize(
    "option", ["TERRIO_DISABLE_READDIR_ON_OPEN", "GDAL_DISABLE_READDIR_ON_OPEN"]
)
def test_empty_dir_reads_nothing_beside_the_dataset(tmp_path, option):
    """Under `EMPTY_DIR`, by either name of the option, a local GeoTIFF is read from its own file
    only: its `.ovr`, `.msk` and `.aux.xml` give it no overviews, no mask and no band description,
    a reduced read takes its own pixels, and `files` lists it alone. Without the option, the
    three sidecars are read."""
    path = str(tmp_path / "image.tif")
    profile = dict(
        driver="GTiff",
        width=64,
        height=64,
        count=1,
        dtype="uint8",
        crs="EPSG:32633",
        transform=rio.transform.from_origin(500000, 5000000, 10, 10),
    )
    with rio.open(path, "w", **profile) as dst:
        dst.write(np.full((64, 64), 1, "uint8"), 1)
    half = dict(
        profile, width=32, height=32, transform=rio.transform.from_origin(500000, 5000000, 20, 20)
    )
    with rio.open(path + ".ovr", "w", **half) as dst:
        dst.write(np.full((32, 32), 2, "uint8"), 1)
    with rio.open(path + ".msk", "w", **profile) as dst:
        dst.write(np.zeros((64, 64), "uint8"), 1)
    with open(path + ".aux.xml", "w") as f:
        f.write(
            '<PAMDataset><PAMRasterBand band="1"><Description>from aux.xml</Description>'
            "</PAMRasterBand></PAMDataset>"
        )

    def seen():
        with rio.open(path) as src:
            return (
                src.overviews(1),
                [os.path.basename(f) for f in src.files],
                np.unique(src.read(1, out_shape=(16, 16))).tolist(),
                int((src.dataset_mask() > 0).sum()),
                src.descriptions,
            )

    sidecars = ["image.tif.aux.xml", "image.tif.ovr", "image.tif.msk"]
    assert seen() == ([2], ["image.tif", *sidecars], [2], 0, ("from aux.xml",))
    with rio.Env(**{option: "EMPTY_DIR"}):
        assert seen() == ([], ["image.tif"], [1], 64 * 64, (None,))


@pytest.mark.parametrize(
    "option", ["TERRIO_DISABLE_READDIR_ON_OPEN", "GDAL_DISABLE_READDIR_ON_OPEN"]
)
def test_empty_dir_lists_a_hdr_only_as_the_header_it_reads(tmp_path, option):
    """Under `EMPTY_DIR`, `files` lists the `.hdr` of an EHdr or ENVI raster, its header, which is
    read, and not a `.hdr` beside a GeoTIFF, which is not."""
    profile = dict(
        width=8,
        height=8,
        count=1,
        dtype="uint8",
        crs="EPSG:32633",
        transform=rio.transform.from_origin(500000, 5000000, 10, 10),
    )
    for driver, name in (("GTiff", "image.tif"), ("EHdr", "dem.bil"), ("ENVI", "img.dat")):
        with rio.open(str(tmp_path / name), "w", driver=driver, **profile) as dst:
            dst.write(np.ones((8, 8), "uint8"), 1)
    (tmp_path / "image.hdr").write_text("ENVI\n")

    def listed(name):
        with rio.open(str(tmp_path / name)) as src:
            return [os.path.basename(f) for f in src.files]

    with rio.Env(**{option: "EMPTY_DIR"}):
        assert listed("image.tif") == ["image.tif"]
        assert listed("dem.bil") == ["dem.bil", "dem.hdr"]
        assert listed("img.dat") == ["img.dat", "img.hdr"]
