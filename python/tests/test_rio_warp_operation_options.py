"""The coordinate operation options of `terrio.rio`'s warps, which rasterio passes to GDAL."""

import numpy as np
import pytest

import terrio.rio as rio
from terrio.rio.control import GroundControlPoint
from terrio.rio.transform import Affine
from terrio.rio.vrt import WarpedVRT
from terrio.rio.warp import calculate_default_transform, reproject

SRC = np.arange(16, dtype="float32").reshape(4, 4)
TRANSFORM = Affine(0.01, 0, 110, 0, -0.01, 35)
# EPSG lists no operation from Xian 1980 to WGS 84: only a ballpark one links them.
XIAN = "EPSG:4610"
REFUSED = [{"ALLOW_BALLPARK": "NO"}, {"allow_ballpark": False}]
TAKEN = [{}, {"ALLOW_BALLPARK": "YES"}, {"ONLY_BEST": "AUTO"}, {"NOT_AN_OPTION": "1"}]


def _reproject(**options):
    out, _ = reproject(
        SRC,
        np.zeros_like(SRC),
        src_transform=TRANSFORM,
        src_crs=XIAN,
        dst_transform=TRANSFORM,
        dst_crs="EPSG:4326",
        **options,
    )
    return out


@pytest.mark.parametrize("options", REFUSED)
def test_reproject_refuses_a_ballpark_operation(options):
    with pytest.raises(Exception, match="ALLOW_BALLPARK"):
        _reproject(**options)
    with pytest.raises(Exception, match="ALLOW_BALLPARK"):
        _reproject(dst_alpha=0, resampling=rio.enums.Resampling.average, **options)


@pytest.mark.parametrize("options", TAKEN)
def test_reproject_takes_the_other_options(options):
    np.testing.assert_array_equal(_reproject(**options), SRC)


def test_a_coordinate_operation_is_refused():
    with pytest.raises(ValueError, match="COORDINATE_OPERATION"):
        _reproject(COORDINATE_OPERATION="+proj=noop")


@pytest.mark.parametrize("name", ["ALLOW_BALLPARK", "ONLY_BEST"])
def test_a_misspelt_value_is_refused(name):
    with pytest.raises(Exception, match=f"{name} must be YES or NO"):
        _reproject(**{name: "NOO"})


def test_default_transform_takes_the_operation_options():
    bounds = (110, 34.96, 110.04, 35)
    corners = [(0, 0, 110, 35), (0, 4, 110.04, 35), (4, 4, 110.04, 34.96), (4, 0, 110, 34.96)]
    gcps = [GroundControlPoint(row=r, col=c, x=x, y=y) for r, c, x, y in corners]
    for options in TAKEN:
        assert calculate_default_transform(XIAN, "EPSG:4326", 4, 4, *bounds, **options)[1:] == (
            4,
            4,
        )
    for options in REFUSED:
        with pytest.raises(Exception, match="ALLOW_BALLPARK"):
            calculate_default_transform(XIAN, "EPSG:4326", 4, 4, *bounds, **options)
        with pytest.raises(Exception, match="ALLOW_BALLPARK"):
            calculate_default_transform(XIAN, "EPSG:4326", 4, 4, gcps=gcps, **options)


def test_warped_vrt_takes_the_operation_options(tmp_path):
    path = tmp_path / "xian.tif"
    profile = {"driver": "GTiff", "width": 4, "height": 4, "count": 1, "dtype": "float32"}
    with rio.open(path, "w", crs=XIAN, transform=TRANSFORM, **profile) as dst:
        dst.write(SRC, 1)
    grid = {"transform": TRANSFORM, "width": 4, "height": 4}
    with rio.open(path) as src:
        for size in ({}, {"width": 4, "height": 4}, grid):
            for options in TAKEN:
                with WarpedVRT(src, crs="EPSG:4326", **size, **options) as vrt:
                    assert vrt.read(1).shape == (4, 4)
            for options in REFUSED:
                with pytest.raises(Exception, match="ALLOW_BALLPARK"):
                    with WarpedVRT(src, crs="EPSG:4326", **size, **options) as vrt:
                        vrt.read(1)
