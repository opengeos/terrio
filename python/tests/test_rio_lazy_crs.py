"""A dataset's CRS is looked up at its first use, not when the dataset is opened."""

from __future__ import annotations

import numpy as np
import pytest

import terrio.rio as rio
from terrio.rio import io
from terrio.rio.control import GroundControlPoint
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
        assert src.meta["crs"] == src.crs
        assert src.profile["crs"] == src.crs
        assert src.crs.to_wkt()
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


def test_a_custom_wkt_crs_is_looked_up_lazily(tmp_path, lookups):
    custom_wkt = (
        'PROJCS["Custom Albers",'
        'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],'
        'PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],'
        'PROJECTION["Albers_Conic_Equal_Area"],'
        'PARAMETER["latitude_of_center",40],'
        'PARAMETER["longitude_of_center",-96],'
        'PARAMETER["standard_parallel_1",20],'
        'PARAMETER["standard_parallel_2",60],'
        'PARAMETER["false_easting",0],'
        'PARAMETER["false_northing",0],'
        'UNIT["metre",1]]'
    )
    write(tmp_path / "custom.tif", custom_wkt)
    lookups.clear()
    with rio.open(tmp_path / "custom.tif") as src:
        assert src.read(1).sum() == 66
        assert lookups == []
        assert src.crs == CRS.from_wkt(custom_wkt)
        assert len(lookups) == 1


def test_a_crs_set_while_updating_replaces_the_one_in_the_file(tmp_path, lookups):
    write(tmp_path / "a.tif", "EPSG:32631")
    lookups.clear()
    with rio.open(tmp_path / "a.tif", "r+") as dst:
        dst.crs = "EPSG:32632"
        assert dst.crs == CRS.from_epsg(32632)
    assert lookups == []
    with rio.open(tmp_path / "a.tif") as src:
        assert src.crs == CRS.from_epsg(32632)


def test_updating_pixels_keeps_the_files_crs(tmp_path):
    write(tmp_path / "a.tif", "EPSG:32631")
    with rio.open(tmp_path / "a.tif", "r+") as dst:
        dst.write(np.ones((1, 3, 4), dtype="uint8"))
    with rio.open(tmp_path / "a.tif") as src:
        assert src.crs == CRS.from_epsg(32631)
        assert src.read(1).sum() == 12


def test_a_gcp_file_looks_its_crs_up_only_for_gcps(tmp_path, lookups):
    gcps = [
        GroundControlPoint(row=0, col=0, x=500000, y=5000000),
        GroundControlPoint(row=0, col=4, x=500040, y=5000000),
        GroundControlPoint(row=3, col=0, x=500000, y=4999970),
    ]
    with rio.open(
        tmp_path / "gcp.tif",
        "w",
        driver="GTiff",
        width=4,
        height=3,
        count=1,
        dtype="uint8",
        crs="EPSG:32631",
        gcps=gcps,
    ) as dst:
        dst.write(np.arange(12, dtype="uint8").reshape(1, 3, 4))
    lookups.clear()
    with rio.open(tmp_path / "gcp.tif") as src:
        assert src.read(1).sum() == 66
        assert src.crs is None
        assert lookups == []
        got_gcps, gcp_crs = src.gcps
        assert len(got_gcps) == 3
        assert gcp_crs == CRS.from_epsg(32631)
        assert lookups == ["EPSG:32631"]
    assert src.gcps[1] == CRS.from_epsg(32631)
    assert lookups == ["EPSG:32631"]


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
