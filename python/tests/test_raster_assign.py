"""Tests for `Raster.assign_crs`, `Raster.assign_band_descriptions`, and `Raster.band_descriptions`."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pytest

import terrio

TRANSFORM = (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0)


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

    r.assign_band_descriptions(["red", None])
    assert r.band_descriptions == ["red", None]
    assert [m["description"] for m in r.band_metadata] == ["red", None]

    r.assign_band_descriptions(["", None])
    assert r.band_descriptions == [None, None]

    with pytest.raises(ValueError, match="2 bands"):
        r.assign_band_descriptions(["only_one"])

    with pytest.raises(ValueError, match="sequence"):
        r.assign_band_descriptions("ab")  # type: ignore[arg-type]

    with pytest.raises(ValueError, match="sequence"):
        r.assign_band_descriptions({"red", "green"})  # type: ignore[arg-type]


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
