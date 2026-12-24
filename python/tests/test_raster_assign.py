"""Tests for Raster.assign_crs, assign_band_descriptions, and band_descriptions."""

from __future__ import annotations

import contextlib
import os
import sys
import threading
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pytest

import terrio

TRANSFORM = (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0)


@contextlib.contextmanager
def _own_reader_held(raster: terrio.Raster):
    """Hold the raster's primary reader so overlapping reads use `_readers`."""
    holding, done = threading.Event(), threading.Event()

    class Band:
        def __index__(self) -> int:
            holding.set()
            done.wait(60)
            return 1

    thread = threading.Thread(target=raster.read_resampled, args=((4, 4),), kwargs={"band": Band()})
    thread.start()
    try:
        assert holding.wait(60), "the other thread never held the raster's reader"
        yield
    finally:
        done.set()
        thread.join()


def test_in_memory_assign_crs_and_band_descriptions() -> None:
    """In-memory rasters update CRS and band descriptions without touching pixels."""
    arr = np.arange(2 * 4 * 5, dtype=np.float32).reshape(2, 4, 5)
    r = terrio.Raster.from_array(arr, TRANSFORM, crs="EPSG:32610")
    assert r.crs == "EPSG:32610"
    assert r.band_descriptions == [None, None]

    r.assign_crs("EPSG:4326")
    assert r.crs == "EPSG:4326"
    assert r.crs_wkt is not None

    r.assign_crs(None)
    assert r.crs is None
    assert r.crs_wkt is None

    r.assign_crs("EPSG:3857")
    assert r.crs == "EPSG:3857"
    r.assign_crs("")
    assert r.crs is None

    with pytest.raises(terrio.CRSError):
        r.assign_crs("NOT_A_VALID_CRS_STRING")

    r.assign_band_descriptions(("red", "nir"))
    assert r.band_descriptions == ["red", "nir"]

    r.assign_band_descriptions(["red", None])
    assert r.band_descriptions == ["red", None]
    assert [m["description"] for m in r.band_metadata] == ["red", None]

    r.assign_band_descriptions(["", None])
    assert r.band_descriptions == [None, None]

    with pytest.raises(terrio.InvalidArgumentError, match="2 bands"):
        r.assign_band_descriptions(["only_one"])

    with pytest.raises(terrio.InvalidArgumentError, match="sequence"):
        r.assign_band_descriptions("ab")  # type: ignore[arg-type]

    with pytest.raises(terrio.InvalidArgumentError, match="sequence"):
        r.assign_band_descriptions(b"ab")  # type: ignore[arg-type]

    with pytest.raises(terrio.InvalidArgumentError, match="sequence"):
        r.assign_band_descriptions({"red", "green"})  # type: ignore[arg-type]

    with pytest.raises(terrio.InvalidArgumentError, match="sequence"):
        r.assign_band_descriptions({"a": "red", "b": "green"})  # type: ignore[arg-type]

    with pytest.raises(terrio.InvalidArgumentError, match="sequence"):
        r.assign_band_descriptions(x for x in ["red", "green"])  # type: ignore[arg-type]

    with pytest.raises(terrio.InvalidArgumentError, match="string or None"):
        r.assign_band_descriptions(["red", 123])  # type: ignore[list-item]


def test_lazy_geotiff_assign_does_not_modify_source_and_stays_consistent(tmp_path) -> None:
    """Lazy GeoTIFF assignments leave disk untouched, persist on write, and sync `_readers`."""
    arr = np.arange(2 * 8 * 8, dtype=np.uint16).reshape(2, 8, 8)
    src_path = tmp_path / "src.tif"
    terrio.Raster.from_array(arr, TRANSFORM, crs="EPSG:32610").write(str(src_path))

    lazy_r = terrio.open_raster(str(src_path), lazy=True)
    assert lazy_r.is_lazy
    lazy_r.assign_crs("EPSG:3857")
    lazy_r.assign_band_descriptions(["nir", "swir"])
    assert lazy_r.crs == "EPSG:3857"
    assert lazy_r.band_descriptions == ["nir", "swir"]

    # Source file on disk is unchanged.
    reopened = terrio.open_raster(str(src_path))
    assert reopened.crs == "EPSG:32610"
    assert reopened.band_descriptions == [None, None]

    # Concurrent reads, translate, and write keep the assigned CRS and descriptions.
    with ThreadPoolExecutor(max_workers=4) as pool:
        tiles = list(pool.map(lambda _: lazy_r.read(), range(6)))
    assert all(np.array_equal(t, arr) for t in tiles)

    translated = terrio.translate(lazy_r)
    assert translated.crs == "EPSG:3857"
    assert translated.band_descriptions == ["nir", "swir"]

    out_path = tmp_path / "out.tif"
    lazy_r.write(str(out_path))
    written = terrio.open_raster(str(out_path))
    assert written.crs == "EPSG:3857"
    assert written.band_descriptions == ["nir", "swir"]


def test_complex_raster_assign_band_descriptions() -> None:
    """Complex rasters take one description per complex band."""
    arr = np.ones((2, 4, 4), dtype=np.complex64)
    r = terrio.Raster.from_array(arr, TRANSFORM)
    assert r.count == 2
    r.assign_band_descriptions(["hh", "hv"])
    assert r.band_descriptions == ["hh", "hv"]
    with pytest.raises(ValueError, match="2 bands"):
        r.assign_band_descriptions(["a", "b", "c", "d"])


def test_assign_raises_while_read_is_in_progress(tmp_path) -> None:
    """Mutating CRS or band descriptions while a read holds the raster raises."""
    arr = np.arange(2 * 8 * 8, dtype=np.uint16).reshape(2, 8, 8)
    src_path = tmp_path / "src.tif"
    terrio.Raster.from_array(arr, TRANSFORM, crs="EPSG:32610").write(str(src_path))

    lazy_r = terrio.open_raster(str(src_path), lazy=True)
    with _own_reader_held(lazy_r):
        with pytest.raises(terrio.InvalidArgumentError, match="read is in progress"):
            lazy_r.assign_crs("EPSG:3857")
        with pytest.raises(terrio.InvalidArgumentError, match="read is in progress"):
            lazy_r.assign_band_descriptions(["nir", "swir"])


def test_assign_syncs_existing_and_new_spare_readers(tmp_path) -> None:
    """Overrides propagate to both already-pooled and newly opened spare readers."""
    arr = np.arange(2 * 8 * 8, dtype=np.uint16).reshape(2, 8, 8)
    src_path = tmp_path / "src.tif"
    terrio.Raster.from_array(arr, TRANSFORM, crs="EPSG:32610").write(str(src_path))
    bbox = (500000.0, 4099880.0, 500120.0, 4100000.0)

    # Existing pooled spare reader gets updated on assign_crs / assign_band_descriptions.
    lazy_existing = terrio.open_raster(str(src_path), lazy=True)
    with _own_reader_held(lazy_existing):
        before = terrio.clip_raster(lazy_existing, bbox=bbox)
    assert len(lazy_existing._readers) == 1
    assert before.crs == "EPSG:32610"
    assert before.band_descriptions == [None, None]

    lazy_existing.assign_crs("EPSG:3857")
    lazy_existing.assign_band_descriptions(["nir", "swir"])
    with _own_reader_held(lazy_existing):
        after = terrio.clip_raster(lazy_existing, bbox=bbox)
    assert len(lazy_existing._readers) == 1
    assert after.crs == "EPSG:3857"
    assert after.band_descriptions == ["nir", "swir"]

    # Newly opened spare reader receives overrides that were assigned before any spare existed.
    lazy_fresh = terrio.open_raster(str(src_path), lazy=True)
    lazy_fresh.assign_crs("EPSG:3857")
    lazy_fresh.assign_band_descriptions(["red", None])
    with _own_reader_held(lazy_fresh):
        clipped = terrio.clip_raster(lazy_fresh, bbox=bbox)
    assert len(lazy_fresh._readers) == 1
    assert clipped.crs == "EPSG:3857"
    assert clipped.band_descriptions == ["red", None]


@pytest.mark.skipif(sys.platform == "win32", reason="Windows does not allow replacing an open file")
def test_assign_band_descriptions_discards_incompatible_spare_after_replace(tmp_path) -> None:
    """Replacing the source file with a different band count drops incompatible spares."""
    arr2 = np.arange(2 * 8 * 8, dtype=np.uint16).reshape(2, 8, 8)
    arr3 = np.arange(3 * 8 * 8, dtype=np.uint16).reshape(3, 8, 8)
    src_path = tmp_path / "src.tif"
    replacement = tmp_path / "replacement.tif"
    terrio.Raster.from_array(arr2, TRANSFORM, crs="EPSG:32610").write(str(src_path))
    terrio.Raster.from_array(arr3, TRANSFORM, crs="EPSG:32610").write(str(replacement))

    lazy_r = terrio.open_raster(str(src_path), lazy=True)
    os.replace(replacement, src_path)
    with _own_reader_held(lazy_r):
        _ = lazy_r.read(band=1)
    assert len(lazy_r._readers) == 1

    # Assigning descriptions valid for the 2-band primary drops the 3-band spare cleanly.
    lazy_r.assign_band_descriptions(["nir", "swir"])
    assert lazy_r.band_descriptions == ["nir", "swir"]
    assert len(lazy_r._readers) == 0


def test_assign_syncs_template_reader(tmp_path) -> None:
    """Overrides propagate to template-backed readers (netCDF)."""
    arr = np.full((1, 16, 16), 7, dtype=np.float32)
    nc_path = tmp_path / "classic.nc"
    terrio.Raster.from_array(arr, (0.0, 1.0, 0.0, 16.0, 0.0, -1.0), crs="EPSG:4326").write(
        str(nc_path), options={"FORMAT": "NC"}
    )

    lazy_nc = terrio.open_raster(f'NETCDF:"{nc_path}":Band1', lazy=True)
    lazy_nc.assign_crs("EPSG:3857")
    lazy_nc.assign_band_descriptions(["temp"])
    with _own_reader_held(lazy_nc):
        clipped = terrio.clip_raster(lazy_nc, bbox=(0.0, 0.0, 8.0, 8.0))
    assert len(lazy_nc._readers) == 1
    assert clipped.crs == "EPSG:3857"
    assert clipped.band_descriptions == ["temp"]
