"""A dataset's CRS is looked up at its first use, not when the dataset is opened."""

from __future__ import annotations

import numpy as np
import pytest

import terrio.rio as rio
from terrio.rio import io
from terrio.rio.crs import CRS
from terrio.rio.transform import from_origin


@pytest.fixture
def lookups(monkeypatch):
    """The CRSs looked up, in order."""
    seen = []
    file_crs = io._file_crs

    def recorded(crs, crs_wkt, driver):
        seen.append(crs)
        return file_crs(crs, crs_wkt, driver)

    monkeypatch.setattr(io, "_file_crs", recorded)
    return seen


def write(path, crs):
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=4,
        height=3,
        count=1,
        dtype="uint8",
        crs=crs,
        transform=from_origin(500000, 5000000, 10, 10),
    ) as dst:
        dst.write(np.arange(12, dtype="uint8").reshape(1, 3, 4))


def test_a_read_looks_no_crs_up(tmp_path, lookups):
    write(tmp_path / "a.tif", "EPSG:32631")
    lookups.clear()
    with rio.open(tmp_path / "a.tif") as src:
        assert src.read(1).sum() == 66
        assert lookups == []
        assert src.crs == CRS.from_epsg(32631)
        assert src.profile["crs"] == src.crs
        assert lookups == ["EPSG:32631"]


def test_the_crs_can_be_asked_for_after_the_dataset_is_closed(tmp_path):
    write(tmp_path / "a.tif", "EPSG:32631")
    with rio.open(tmp_path / "a.tif") as src:
        pass
    assert src.crs == CRS.from_epsg(32631)


def test_a_file_without_a_crs_has_none(tmp_path):
    write(tmp_path / "a.tif", None)
    with rio.open(tmp_path / "a.tif") as src:
        assert src.crs is None


def test_a_crs_set_while_updating_replaces_the_one_in_the_file(tmp_path, lookups):
    write(tmp_path / "a.tif", "EPSG:32631")
    lookups.clear()
    with rio.open(tmp_path / "a.tif", "r+") as dst:
        dst.crs = "EPSG:32632"
        assert dst.crs == CRS.from_epsg(32632)
    with rio.open(tmp_path / "a.tif") as src:
        assert src.crs == CRS.from_epsg(32632)


def test_a_crs_set_during_the_lookup_is_kept(tmp_path, monkeypatch):
    write(tmp_path / "a.tif", "EPSG:32631")
    file_crs = io._file_crs
    with rio.open(tmp_path / "a.tif", "r+") as dst:

        def set_meanwhile(*source):
            # What another thread may do while this one looks the file's CRS up.
            dst.crs = "EPSG:32632"
            return file_crs(*source)

        monkeypatch.setattr(io, "_file_crs", set_meanwhile)
        assert dst.crs == CRS.from_epsg(32631)
        assert dst.crs == CRS.from_epsg(32632)
    monkeypatch.undo()
    with rio.open(tmp_path / "a.tif") as src:
        assert src.crs == CRS.from_epsg(32632)
