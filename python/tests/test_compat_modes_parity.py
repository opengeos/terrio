"""End-to-end tests for default vs GDAL-compat modes and native WKT2->WKT1 fallback.

Covers:
- Default `TERRIO_WARP_GRID=STABLE` vs `TERRIO_WARP_GRID=GDAL` on warp outputs.
- `TERRIO_GDAL_COMPAT=3.12` vs the default `TERRIO_GDAL_COMPAT=3.13` on resampled reads/warps.
- Warning emission on unrecognized `TERRIO_WARP_GRID` / `TERRIO_GDAL_COMPAT` values.
- `terrio.rio.crs.CRS.to_wkt()` native WKT1 export from WKT2 when `pyproj` is absent.
"""

from __future__ import annotations

import importlib
import warnings

import numpy as np
import pytest

import terrio
import terrio.rio as trio
from terrio.rio.crs import CRS
from terrio.rio.env import Env, GDALVersion
from terrio.rio.transform import from_origin

try:
    from osgeo import gdal as osgeo_gdal

    osgeo_gdal.UseExceptions()
    HAS_GDAL = True
except Exception:
    HAS_GDAL = False


def _make_sample_geotiff(path, *, nodata=None):
    """Write a small Float32 EPSG:4326 raster with a NaN pixel to exercise resampling modes."""
    arr = np.arange(1, 16 * 16 + 1, dtype=np.float32).reshape(1, 16, 16)
    arr[0, 5, 5] = np.nan
    transform = from_origin(-105.0, 40.0, 0.01, 0.01)
    kwargs = {}
    if nodata is not None:
        kwargs["nodata"] = nodata
    with trio.open(
        path,
        "w",
        driver="GTiff",
        height=16,
        width=16,
        count=1,
        dtype="float32",
        crs="EPSG:4326",
        transform=transform,
        **kwargs,
    ) as dst:
        dst.write(arr)


def test_warp_grid_stable_and_gdal_modes_both_run_cleanly(tmp_path, monkeypatch):
    """Both TERRIO_WARP_GRID=STABLE (default) and TERRIO_WARP_GRID=GDAL produce valid warps."""
    src = tmp_path / "src.tif"
    _make_sample_geotiff(src)
    out_stable = tmp_path / "stable.tif"
    out_gdal = tmp_path / "gdal.tif"

    monkeypatch.delenv("TERRIO_WARP_GRID", raising=False)
    monkeypatch.setenv("TERRIO_GDAL_COMPAT", "3.12")
    terrio.warp(str(src), str(out_stable), t_srs="EPSG:3857", resampling="bilinear")

    monkeypatch.setenv("TERRIO_WARP_GRID", "GDAL")
    terrio.warp(str(src), str(out_gdal), t_srs="EPSG:3857", resampling="bilinear")

    with trio.open(out_stable) as ds_s, trio.open(out_gdal) as ds_g:
        a = ds_s.read(1)
        b = ds_g.read(1)
        assert a.shape == b.shape
        assert ds_s.transform == ds_g.transform
        # Both modes agree on the interior non-NaN pixels within floating-point tolerance.
        valid = np.isfinite(a) & np.isfinite(b)
        assert valid.any()
        assert np.max(np.abs(a[valid] - b[valid])) < 1e-2


def test_gdal_compat_312_and_313_modes_are_selectable(tmp_path, monkeypatch):
    """TERRIO_GDAL_COMPAT=3.12 and 3.13 (default) select the documented resampled-read behavior."""
    src = tmp_path / "src_nan.tif"
    # NaN nodata makes the read masked so GDAL 3.12 vs 3.13 NaN handling diverges.
    _make_sample_geotiff(src, nodata=float("nan"))

    monkeypatch.delenv("TERRIO_GDAL_COMPAT", raising=False)
    assert terrio.gdal_compat() == "3.13"
    with Env(TERRIO_GDAL_COMPAT="3.12"):
        with trio.open(src) as ds:
            arr_312 = ds.read(
                1,
                out_shape=(7, 7),
                resampling=trio.enums.Resampling.bilinear,
            )

    with Env(TERRIO_GDAL_COMPAT="3.13"):
        with trio.open(src) as ds:
            arr_313 = ds.read(
                1,
                out_shape=(7, 7),
                resampling=trio.enums.Resampling.bilinear,
            )

    assert arr_312.shape == (7, 7)
    assert arr_313.shape == (7, 7)
    # GDAL 3.12 propagates NaN in masked bilinear resampling; 3.13 skips NaN with valid neighbors.
    assert np.isnan(arr_312).sum() > np.isnan(arr_313).sum()


def test_gdal_compat_313_matches_live_gdal_313(tmp_path):
    """TERRIO_GDAL_COMPAT=3.13 masked bilinear output matches live GDAL 3.13."""
    if not HAS_GDAL or not osgeo_gdal.VersionInfo("RELEASE_NAME").startswith("3.13"):
        pytest.skip("requires live GDAL 3.13 Python bindings")
    src = tmp_path / "src_nan_313.tif"
    _make_sample_geotiff(src, nodata=float("nan"))

    with Env(TERRIO_GDAL_COMPAT="3.13"):
        with trio.open(src) as ds:
            arr_313 = ds.read(
                1,
                out_shape=(7, 7),
                resampling=trio.enums.Resampling.bilinear,
            )

    g_ds = osgeo_gdal.Open(str(src))
    g_arr = g_ds.GetRasterBand(1).ReadAsArray(
        buf_xsize=7,
        buf_ysize=7,
        resample_alg=osgeo_gdal.GRIORA_Bilinear,
    )
    np.testing.assert_allclose(arr_313, g_arr, rtol=1e-5, atol=1e-5)


def test_gdal_version_runtime_is_the_compat_version(monkeypatch):
    """`GDALVersion.runtime()` follows TERRIO_GDAL_COMPAT, as terrio's behavior does."""

    def runtime():
        version = GDALVersion.runtime()
        assert f"{version.major}.{version.minor}" == terrio.gdal_compat()
        return version.major, version.minor

    monkeypatch.delenv("TERRIO_GDAL_COMPAT", raising=False)
    assert runtime() == (3, 13)
    assert GDALVersion.runtime().at_least("3.13")
    with Env(TERRIO_GDAL_COMPAT="3.12"):
        assert runtime() == (3, 12)
        assert not GDALVersion.runtime().at_least("3.13")
    assert runtime() == (3, 13)
    monkeypatch.setenv("TERRIO_GDAL_COMPAT", "3.12")
    assert runtime() == (3, 12)
    with Env(TERRIO_GDAL_COMPAT="3.13"):
        assert runtime() == (3, 13)


def test_invalid_warp_grid_and_gdal_compat_emit_warnings(tmp_path, monkeypatch):
    """Unrecognized TERRIO_WARP_GRID / TERRIO_GDAL_COMPAT values emit warnings."""
    src = tmp_path / "src_warn.tif"
    _make_sample_geotiff(src)

    monkeypatch.setenv("TERRIO_WARP_GRID", "BOGUS")
    with pytest.warns(UserWarning, match="TERRIO_WARP_GRID=BOGUS"):
        terrio.warp(str(src), str(tmp_path / "w1.tif"), t_srs="EPSG:3857")

    monkeypatch.setenv("TERRIO_WARP_GRID", "STABLE")
    monkeypatch.setenv("TERRIO_GDAL_COMPAT", "9.99")
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        terrio.warp(str(src), str(tmp_path / "w2.tif"), t_srs="EPSG:3857")
    assert any(
        "TERRIO_GDAL_COMPAT=9.99" in str(w.message)
        and "GDAL 3.13 behavior is used" in str(w.message)
        for w in caught
    )


def test_rio_crs_to_wkt_converts_wkt2_to_wkt1_without_pyproj(monkeypatch):
    """CRS.to_wkt() delegates WKT2->WKT1 conversion to terrio-crs when pyproj is unavailable."""
    wkt2 = (
        'PROJCRS["WGS 84 / UTM zone 32N",'
        'BASEGEOGCRS["WGS 84",'
        'DATUM["World Geodetic System 1984",'
        'ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1]]],'
        'PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]]],'
        'CONVERSION["UTM zone 32N",'
        'METHOD["Transverse Mercator",ID["EPSG",9807]],'
        'PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433]],'
        'PARAMETER["Longitude of natural origin",9,ANGLEUNIT["degree",0.0174532925199433]],'
        'PARAMETER["Scale factor at natural origin",0.9996,SCALEUNIT["unity",1]],'
        'PARAMETER["False easting",500000,LENGTHUNIT["metre",1]],'
        'PARAMETER["False northing",0,LENGTHUNIT["metre",1]]],'
        "CS[Cartesian,2],"
        'AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1]],'
        'AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1]],'
        'ID["EPSG",32632]]'
    )
    crs_mod = importlib.import_module("terrio.rio.crs")
    monkeypatch.setattr(crs_mod, "_pyproj", lambda: None)

    c = CRS.from_wkt(wkt2)
    out = c.to_wkt()
    assert out.startswith("PROJCS["), f"expected WKT1 PROJCS, got: {out}"
    assert c.equals("EPSG:32632")
