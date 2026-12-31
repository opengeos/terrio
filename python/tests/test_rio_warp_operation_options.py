"""The coordinate operation options of `terrio.rio`'s warps, which rasterio passes to GDAL."""

import numpy as np
import pytest

import terrio
import terrio.rio as rio
from terrio._terrio import RegionWarp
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


def test_only_best_refuses_a_missing_grid_for_band_and_suggested_grid(tmp_path):
    """Report missing best-operation grids for band reprojection and grid suggestion.

    Args:
        tmp_path: Temporary directory for the source raster.
    """
    src_crs, dst_crs = "EPSG:25832", "EPSG:31467"
    src_gt = Affine(50, 0, 565000, 0, -50, 5935000)
    dst_gt = Affine(50, 0, 3565096.2072319915, 0, -50, 5936935.463791836)
    path = tmp_path / "source.tif"
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=4,
        height=4,
        count=1,
        dtype="float32",
        crs=src_crs,
        transform=src_gt,
    ) as ds:
        ds.write(SRC, 1)

    terrio.set_network_enabled(False)
    terrio.set_grid_search_paths([])
    try:
        with rio.open(path) as ds, pytest.raises(terrio.CRSError, match="ONLY_BEST=YES.*BETA2007"):
            reproject(
                rio.band(ds, 1),
                np.zeros_like(SRC),
                dst_crs=dst_crs,
                dst_transform=dst_gt,
                ONLY_BEST="YES",
            )

        # Only part of this extent requires the missing grid.
        with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES.*BETA2007"):
            calculate_default_transform(
                src_crs,
                dst_crs,
                25,
                25,
                350000,
                5575000,
                975000,
                6200000,
                ONLY_BEST="YES",
            )
    finally:
        terrio.set_grid_search_paths(None)
        terrio.set_network_enabled(None)


def test_strict_warp_keeps_projection_domain_misses():
    """Keep ordinary out-of-domain points invalid under strict operation selection."""
    geographic = "EPSG:4326"
    orthographic = "+proj=ortho +lat_0=0 +lon_0=0 +datum=WGS84 +units=m"
    partial_extent = (orthographic, geographic, 25, 25, 3000000, -2000000, 8000000, 2000000)
    assert calculate_default_transform(*partial_extent, ONLY_BEST="YES") == (
        calculate_default_transform(*partial_extent)
    )

    warp = RegionWarp(
        (36, 18),
        Affine(10, 0, -180, 0, -10, 90).to_gdal(),
        geographic,
        orthographic,
        Affine(10000, 0, 10000000, 0, -10000, 0).to_gdal(),
        "nearest",
        0.0,
        "Float32",
        [None],
        transform_options={"ONLY_BEST": "YES"},
    )
    assert warp.source_window((0, 0, 5, 5)) is None


def test_a_block_refused_by_only_best_leaves_the_others_readable(tmp_path):
    """A block that needs the missing grid fails, before and after one that does not."""
    # Eastings of Gauss-Kruger zone 3 are 3,000 km more than UTM's.
    src_gt = Affine(10000, 0, 350000, 0, -10000, 5940000)
    dst_gt = Affine.translation(3_000_000, 0) * src_gt
    data = np.arange(1, 256 * 256 + 1, dtype="float32").reshape(256, 256)
    size = {"width": 256, "height": 256}
    path = tmp_path / "tall.tif"
    with rio.open(
        path, "w", count=1, dtype="float32", crs="EPSG:25832", transform=src_gt, **size
    ) as ds:
        ds.write(data, 1)
    germany, south = ((2, 6), (21, 25)), ((200, 204), (21, 25))
    # Exact: a point interpolated between two others is not checked by itself.
    grid = {"crs": "EPSG:31467", "transform": dst_gt, "tolerance": 0, **size}
    try:
        terrio.set_network_enabled(False)
        terrio.set_grid_search_paths([])
        with rio.open(path) as src:
            with WarpedVRT(src, **grid) as vrt:
                assert vrt.block_shapes == [(128, 256)]
                expected = vrt.read(1, window=south)
            assert expected.all()
            with WarpedVRT(src, ONLY_BEST="YES", **grid) as vrt:
                for _ in range(2):
                    with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES.*BETA2007"):
                        vrt.read(1, window=germany)
                    np.testing.assert_array_equal(vrt.read(1, window=south), expected)
    finally:
        terrio.set_grid_search_paths(None)
        terrio.set_network_enabled(None)
