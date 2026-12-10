"""Antimeridian-crossing bounds regressions for issue #1613."""

import warnings

import numpy as np
import pytest

from terrio.rio.crs import CRS
from terrio.rio.warp import transform, transform_bounds

SPHERE = CRS.from_proj4("+proj=longlat +R=6371229 +no_defs")
MERC_HALF_WORLD = 20037508.342789244

CROSSING_CASES = [
    ("sphere_0p1_global", SPHERE, (-180.05, -90.05, 179.95, 90.05)),
    ("sphere_0p25_global", SPHERE, (-180.125, -90.125, 179.875, 90.125)),
    ("sphere_0_360_shifted", SPHERE, (-0.125, -90.125, 359.875, 90.125)),
    ("sphere_0_360_exact", SPHERE, (0.0, -90.0, 360.0, 90.0)),
    ("sphere_180_540", SPHERE, (180.0, 0.0, 540.0, 10.0)),
    ("sphere_0_720", SPHERE, (0.0, 0.0, 720.0, 10.0)),
    ("sphere_partial_west", SPHERE, (-180.05, -10.0, -170.0, 10.0)),
    ("sphere_partial_east", SPHERE, (170.0, -10.0, 180.05, 10.0)),
    ("epsg4269_global", "EPSG:4269", (-180.05, -90.0, 179.95, 90.0)),
    (
        "epsg3857_global_shifted",
        "EPSG:3857",
        (-1.001 * MERC_HALF_WORLD, -1e6, 0.999 * MERC_HALF_WORLD, 1e6),
    ),
    (
        "epsg3857_aligned_0_2h",
        "EPSG:3857",
        (0.0, 0.0, 2.0 * MERC_HALF_WORLD, 1e6),
    ),
    (
        "epsg3857_aligned_h_3h",
        "EPSG:3857",
        (MERC_HALF_WORLD, 0.0, 3.0 * MERC_HALF_WORLD, 1e6),
    ),
    ("epsg32660_across_180", "EPSG:32660", (600000.0, 0.0, 900000.0, 1000000.0)),
    ("epsg3413_vertical_edge", "EPSG:3413", (-2e6, 0.5e6, -1e6, 2.5e6)),
]


@pytest.mark.parametrize("name,src,bounds", CROSSING_CASES, ids=[c[0] for c in CROSSING_CASES])
@pytest.mark.parametrize("densify", [0, 1, 2, 3, 4, 21, 100])
def test_antimeridian_crossing_expands_to_full_longitude(name, src, bounds, densify):
    """Boxes crossing the antimeridian expand to scalar [-180, 180] longitude bounds."""
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message="ballpark")
        out = transform_bounds(src, "EPSG:4326", *bounds, densify_pts=densify)
    assert (out[0], out[2]) == (-180.0, 180.0), f"{name} densify={densify}: {out}"
    assert out[1] <= out[3]
    assert all(np.isfinite(out))


def test_transformed_edge_points_lie_within_bounds():
    """Expanded bounds cover edge points missed by un-expanded sampled extremes."""
    box = (-180.05, -90.05, 179.95, 90.05)
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message="ballpark")
        probe_xs, probe_ys = transform(
            SPHERE, "EPSG:4326", [-180.05, -170.0, -163.6864, 0.0, 179.95], [-90.05] * 5
        )
        for densify in (0, 21, 100):
            steps = densify + 1
            sample_x = [box[0] + (box[2] - box[0]) * i / steps for i in range(steps + 1)]
            tx, _ = transform(SPHERE, "EPSG:4326", sample_x, [box[1]] * len(sample_x))
            raw_min_x, raw_max_x = min(tx), max(tx)
            # Without antimeridian expansion, sampled extremes miss longitudes near -180°.
            assert raw_min_x > -177.0
            if densify in (0, 21):
                assert probe_xs[1] < raw_min_x

            left, bottom, right, top = transform_bounds(
                SPHERE, "EPSG:4326", *box, densify_pts=densify
            )
            assert left < raw_min_x and right > raw_max_x
            assert (left, bottom, right, top) == (-180.0, -90.05, 180.0, 90.05)
            assert all(
                left <= x <= right and bottom <= y <= top
                for x, y in zip(probe_xs, probe_ys, strict=True)
            )


@pytest.mark.parametrize("densify", [0, 1, 2, 21, 100])
def test_identical_crs_and_exact_world_controls(densify):
    """Identical CRSs preserve bounds past ±180°, and exact [-180, 180] stays intact."""
    past = (-180.05, -90.0, 179.95, 90.0)
    assert transform_bounds("EPSG:4326", "EPSG:4326", *past, densify_pts=densify) == past
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message="ballpark")
        assert transform_bounds(
            SPHERE, "EPSG:4326", -180.0, -90.0, 180.0, 90.0, densify_pts=densify
        ) == (-180.0, -90.0, 180.0, 90.0)


@pytest.mark.parametrize(
    "src,bounds,expected_lon",
    [
        (SPHERE, (-120.0, -10.0, 120.0, 10.0), (-120.0, 120.0)),
        (SPHERE, (-179.0, -10.0, 179.0, 10.0), (-179.0, 179.0)),
        (SPHERE, (190.0, 0.0, 210.0, 10.0), (-170.0, -150.0)),
        (
            "EPSG:3857",
            (-0.9 * MERC_HALF_WORLD, -1e6, 0.9 * MERC_HALF_WORLD, 1e6),
            (-162.0, 162.0),
        ),
    ],
)
@pytest.mark.parametrize("densify", [0, 1, 2, 21])
def test_wide_non_crossing_boxes_keep_true_longitude_bounds(src, bounds, expected_lon, densify):
    """Wide boxes that stay inside (-180, 180) must not expand to [-180, 180] even at densify=0."""
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message="ballpark")
        out = transform_bounds(src, "EPSG:4326", *bounds, densify_pts=densify)
    np.testing.assert_allclose((out[0], out[2]), expected_lon, rtol=0, atol=1e-9)


@pytest.mark.parametrize("densify", [0, 21])
def test_alternate_units_prime_meridian_and_over(densify):
    """Grad units / Paris prime meridian expand to [-200, 200] grads; +over stays unwrapped."""
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message=".*outside its area of use")
        crossing = transform_bounds(
            "EPSG:4326", "EPSG:4807", -179.0, 40.0, -176.0, 45.0, densify_pts=densify
        )
        local = transform_bounds(
            "EPSG:4326", "EPSG:4807", 0.0, 40.0, 10.0, 45.0, densify_pts=densify
        )
    assert (crossing[0], crossing[2]) == (-200.0, 200.0)
    assert -10.0 < local[0] < local[2] < 20.0

    src_over = CRS.from_proj4("+proj=longlat +R=6371229 +over +no_defs")
    dst_over = CRS.from_proj4("+proj=longlat +R=6371000 +over +no_defs")
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message="ballpark")
        unwrapped = transform_bounds(
            src_over, dst_over, -180.05, -10.0, 179.95, 10.0, densify_pts=densify
        )
    np.testing.assert_allclose((unwrapped[0], unwrapped[2]), (-180.05, 179.95), rtol=0, atol=1e-9)


def test_low_densify_regional_probe_emits_no_warnings():
    """Synthetic antimeridian probes at densify_pts=0 emit no warnings on regional boxes."""
    with warnings.catch_warnings(record=True) as seen:
        warnings.simplefilter("always")
        out = transform_bounds(
            "EPSG:25830", "EPSG:4326", 500000, 4000000, 600000, 4100000, densify_pts=0
        )
    assert not seen
    assert -4.0 < out[0] < out[2] < -1.0


def test_antimeridian_policy_compared_with_rasterio():
    """Compare global sphere bounds with rasterio and document scalar vs wrapped UTM bounds."""
    rw = pytest.importorskip("rasterio.warp")
    from rasterio.crs import CRS as RioCRS

    rio_sphere = RioCRS.from_proj4("+proj=longlat +R=6371229 +no_defs")
    box = (-180.05, -90.05, 179.95, 90.05)
    rio_out = rw.transform_bounds(rio_sphere, "EPSG:4326", *box, densify_pts=21)
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message="ballpark")
        terrio_out = transform_bounds(SPHERE, "EPSG:4326", *box, densify_pts=21)
    assert (terrio_out[0], terrio_out[2]) == (rio_out[0], rio_out[2]) == (-180.0, 180.0)

    # For a regional UTM box crossing 180°, GDAL returns wrapped bounds (min_x > max_x);
    # terrio retains scalar ordering and expands longitude to [-180, 180].
    utm_box = (600000.0, 0.0, 900000.0, 1000000.0)
    rio_utm = rw.transform_bounds("EPSG:32660", "EPSG:4326", *utm_box, densify_pts=21)
    terrio_utm = transform_bounds("EPSG:32660", "EPSG:4326", *utm_box, densify_pts=21)
    assert rio_utm[0] > rio_utm[2]
    assert (terrio_utm[0], terrio_utm[2]) == (-180.0, 180.0)
    np.testing.assert_allclose(
        (terrio_utm[1], terrio_utm[3]), (rio_utm[1], rio_utm[3]), rtol=0, atol=1e-7
    )
