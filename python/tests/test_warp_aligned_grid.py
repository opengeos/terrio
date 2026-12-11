"""Same-CRS whole-pixel-aligned warps copy source pixels, matching GDAL 3.12's
`GDALTransformIsTranslationOnPixelBoundaries()` fast path across `reproject`,
`terrio.warp`, and `WarpedVRT`, while sub-pixel shifts and scale changes still
resample identically to GDAL.
"""

import math
import platform
import sys

import numpy as np
import pytest

rasterio = pytest.importorskip("rasterio")

from affine import Affine  # noqa: E402
from rasterio.enums import Resampling as GR  # noqa: E402
from rasterio.vrt import WarpedVRT as GWarpedVRT  # noqa: E402
from rasterio.warp import reproject as g_reproject  # noqa: E402

import terrio  # noqa: E402
import terrio.rio  # noqa: E402
from terrio.rio.enums import Resampling as TR  # noqa: E402
from terrio.rio.vrt import WarpedVRT as TWarpedVRT  # noqa: E402
from terrio.rio.warp import reproject as t_reproject  # noqa: E402

CRS = "EPSG:32630"
SRC_T = Affine(10.0, 0.0, 500000.0, 0.0, -10.0, 4000000.0)
# On macOS ARM64, rasterio's Apple-Clang-built GDAL contracts `inv_gt[3] + y * inv_gt[5]` with
# hardware FMA when `1 / pix` is non-dyadic (`pix = 10.0` or `5.0`), shifting GDAL's sampled
# coordinates by ~2.2e-11 px (~4.4e-9 to 1.3e-8 in float64, and 1 LSB on exact `.5` integer ties).
_GDAL_ARM64_FMA = sys.platform == "darwin" and platform.machine() == "arm64"


def _warp(lib, src, src_t, dst_t, shape, method, **kw):
    dst = np.zeros(shape, src.dtype)
    fn, enum = (g_reproject, GR) if lib == "gdal" else (t_reproject, TR)
    fn(
        src,
        dst,
        src_transform=src_t,
        src_crs=CRS,
        dst_transform=dst_t,
        dst_crs=CRS,
        resampling=getattr(enum, method),
        tolerance=0,
        **kw,
    )
    return dst


@pytest.mark.parametrize("grid_invariant", [True, False])
def test_cubic_spline_impulse_on_identity_grid_matches_gdal(grid_invariant):
    """A single bright pixel warped onto its own grid is copied without blurring."""
    impulse = np.zeros((5, 5), dtype=np.float64)
    impulse[2, 2] = 600.0
    expected = _warp("gdal", impulse, SRC_T, SRC_T, (5, 5), "cubic_spline")
    actual = _warp(
        "terrio",
        impulse,
        SRC_T,
        SRC_T,
        (5, 5),
        "cubic_spline",
        grid_invariant=grid_invariant,
    )
    np.testing.assert_array_equal(expected, impulse)
    np.testing.assert_array_equal(actual, expected)


@pytest.mark.parametrize("grid_invariant", [True, False])
@pytest.mark.parametrize("dtype", ["float64", "float32", "uint16", "int16", "uint8"])
@pytest.mark.parametrize(
    "method", ["nearest", "bilinear", "cubic", "cubic_spline", "lanczos", "average", "rms"]
)
@pytest.mark.parametrize(
    "grid_name,dst_t,shape",
    [
        ("identity", SRC_T, (64, 64)),
        ("shift_+3_-2", Affine(10.0, 0.0, 500030.0, 0.0, -10.0, 4000020.0), (60, 60)),
    ],
)
def test_whole_pixel_aligned_grid_matches_gdal_bit_for_bit(
    grid_name, dst_t, shape, method, dtype, grid_invariant
):
    """Identity and whole-pixel shifted grids copy source values bit-for-bit."""
    rng = np.random.default_rng(0)
    base = rng.random((64, 64))
    if dtype == "float64":
        src = (base - 0.3) * 1000.0
    elif dtype == "float32":
        src = ((base - 0.3) * 1000.0).astype(np.float32)
    elif dtype == "uint16":
        src = np.round(base * 4000.0).astype(np.uint16)
    elif dtype == "int16":
        src = np.round((base - 0.5) * 4000.0).astype(np.int16)
    else:
        src = np.round(base * 255.0).astype(np.uint8)

    expected = _warp("gdal", src, SRC_T, dst_t, shape, method)
    actual = _warp("terrio", src, SRC_T, dst_t, shape, method, grid_invariant=grid_invariant)
    np.testing.assert_array_equal(actual, expected)
    if grid_name == "identity":
        np.testing.assert_array_equal(actual, src)


@pytest.mark.parametrize("grid_invariant", [True, False])
def test_cubic_spline_identity_preserves_nodata_hole_and_neighbours(grid_invariant):
    """A nodata pixel stays nodata and its neighbours keep their exact source values."""
    src = np.random.default_rng(0).random((64, 64)) * 1000.0
    src[30, 30] = -9999.0
    expected = _warp(
        "gdal",
        src,
        SRC_T,
        SRC_T,
        (64, 64),
        "cubic_spline",
        src_nodata=-9999.0,
        dst_nodata=-9999.0,
    )
    actual = _warp(
        "terrio",
        src,
        SRC_T,
        SRC_T,
        (64, 64),
        "cubic_spline",
        src_nodata=-9999.0,
        dst_nodata=-9999.0,
        grid_invariant=grid_invariant,
    )
    np.testing.assert_array_equal(expected, src)
    np.testing.assert_array_equal(actual, expected)


@pytest.mark.parametrize("pix", [8.0, 10.0, 16.0])
@pytest.mark.parametrize("sign", [-1.0, 1.0])
def test_cubic_spline_translation_thresholds_match_gdal(pix, sign):
    """Shifts of 9.54e-7 px still copy; 1.1e-6 px and 1-ulp pixel-size changes resample."""
    src = np.zeros((5, 5), dtype=np.float64)
    src[2, 2] = 600.0
    st = Affine(pix, 0.0, 500000.0, 0.0, -pix, 4000000.0)

    dt_copy = Affine(pix, 0.0, 500000.0 + sign * 9.54e-7 * pix, 0.0, -pix, 4000000.0)
    g_copy = _warp("gdal", src, st, dt_copy, (5, 5), "cubic_spline")
    t_copy = _warp("terrio", src, st, dt_copy, (5, 5), "cubic_spline")
    assert g_copy[2, 2] == 600.0
    np.testing.assert_array_equal(t_copy, g_copy)

    # Keep `atol=1e-9` on non-ARM64 platforms and dyadic pixel sizes (`8.0`, `16.0`); widen to
    # `1e-7` only on macOS ARM64 with non-dyadic `pix = 10.0` to absorb GDAL's ~4.4e-9 FMA drift.
    atol = 1e-7 if _GDAL_ARM64_FMA and pix == 10.0 else 1e-9

    dt_resample = Affine(pix, 0.0, 500000.0 + sign * 1.1e-6 * pix, 0.0, -pix, 4000000.0)
    g_res = _warp("gdal", src, st, dt_resample, (5, 5), "cubic_spline")
    t_res = _warp("terrio", src, st, dt_resample, (5, 5), "cubic_spline")
    assert g_res[2, 2] < 300.0
    np.testing.assert_allclose(t_res, g_res, rtol=0, atol=atol)

    px_ulp = math.nextafter(pix, pix + sign)
    dt_ulp = Affine(px_ulp, 0.0, 500000.0, 0.0, -pix, 4000000.0)
    g_ulp = _warp("gdal", src, st, dt_ulp, (5, 5), "cubic_spline")
    t_ulp = _warp("terrio", src, st, dt_ulp, (5, 5), "cubic_spline")
    assert g_ulp[2, 2] < 300.0
    np.testing.assert_allclose(t_ulp, g_ulp, rtol=0, atol=atol)


@pytest.mark.parametrize("grid_invariant", [True, False])
@pytest.mark.parametrize("dtype", ["float64", "uint16", "uint8"])
@pytest.mark.parametrize(
    "dst_t,shape",
    [
        (Affine(10.0, 0.0, 500005.0, 0.0, -10.0, 3999995.0), (63, 63)),
        (Affine(5.0, 0.0, 500000.0, 0.0, -5.0, 4000000.0), (128, 128)),
    ],
    ids=["shift_0.5px", "upsample_2x"],
)
def test_cubic_spline_controls_still_resample_like_gdal(dst_t, shape, dtype, grid_invariant):
    """A half-pixel shift and a 2x upsample still smooth identically to GDAL."""
    base = np.random.default_rng(0).random((64, 64))
    if dtype == "float64":
        src = base * 1000.0
    elif dtype == "uint16":
        src = np.round(base * 4000.0).astype(np.uint16)
    else:
        src = np.round(base * 255.0).astype(np.uint8)

    expected = _warp("gdal", src, SRC_T, dst_t, shape, "cubic_spline")
    actual = _warp(
        "terrio", src, SRC_T, dst_t, shape, "cubic_spline", grid_invariant=grid_invariant
    )
    if not _GDAL_ARM64_FMA:
        np.testing.assert_allclose(actual, expected, rtol=0, atol=1e-9)
    elif np.issubdtype(src.dtype, np.floating):
        # Both `shift_0.5px` (10.0 -> 10.0) and `upsample_2x` (10.0 -> 5.0) invert `SRC_T`'s
        # non-dyadic `1 / 10.0`, incurring up to ~1.3e-8 FMA drift in macOS ARM64 GDAL.
        np.testing.assert_allclose(actual, expected, rtol=0, atol=1e-7)
    else:
        # Integer pixels match bit-for-bit except where macOS ARM64 GDAL's FMA contraction nudges
        # an exact `.5` half-integer tie across the rounding boundary by 1 LSB.
        diff = np.abs(actual.astype(np.int64) - expected.astype(np.int64))
        mismatched = diff > 0
        if np.any(mismatched):
            assert int(diff.max()) <= 1
            exact = _warp(
                "terrio",
                src.astype(np.float64),
                SRC_T,
                dst_t,
                shape,
                "cubic_spline",
                grid_invariant=grid_invariant,
            )
            np.testing.assert_array_less(np.abs((exact[mismatched] % 1.0) - 0.5), 1e-7)


def test_native_warp_and_warpedvrt_copy_whole_pixel_aligned_grids(tmp_path):
    """`terrio.warp` and `WarpedVRT` match GDAL on identity and whole-pixel shifted grids."""
    src = np.random.default_rng(1).random((32, 32)) * 1000.0
    src[10, 12] = -9999.0
    path = tmp_path / "aligned.tif"
    with rasterio.open(
        path,
        "w",
        driver="GTiff",
        width=32,
        height=32,
        count=1,
        dtype="float64",
        crs=CRS,
        transform=SRC_T,
        nodata=-9999.0,
    ) as dst:
        dst.write(src, 1)

    shifted_t = Affine(10.0, 0.0, 500030.0, 0.0, -10.0, 4000020.0)
    for dst_t, shape in [(SRC_T, (32, 32)), (shifted_t, (30, 30))]:
        h, w = shape
        # Native terrio.warp (terrio.open_raster returns an in-memory Raster, not a context manager)
        r = terrio.open_raster(str(path))
        warped = terrio.warp(
            r,
            t_srs=CRS,
            dst_transform=dst_t.to_gdal(),
            ts=(w, h),
            resampling="cubicspline",
            dstnodata=-9999.0,
            et=0.0,
        ).read(1)
        # GDAL WarpedVRT vs terrio WarpedVRT
        with (
            rasterio.open(path) as gsrc,
            GWarpedVRT(
                gsrc,
                crs=CRS,
                transform=dst_t,
                width=w,
                height=h,
                resampling=GR.cubic_spline,
            ) as gvrt,
        ):
            expected = gvrt.read(1)
        with (
            terrio.rio.open(str(path)) as tsrc,
            TWarpedVRT(
                tsrc,
                crs=CRS,
                transform=dst_t,
                width=w,
                height=h,
                resampling=TR.cubic_spline,
            ) as tvrt,
        ):
            actual_vrt = tvrt.read(1)

        np.testing.assert_array_equal(warped, expected)
        np.testing.assert_array_equal(actual_vrt, expected)


def test_rotated_whole_pixel_translation_matches_gdal():
    """An identically rotated grid shifted by whole source pixels copies like GDAL."""
    src = np.zeros((5, 5), dtype=np.float64)
    src[2, 2] = 600.0
    rot_src = Affine(10.0, 2.0, 500000.0, 2.0, -10.0, 4000000.0)
    x0, y0 = rot_src * (1.0, 2.0)
    rot_dst = Affine(10.0, 2.0, x0, 2.0, -10.0, y0)
    expected = _warp("gdal", src, rot_src, rot_dst, (5, 5), "cubic_spline")
    actual = _warp("terrio", src, rot_src, rot_dst, (5, 5), "cubic_spline")
    assert expected[0, 1] == 600.0
    np.testing.assert_array_equal(actual, expected)
