"""`terrio.rio.warp.transform` and `transform_geom` raise on out-of-domain and non-finite inputs.

GDAL's `OCTTransform` marks failed points with `HUGE_VAL` and returns FALSE, which rasterio
turns into an exception (observed against rasterio 1.5.0 / GDAL 3.12.1 and 1.5.2 / GDAL 3.12.2).
`terrio.rio.warp` raises `TransformError("Point outside of projection domain")` (a
`RasterioError` subclass) for the same failure cases, while `terrio.transform_points(...,
errcheck=False)` retains per-point `inf` output and `transform_bounds` keeps its pole and
antimeridian handling.
"""

from __future__ import annotations

import math
import warnings

import numpy as np
import pytest

import terrio
from terrio.rio import warp
from terrio.rio.errors import RasterioDeprecationWarning, RasterioError, TransformError

SRC = "EPSG:4326"
DST_UTM46 = "EPSG:32646"


def test_transform_error_is_rasterio_error():
    """`TransformError` is catchable as both `TransformError` and `RasterioError`."""
    assert issubclass(TransformError, RasterioError)
    with pytest.raises(RasterioError, match="Point outside of projection domain"):
        warp.transform(SRC, DST_UTM46, [180.0], [0.0])


@pytest.mark.parametrize(
    "xs,ys",
    [
        ([180.0], [0.0]),
        ([90.0, 180.0], [0.0, 0.0]),
        ([180.0, 90.0], [0.0, 0.0]),
        ([180.0, -179.0], [0.0, 0.0]),
    ],
    ids=["single-bad", "good-then-bad", "bad-then-good", "all-bad"],
)
def test_transform_out_of_domain_raises_matching_rasterio(xs, ys):
    """Out-of-domain UTM points raise in both `terrio.rio.warp.transform` and rasterio.

    Args:
        xs: Input longitudes (degrees).
        ys: Input latitudes (degrees).
    """
    with pytest.raises(TransformError, match="Point outside of projection domain"):
        warp.transform(SRC, DST_UTM46, xs, ys)

    rasterio_err = pytest.importorskip("rasterio._err")
    rasterio_errors = pytest.importorskip("rasterio.errors")
    rasterio_warp = pytest.importorskip("rasterio.warp")
    with pytest.raises((rasterio_err.CPLE_BaseError, rasterio_errors.RasterioError)):
        rasterio_warp.transform(SRC, DST_UTM46, xs, ys)


@pytest.mark.parametrize(
    "src,dst,xs,ys,zs",
    [
        (SRC, DST_UTM46, [math.nan], [0.0], None),
        (SRC, DST_UTM46, [math.inf], [0.0], None),
        (SRC, DST_UTM46, [-math.inf], [0.0], None),
        (SRC, DST_UTM46, [90.0], [math.nan], None),
        (SRC, DST_UTM46, [90.0], [math.inf], None),
        (SRC, DST_UTM46, [90.0, math.nan], [0.0, 0.0], None),
        (SRC, DST_UTM46, [90.0, math.inf], [0.0, 0.0], None),
        (SRC, "EPSG:3857", [0.0], [95.0], None),
        (SRC, "EPSG:3857", [0.0, 0.0], [0.0, -95.0], None),
        (SRC, DST_UTM46, [180.0], [0.0], [100.0]),
        (SRC, DST_UTM46, [90.0], [0.0], [math.nan]),
        (SRC, DST_UTM46, [90.0], [0.0], [math.inf]),
        (SRC, DST_UTM46, [90.0, 91.0], [0.0, 0.0], [10.0, math.nan]),
    ],
)
def test_transform_nonfinite_and_invalid_domain_inputs_raise(src, dst, xs, ys, zs):
    """Non-finite ordinates (2D or 3D) and invalid projection latitudes raise `TransformError`.

    Args:
        src: Source CRS string.
        dst: Destination CRS string.
        xs: Input x coordinates.
        ys: Input y coordinates.
        zs: Optional input heights.
    """
    with pytest.raises(TransformError, match="Point outside of projection domain"):
        warp.transform(src, dst, xs, ys, zs)


@pytest.mark.parametrize(
    "xs,ys",
    [
        ([math.nan], [0.0]),
        ([math.inf], [0.0]),
    ],
    ids=["nan-identity", "inf-identity"],
)
def test_transform_identical_crs_nonfinite_inputs_raise(xs, ys):
    """Identical-CRS non-finite inputs raise `TransformError` under terrio's finite-output guard.

    Unlike non-identical transforms, GDAL's `OCTTransform` short-circuits identical CRSs and
    passes NaN/inf through unchanged; terrio.rio intentionally rejects non-finite outputs here.

    Args:
        xs: Input x coordinates.
        ys: Input y coordinates.
    """
    with pytest.raises(TransformError, match="Point outside of projection domain"):
        warp.transform(SRC, SRC, xs, ys)


def test_transform_none_height_raises_type_error():
    """`None` in `zs` keeps raising `TypeError` rather than being coerced to NaN."""
    with pytest.raises(TypeError):
        warp.transform(SRC, DST_UTM46, [90.0], [0.0], [None])


@pytest.mark.parametrize(
    "xs,ys,zs",
    [
        ([180.0], [0.0], [100.0]),
        ([90.0], [0.0], [math.nan]),
        ([90.0], [0.0], [math.inf]),
    ],
    ids=["bad-xy", "nan-z", "inf-z"],
)
def test_transform_3d_failures_match_rasterio(xs, ys, zs):
    """3D coordinate failures raise in both `terrio.rio.warp.transform` and rasterio.

    Args:
        xs: Input longitudes.
        ys: Input latitudes.
        zs: Input heights.
    """
    with pytest.raises(TransformError, match="Point outside of projection domain"):
        warp.transform(SRC, DST_UTM46, xs, ys, zs)

    rasterio_err = pytest.importorskip("rasterio._err")
    rasterio_errors = pytest.importorskip("rasterio.errors")
    rasterio_warp = pytest.importorskip("rasterio.warp")
    with pytest.raises((rasterio_err.CPLE_BaseError, rasterio_errors.RasterioError)):
        rasterio_warp.transform(SRC, DST_UTM46, xs, ys, zs)


def test_transform_valid_and_empty_inputs_unchanged():
    """Finite in-domain 2D/3D points and empty inputs match rasterio."""
    assert warp.transform(SRC, DST_UTM46, [], []) == ([], [])
    assert warp.transform(SRC, DST_UTM46, [], [], []) == ([], [], [])

    xs_2d, ys_2d = warp.transform(SRC, DST_UTM46, [90.0, 93.0], [0.0, 10.0])
    assert all(math.isfinite(v) for v in (*xs_2d, *ys_2d))

    xs_3d, ys_3d, zs_3d = warp.transform(SRC, DST_UTM46, [90.0, 93.0], [0.0, 10.0], [12.5, -4.0])
    assert zs_3d == [12.5, -4.0]

    rasterio_warp = pytest.importorskip("rasterio.warp")
    r_xs, r_ys = rasterio_warp.transform(SRC, DST_UTM46, [90.0, 93.0], [0.0, 10.0])
    np.testing.assert_allclose(xs_2d, r_xs, rtol=1e-12, atol=1e-9)
    np.testing.assert_allclose(ys_2d, r_ys, rtol=1e-12, atol=1e-9)

    r_xs3, r_ys3, r_zs3 = rasterio_warp.transform(
        SRC, DST_UTM46, [90.0, 93.0], [0.0, 10.0], [12.5, -4.0]
    )
    np.testing.assert_allclose(xs_3d, r_xs3, rtol=1e-12, atol=1e-9)
    np.testing.assert_allclose(ys_3d, r_ys3, rtol=1e-12, atol=1e-9)
    assert zs_3d == r_zs3


OUT_OF_DOMAIN_GEOMS = {
    "Point": {"type": "Point", "coordinates": (180.0, 0.0)},
    "Point-3D-nan-z": {"type": "Point", "coordinates": (90.0, 0.0, math.nan)},
    "Point-3D-inf-z": {"type": "Point", "coordinates": (90.0, 0.0, math.inf)},
    "MultiPoint": {"type": "MultiPoint", "coordinates": [(90.0, 0.0), (180.0, 0.0)]},
    "LineString": {"type": "LineString", "coordinates": [(90.0, 0.0), (180.0, 0.0)]},
    "Polygon": {
        "type": "Polygon",
        "coordinates": [[(90.0, 0.0), (91.0, 0.0), (180.0, 1.0), (90.0, 0.0)]],
    },
    "MultiPolygon": {
        "type": "MultiPolygon",
        "coordinates": [
            [[(90.0, 0.0), (91.0, 0.0), (91.0, 1.0), (90.0, 0.0)]],
            [[(90.0, 0.0), (91.0, 0.0), (180.0, 1.0), (90.0, 0.0)]],
        ],
    },
    "GeometryCollection": {
        "type": "GeometryCollection",
        "geometries": [
            {"type": "Point", "coordinates": (90.0, 0.0)},
            {"type": "Point", "coordinates": (180.0, 0.0)},
        ],
    },
    "list-of-geoms": [
        {"type": "Point", "coordinates": (90.0, 0.0)},
        {"type": "Point", "coordinates": (180.0, 0.0)},
    ],
}


@pytest.mark.parametrize("name", sorted(OUT_OF_DOMAIN_GEOMS))
def test_transform_geom_out_of_domain_raises_matching_rasterio(name):
    """Geometries with any out-of-domain or non-finite vertex raise in terrio.rio and rasterio.

    Args:
        name: Key in `OUT_OF_DOMAIN_GEOMS`.
    """
    geom = OUT_OF_DOMAIN_GEOMS[name]
    with pytest.raises(TransformError, match="Point outside of projection domain"):
        warp.transform_geom(SRC, DST_UTM46, geom)

    rasterio_err = pytest.importorskip("rasterio._err")
    rasterio_errors = pytest.importorskip("rasterio.errors")
    rasterio_warp = pytest.importorskip("rasterio.warp")
    with pytest.raises((rasterio_err.CPLE_BaseError, rasterio_errors.RasterioError, SystemError)):
        rasterio_warp.transform_geom(SRC, DST_UTM46, geom)


def test_transform_geom_precision_and_deprecated_antimeridian_with_bad_point():
    """`precision` and deprecated `antimeridian_cutting` still raise on failed vertices."""
    bad = {"type": "Point", "coordinates": (180.0, 0.0)}
    with pytest.raises(TransformError, match="Point outside of projection domain"):
        warp.transform_geom(SRC, DST_UTM46, bad, precision=3)

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        with pytest.raises(TransformError, match="Point outside of projection domain"):
            warp.transform_geom(SRC, DST_UTM46, bad, antimeridian_cutting=True)
    assert [w.category for w in caught] == [RasterioDeprecationWarning]


@pytest.mark.parametrize(
    "unsupported",
    [
        {
            "type": "Feature",
            "geometry": {"type": "Point", "coordinates": (90.0, 0.0)},
            "properties": {},
        },
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "geometry": {"type": "Point", "coordinates": (90.0, 0.0)},
                    "properties": {},
                }
            ],
        },
    ],
    ids=["Feature", "FeatureCollection"],
)
def test_transform_geom_unsupported_types_raise_value_error(unsupported):
    """Unsupported GeoJSON wrapper types keep raising `ValueError`, matching rasterio.

    Args:
        unsupported: Feature or FeatureCollection mapping.
    """
    with pytest.raises(ValueError, match="Unsupported geometry type"):
        warp.transform_geom(SRC, DST_UTM46, unsupported)

    rasterio_warp = pytest.importorskip("rasterio.warp")
    with pytest.raises(ValueError, match="Unsupported geometry type"):
        rasterio_warp.transform_geom(SRC, DST_UTM46, unsupported)


def test_transform_bounds_keeps_pole_and_antipodal_handling():
    """`transform_bounds` continues to return finite bounds across poles and UTM edges."""
    merc = warp.transform_bounds(SRC, "EPSG:3857", -180.0, -90.0, 180.0, 90.0)
    assert all(math.isfinite(v) for v in merc)
    utm = warp.transform_bounds(SRC, DST_UTM46, 179.0, -1.0, 180.0, 1.0)
    assert all(math.isfinite(v) for v in utm)


def test_native_transform_points_preserves_errcheck_false_infinity():
    """The native `terrio.transform_points` API keeps `errcheck=False` returning `inf` per point."""
    with pytest.raises(terrio.CRSError):
        terrio.transform_points([90.0, 180.0], [0.0, 0.0], SRC, DST_UTM46)
    xs, ys = terrio.transform_points([90.0, 180.0], [0.0, 0.0], SRC, DST_UTM46, errcheck=False)
    assert math.isfinite(xs[0]) and math.isfinite(ys[0])
    assert np.isposinf(xs[1]) and np.isposinf(ys[1])
