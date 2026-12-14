"""One lazy Raster read from several threads at once."""

import contextlib
import sys
import threading
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pytest

import terrio


def write_tiled(path, seed=0):
    pixels = np.random.default_rng(seed).integers(0, 4000, (2, 640, 600), dtype="uint16")
    terrio.Raster.from_array(pixels, (0, 1, 0, 640, 0, -1), crs="EPSG:32631").write(
        str(path), compress="deflate", tile_size=64
    )
    return pixels


def read_together(raster, threads=8):
    """Whole reads of `raster`, started by `threads` threads at once so that they overlap."""
    start = threading.Barrier(threads, timeout=30)

    def read(_):
        start.wait()
        return raster.read()

    with ThreadPoolExecutor(threads) as ex:
        return list(ex.map(read, range(threads)))


def test_one_raster_read_from_threads_at_once_reads_what_one_thread_reads(tmp_path):
    path = str(tmp_path / "tiled.tif")
    pixels = write_tiled(path)
    raster = terrio.open_raster(path, lazy=True)
    windows = [(x, y, 150, 130) for y in range(0, 500, 70) for x in range(0, 450, 90)]
    threads = 8
    start = threading.Barrier(threads, timeout=30)

    def read(w):
        return raster.read(window=w)

    def first(w):  # every thread starts its first read together
        start.wait()
        return read(w)

    with ThreadPoolExecutor(threads) as ex:
        together = list(ex.map(first, windows[:threads]))
        concurrent = list(ex.map(read, windows * 3))
    for w, got in zip(windows[:threads] + windows * 3, together + concurrent, strict=True):
        x, y, width, height = w
        np.testing.assert_array_equal(got, pixels[:, y : y + height, x : x + width])
    # and the raster still reads on its own, as before
    np.testing.assert_array_equal(raster.read(band=2), pixels[1])


@contextlib.contextmanager
def own_reader_held(raster):
    """Holds the raster's own reader on another thread until the block exits, so that every read
    meanwhile takes a spare reader, whatever the timing: a resampled read keeps the reader while
    it converts its `band`, whose `__index__` waits."""
    holding, done = threading.Event(), threading.Event()

    class Band:
        def __index__(self):
            holding.set()
            done.wait(60)
            return 1

    thread = threading.Thread(target=raster.read_resampled, args=((8, 8),), kwargs={"band": Band()})
    thread.start()
    try:
        assert holding.wait(60), "the other thread never held the raster's reader"
        yield
    finally:
        done.set()
        thread.join()


def test_overlapping_reads_after_chdir_read_the_file_opened(tmp_path, monkeypatch):
    (tmp_path / "a").mkdir()
    (tmp_path / "b").mkdir()
    pixels = write_tiled(tmp_path / "a" / "tiled.tif", seed=1)
    write_tiled(tmp_path / "b" / "tiled.tif", seed=2)  # same name, other pixels
    monkeypatch.chdir(tmp_path / "a")
    raster = terrio.open_raster("tiled.tif", lazy=True)
    monkeypatch.chdir(tmp_path / "b")
    with own_reader_held(raster):
        got = raster.read()  # by a spare reader, opened after the chdir
    np.testing.assert_array_equal(got, pixels)
    assert len(raster._readers) == 1


def test_overlapping_reads_raise_when_a_relative_path_cannot_be_pinned(tmp_path, monkeypatch):
    """A working directory whose absolute path reads as an archive member (`.zip!`) cannot pin a
    relative name, so no spare reader is opened: an overlapping read raises rather than risk
    reopening another file."""
    cwd = tmp_path / "data.zip!x"
    cwd.mkdir()
    write_tiled(tmp_path / "tiled.tif", seed=3)
    (tmp_path / "tiled.tif").rename(cwd / "tiled.tif")
    monkeypatch.chdir(cwd)
    raster = terrio.open_raster("tiled.tif", lazy=True)
    assert not hasattr(raster, "_readers")
    with own_reader_held(raster), pytest.raises(RuntimeError):
        raster.read()


def test_overlapping_reads_of_a_relative_zip_member_take_spare_readers(tmp_path, monkeypatch):
    """A member of a relative zip archive is reopened by spare readers from the archive pinned at
    open, in both the `.zip!` and `/vsizip/` forms, even after the working directory changes."""
    import zipfile

    pixels = write_tiled(tmp_path / "tiled.tif", seed=4)
    (tmp_path / "a").mkdir()
    with zipfile.ZipFile(tmp_path / "a" / "data.zip", "w") as z:
        z.write(tmp_path / "tiled.tif", "tiled.tif")
    monkeypatch.chdir(tmp_path / "a")
    for name in ("data.zip!tiled.tif", "/vsizip/data.zip/tiled.tif"):
        raster = terrio.open_raster(name, lazy=True)
        monkeypatch.chdir(tmp_path)
        with own_reader_held(raster):
            got = raster.read()  # by a spare reader, opened after the chdir
        np.testing.assert_array_equal(got, pixels)
        assert len(raster._readers) == 1
        monkeypatch.chdir(tmp_path / "a")


def test_a_burst_of_reads_keeps_at_most_four_spare_readers(tmp_path):
    path = tmp_path / "tiled.tif"
    pixels = write_tiled(path)
    raster = terrio.open_raster(str(path), lazy=True)
    with own_reader_held(raster):
        for got in read_together(raster, threads=12):
            np.testing.assert_array_equal(got, pixels)
    assert 1 <= len(raster._readers) <= 4  # MAX_SPARE_READERS in python/src/raster.rs


def test_overlapping_reads_take_the_options_the_raster_was_opened_with(tmp_path):
    """A spare reader opened on a thread outside the `Env` the raster was opened in reads the
    dataset as the raster does: its `.msk` sidecar stays ignored under `EMPTY_DIR`."""
    from terrio import rio

    path = str(tmp_path / "tiled.tif")
    write_tiled(path)
    profile = dict(driver="GTiff", width=600, height=640, count=1, dtype="uint8")
    with rio.open(path + ".msk", "w", **profile) as dst:
        dst.write(np.zeros((640, 600), "uint8"), 1)
    with rio.Env(GDAL_DISABLE_READDIR_ON_OPEN="EMPTY_DIR"):
        raster = terrio.open_raster(path, lazy=True)
    expected = raster.read_mask()  # the raster's own reader, opened under the Env
    with own_reader_held(raster):
        mask = raster.read_mask()  # a spare reader, opened outside it
    assert len(raster._readers) == 1
    assert (mask is None) == (expected is None)
    if mask is not None:
        np.testing.assert_array_equal(mask, expected)
        assert bool((np.asarray(mask) > 0).all()), "expected the .msk sidecar to be ignored"


def test_spare_readers_keep_the_environment_chunk_limit(tmp_path, monkeypatch):
    """Later pool opens retain both an environment limit and its original absence."""
    path = str(tmp_path / "tiled.tif")
    pixels = write_tiled(path)
    for original in (None, "16384"):
        if original is None:
            monkeypatch.delenv("TERRIO_TIFF_MAX_CHUNK_BYTES", raising=False)
        else:
            monkeypatch.setenv("TERRIO_TIFF_MAX_CHUNK_BYTES", original)
        raster = terrio.open_raster(path, lazy=True)
        monkeypatch.setenv("TERRIO_TIFF_MAX_CHUNK_BYTES", "1")
        with own_reader_held(raster):
            got = raster.read()
        np.testing.assert_array_equal(got, pixels)
        assert len(raster._readers) == 1


def test_spare_readers_keep_relative_subdataset_selector_after_chdir(tmp_path, monkeypatch):
    """A relative NETCDF:/HDF5: subdataset selector stays pinned to the directory it was opened
    in."""
    import shutil

    dir_a = tmp_path / "a"
    dir_b = tmp_path / "b"
    dir_a.mkdir()
    dir_b.mkdir()
    pixels_a = np.full((1, 16, 16), 7, dtype="float32")
    pixels_b = np.full((1, 16, 16), 99, dtype="float32")
    terrio.Raster.from_array(pixels_a, (0, 1, 0, 16, 0, -1), crs="EPSG:4326").write(
        str(dir_a / "cube.nc"), options={"FORMAT": "NC4"}
    )
    terrio.Raster.from_array(pixels_b, (0, 1, 0, 16, 0, -1), crs="EPSG:4326").write(
        str(dir_b / "cube.nc"), options={"FORMAT": "NC4"}
    )
    shutil.copyfile(dir_a / "cube.nc", dir_a / "cube.h5")
    shutil.copyfile(dir_b / "cube.nc", dir_b / "cube.h5")

    for selector in ('NETCDF:"cube.nc":Band1', 'HDF5:"cube.h5"://Band1'):
        monkeypatch.chdir(dir_a)
        raster = terrio.open_raster(selector, lazy=True)
        monkeypatch.chdir(dir_b)
        with own_reader_held(raster):
            got = raster.read(window=(0, 0, 8, 8))
        np.testing.assert_array_equal(got, np.full((1, 8, 8), 7, dtype="float32"))
        assert len(raster._readers) == 1


def test_spare_readers_support_zarr_selectors(tmp_path, monkeypatch):
    """Both absolute and relative ZARR: selectors enable spare readers and stay pinned across
    chdir."""
    dir_a = tmp_path / "a"
    dir_b = tmp_path / "b"
    dir_a.mkdir()
    dir_b.mkdir()
    pixels_a = np.full((1, 16, 16), 7, dtype="float32")
    pixels_b = np.full((1, 16, 16), 99, dtype="float32")
    terrio.Raster.from_array(pixels_a, (0, 1, 0, 16, 0, -1), crs="EPSG:4326").write(
        str(dir_a / "store.zarr")
    )
    terrio.Raster.from_array(pixels_b, (0, 1, 0, 16, 0, -1), crs="EPSG:4326").write(
        str(dir_b / "store.zarr")
    )

    for selector in (f'ZARR:"{dir_a / "store.zarr"}"', 'ZARR:"store.zarr"'):
        monkeypatch.chdir(dir_a)
        raster = terrio.open_raster(selector, lazy=True)
        monkeypatch.chdir(dir_b)
        with own_reader_held(raster):
            got = raster.read(window=(0, 0, 8, 8))
        np.testing.assert_array_equal(got, np.full((1, 8, 8), 7, dtype="float32"))
        assert len(raster._readers) == 1


def test_spare_readers_support_non_ascii_relative_path(tmp_path, monkeypatch):
    """Non-ASCII filenames whose UTF-8 bytes span prefix boundaries do not panic on lazy open."""
    dir_a = tmp_path / "a"
    dir_b = tmp_path / "b"
    dir_a.mkdir()
    dir_b.mkdir()
    pixels_a = np.full((1, 16, 16), 7, dtype="float32")
    pixels_b = np.full((1, 16, 16), 99, dtype="float32")
    name = "abcd\u00e9.tif"  # byte 5 falls inside the 2-byte UTF-8 sequence for 'é'
    terrio.Raster.from_array(pixels_a, (0, 1, 0, 16, 0, -1), crs="EPSG:4326").write(
        str(dir_a / name)
    )
    terrio.Raster.from_array(pixels_b, (0, 1, 0, 16, 0, -1), crs="EPSG:4326").write(
        str(dir_b / name)
    )

    monkeypatch.chdir(dir_a)
    raster = terrio.open_raster(name, lazy=True)
    monkeypatch.chdir(dir_b)
    with own_reader_held(raster):
        got = raster.read(window=(0, 0, 8, 8))
    np.testing.assert_array_equal(got, np.full((1, 8, 8), 7, dtype="float32"))
    assert len(raster._readers) == 1


@pytest.mark.skipif(sys.platform == "win32", reason="Windows does not allow replacing an open file")
def test_spare_readers_keep_same_netcdf_hdf5_revision_after_atomic_replace(tmp_path):
    """Overlapping reads on netCDF/HDF5 stay on the originally opened file after atomic replace."""
    import os
    import shutil

    pixels_v1 = np.full((1, 16, 16), 7, dtype="float32")
    pixels_v2 = np.full((1, 16, 16), 99, dtype="float32")

    cases = [
        ("classic.nc", "NC", lambda p: f'NETCDF:"{p}":Band1'),
        ("nc4.nc", "NC4", lambda p: f'NETCDF:"{p}":Band1'),
        ("cube.h5", "NC4", lambda p: f'HDF5:"{p}"://Band1'),
    ]
    for name, fmt, make_selector in cases:
        target = tmp_path / name
        v1 = tmp_path / f"v1_{name}.nc"
        v2 = tmp_path / f"v2_{name}.nc"
        terrio.Raster.from_array(pixels_v1, (0, 1, 0, 16, 0, -1), crs="EPSG:4326").write(
            str(v1), options={"FORMAT": fmt}
        )
        terrio.Raster.from_array(pixels_v2, (0, 1, 0, 16, 0, -1), crs="EPSG:4326").write(
            str(v2), options={"FORMAT": fmt}
        )
        shutil.copyfile(v1, target)

        raster = terrio.open_raster(make_selector(target), lazy=True)
        os.replace(v2, target)
        with own_reader_held(raster):
            spare_got = raster.read(window=(0, 0, 8, 8))
        primary_got = raster.read(window=(0, 0, 8, 8))
        expected = np.full((1, 8, 8), 7, dtype="float32")
        np.testing.assert_array_equal(spare_got, expected)
        np.testing.assert_array_equal(primary_got, expected)
        assert len(raster._readers) == 1
