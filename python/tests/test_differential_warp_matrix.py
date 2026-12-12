# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Differential warp, resampled-read, overview, and VRT parameter sweeps against live GDAL.

Part of #1739 (Workstream 3): tests combinations of dtypes, nodata/masks/alpha,
non-square/rotated/whole-pixel-shifted affines, non-integer overview factors,
VRT nodata inheritance, and all 14 GDAL warp resamplers.
"""

from __future__ import annotations

from pathlib import Path

import numpy as np
import pytest

import terrio
import terrio.rio as rio

gdal = pytest.importorskip("osgeo.gdal")
osr = pytest.importorskip("osgeo.osr")

gdal.UseExceptions()
osr.UseExceptions()


def _write_gtiff(
    path: Path,
    array: np.ndarray,
    gt: tuple[float, float, float, float, float, float],
    *,
    epsg: int = 32611,
    nodata: float | None = None,
    gdal_type: int | None = None,
    mask: np.ndarray | None = None,
    color_interps: tuple[int, ...] | None = None,
) -> Path:
    if array.ndim == 2:
        array = array[np.newaxis]
    bands, h, w = array.shape
    if gdal_type is None:
        gdal_type = {
            np.dtype("uint8"): gdal.GDT_Byte,
            np.dtype("int16"): gdal.GDT_Int16,
            np.dtype("uint16"): gdal.GDT_UInt16,
            np.dtype("float32"): gdal.GDT_Float32,
            np.dtype("float64"): gdal.GDT_Float64,
        }[array.dtype]
    ds = gdal.GetDriverByName("GTiff").Create(str(path), w, h, bands, gdal_type)
    ds.SetGeoTransform(gt)
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(epsg)
    ds.SetSpatialRef(srs)
    if color_interps:
        for idx, ci in enumerate(color_interps, start=1):
            ds.GetRasterBand(idx).SetColorInterpretation(ci)
    for idx in range(bands):
        band = ds.GetRasterBand(idx + 1)
        band.WriteArray(array[idx])
        if nodata is not None:
            band.SetNoDataValue(nodata)
    if mask is not None:
        prev = gdal.GetConfigOption("GDAL_TIFF_INTERNAL_MASK")
        gdal.SetConfigOption("GDAL_TIFF_INTERNAL_MASK", "YES")
        try:
            ds.CreateMaskBand(gdal.GMF_PER_DATASET)
            ds.GetRasterBand(1).GetMaskBand().WriteArray(mask.astype(np.uint8))
        finally:
            gdal.SetConfigOption("GDAL_TIFF_INTERNAL_MASK", prev)
    ds = None
    return path


ALL_RESAMPLERS = [
    "nearest",
    "bilinear",
    "cubic",
    "cubicspline",
    "lanczos",
    "average",
    "rms",
    "mode",
    "max",
    "min",
    "med",
    "q1",
    "q3",
    "sum",
]


@pytest.mark.parametrize("resampler", ALL_RESAMPLERS)
@pytest.mark.parametrize(
    ("dtype", "nodata"),
    [
        (np.float32, -9999.0),
        (np.int16, -32768),
        (np.uint8, 0),
    ],
)
def test_warp_all_14_resamplers_against_gdal(
    tmp_path: Path, gdal_warp_grid, resampler: str, dtype, nodata
):
    """Compare all 14 GDAL warp resamplers on a reprojected grid with nodata holes."""
    rng = np.random.default_rng(1739)
    h, w = 48, 64
    if np.issubdtype(dtype, np.floating):
        arr = rng.uniform(10.0, 500.0, (h, w)).astype(dtype)
    elif dtype == np.uint8:
        # Keep uint8 samples <= 49 so 2x2 sum aggregation does not saturate at 255.
        arr = rng.integers(1, 50, (h, w), dtype=dtype)
    else:
        arr = rng.integers(1, 2000, (h, w), dtype=dtype)
    arr[:8, :10] = nodata
    arr[20:26, 25:33] = nodata

    src = _write_gtiff(
        tmp_path / "src.tif",
        arr,
        (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0),
        epsg=32611,
        nodata=nodata,
    )
    g_out = tmp_path / "gdal.tif"
    t_out = tmp_path / "terrio.tif"

    gdal_resamp = "near" if resampler == "nearest" else resampler
    gdal.Warp(
        str(g_out),
        str(src),
        dstSRS="EPSG:3857",
        xRes=60.0,
        yRes=60.0,
        resampleAlg=gdal_resamp,
        dstNodata=nodata,
    )
    terrio.warp(
        str(src),
        str(t_out),
        t_srs="EPSG:3857",
        tr=(60.0, 60.0),
        resampling=gdal_resamp,
        dstnodata=nodata,
    )

    g_ds, t_ds = gdal.Open(str(g_out)), gdal.Open(str(t_out))
    ga = g_ds.GetRasterBand(1).ReadAsArray().astype(np.float64)
    ta = t_ds.GetRasterBand(1).ReadAsArray().astype(np.float64)
    assert ga.shape == ta.shape

    gv = ga != nodata
    tv = ta != nodata
    both = gv & tv
    assert both.any()
    # Allow small boundary differences on mode/quantile/area edge weights (#703).
    mismatch_rate = float(np.sum(gv != tv)) / ga.size
    assert mismatch_rate <= 0.02, f"{resampler}/{dtype}: valid mismatch rate {mismatch_rate:.3f}"
    if resampler in ("nearest", "bilinear", "cubic", "cubicspline", "lanczos"):
        tol = 1.0 if np.issubdtype(dtype, np.integer) else 1e-2
        max_diff = float(np.max(np.abs(ga[both] - ta[both])))
        assert max_diff <= tol, f"{resampler}/{dtype}: max diff {max_diff} > {tol}"
    elif resampler in ("average", "rms"):
        # Interior pixels away from outer borders agree tightly; borders can reflect #703.
        interior = np.zeros_like(both)
        interior[2:-2, 2:-2] = both[2:-2, 2:-2]
        assert interior.any()
        tol = 2.0 if np.issubdtype(dtype, np.integer) else 0.5
        max_diff = float(np.max(np.abs(ga[interior] - ta[interior])))
        assert max_diff <= tol, f"{resampler}/{dtype}: interior max diff {max_diff} > {tol}"
    elif resampler == "sum":
        interior = np.zeros_like(both)
        interior[2:-2, 2:-2] = both[2:-2, 2:-2]
        assert interior.any()
        tol = 2.0 if dtype == np.uint8 else (10.0 if dtype == np.int16 else 5.0)
        max_diff = float(np.max(np.abs(ga[interior] - ta[interior])))
        assert max_diff <= tol, f"{resampler}/{dtype}: interior max diff {max_diff} > {tol}"
    elif resampler in ("max", "min", "med", "q1", "q3"):
        exact_rate = float(np.mean(ga[both] == ta[both]))
        assert exact_rate >= 0.95, f"{resampler}/{dtype}: exact match rate {exact_rate:.3f} < 0.95"
    elif resampler == "mode":
        if np.issubdtype(dtype, np.integer):
            exact_rate = float(np.mean(ga[both] == ta[both]))
            assert exact_rate >= 0.90, (
                f"{resampler}/{dtype}: exact match rate {exact_rate:.3f} < 0.90"
            )
        else:
            # Continuous random float32 values have no ties within a 2x2 footprint, so tie-breaking
            # order is arbitrary; check that terrio emits valid source-range samples.
            valid_src = arr[arr != nodata]
            assert float(np.min(ta[both])) >= float(np.min(valid_src))
            assert float(np.max(ta[both])) <= float(np.max(valid_src))


@pytest.mark.parametrize("resampler", ["nearest", "bilinear", "cubic", "cubicspline", "lanczos"])
def test_whole_pixel_shifted_grid_matches_gdal(tmp_path: Path, resampler: str):
    """Whole-pixel shifted aligned grids copy source samples rather than over-smoothing (#1672)."""
    rng = np.random.default_rng(7)
    arr = rng.uniform(0.0, 100.0, (32, 32)).astype(np.float32)
    src = _write_gtiff(
        tmp_path / "src.tif",
        arr,
        (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0),
        epsg=32611,
        nodata=-9999.0,
    )
    g_out = tmp_path / "gdal_shift.tif"
    t_out = tmp_path / "terrio_shift.tif"
    # Shift by exactly +3 columns, +2 rows (90m east, 60m south).
    bounds = (500090.0, 4099040.0, 500960.0, 4099940.0)
    gdal_resamp = "near" if resampler == "nearest" else resampler
    gdal.Warp(
        str(g_out), str(src), outputBounds=bounds, xRes=30.0, yRes=30.0, resampleAlg=gdal_resamp
    )
    terrio.warp(
        str(src), str(t_out), t_srs="EPSG:32611", te=bounds, tr=(30.0, 30.0), resampling=gdal_resamp
    )

    g_ds, t_ds = gdal.Open(str(g_out)), gdal.Open(str(t_out))
    ga = g_ds.GetRasterBand(1).ReadAsArray()
    ta = t_ds.GetRasterBand(1).ReadAsArray()
    assert ga.shape == ta.shape
    np.testing.assert_allclose(ta, ga, rtol=1e-5, atol=1e-4)


@pytest.mark.parametrize("resampler", ["nearest", "bilinear", "average"])
def test_nonsquare_and_non_integer_overview_resample_matches_gdal(tmp_path: Path, resampler: str):
    """Non-square pixels and non-integer overview downsample factors agree with GDAL (#1181)."""
    rng = np.random.default_rng(1181)
    arr = rng.uniform(10.0, 200.0, (97, 83)).astype(np.float32)
    src = _write_gtiff(
        tmp_path / "nonsquare.tif",
        arr,
        (500000.0, 30.0, 0.0, 4100000.0, 0.0, -15.0),
        epsg=32611,
        nodata=-9999.0,
    )
    # Build GDAL overviews at factor 2 and 4 so overview selection is exercised.
    ds = gdal.Open(str(src), gdal.GA_Update)
    ds.BuildOverviews("AVERAGE", [2, 4])
    ds = None

    g_out = tmp_path / "g_out.tif"
    gdal_resamp = "near" if resampler == "nearest" else resampler
    # Non-integer ratio against both base (83x97) and overviews (42x49, 21x25).
    gdal.Translate(str(g_out), str(src), width=31, height=37, resampleAlg=gdal_resamp)
    with rio.open(src) as r:
        enum = getattr(rio.enums.Resampling, resampler)
        ta = r.read(1, out_shape=(37, 31), resampling=enum)
    g_ds = gdal.Open(str(g_out))
    ga = g_ds.GetRasterBand(1).ReadAsArray()
    assert ta.shape == ga.shape
    np.testing.assert_allclose(ta, ga, rtol=1e-4, atol=1e-3)


def test_vrt_simple_source_inherits_nodata_on_average_read(tmp_path: Path):
    """VRT SimpleSource without band NoDataValue excludes source nodata on average read (#1386)."""
    arr = np.full((16, 16), 100.0, dtype=np.float32)
    arr[:4, :4] = -9999.0
    src = _write_gtiff(
        tmp_path / "src_nd.tif", arr, (0.0, 1.0, 0.0, 16.0, 0.0, -1.0), epsg=4326, nodata=-9999.0
    )
    vrt = tmp_path / "plain.vrt"
    vrt.write_text(
        f"""<VRTDataset rasterXSize="16" rasterYSize="16">
  <VRTRasterBand dataType="Float32" band="1">
    <SimpleSource>
      <SourceFilename relativeToVRT="0">{src}</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="16" ySize="16"/>
      <DstRect xOff="0" yOff="0" xSize="16" ySize="16"/>
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
"""
    )
    g_ds = gdal.Open(str(vrt))
    ga = g_ds.GetRasterBand(1).ReadAsArray(
        buf_xsize=4, buf_ysize=4, resample_alg=gdal.GRIORA_Average
    )
    with rio.open(vrt) as r:
        ta = r.read(1, out_shape=(4, 4), resampling=rio.enums.Resampling.average)
    np.testing.assert_allclose(ta, ga, rtol=1e-5, atol=1e-4)


def test_warp_with_internal_mask_and_rgb_color_interp_matches_gdal(tmp_path: Path, gdal_warp_grid):
    """Warping a 3-band RGB GeoTIFF with an internal mask band agrees with GDAL."""
    rng = np.random.default_rng(1750)
    arr = rng.integers(10, 240, (3, 32, 32), dtype=np.uint8)
    mask = np.full((32, 32), 255, dtype=np.uint8)
    mask[:8, :8] = 0
    src = _write_gtiff(
        tmp_path / "rgb_masked.tif",
        arr,
        (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0),
        epsg=32611,
        mask=mask,
        color_interps=(gdal.GCI_RedBand, gdal.GCI_GreenBand, gdal.GCI_BlueBand),
    )
    g_out = tmp_path / "g_rgb.tif"
    t_out = tmp_path / "t_rgb.tif"
    gdal.Warp(
        str(g_out),
        str(src),
        dstSRS="EPSG:3857",
        xRes=60.0,
        yRes=60.0,
        resampleAlg="bilinear",
        dstAlpha=True,
    )
    terrio.warp(
        str(src),
        str(t_out),
        t_srs="EPSG:3857",
        tr=(60.0, 60.0),
        resampling="bilinear",
        dst_alpha=True,
    )
    g_ds, t_ds = gdal.Open(str(g_out)), gdal.Open(str(t_out))
    assert t_ds.RasterCount == g_ds.RasterCount == 4
    ga = g_ds.ReadAsArray().astype(np.int16)
    ta = t_ds.ReadAsArray().astype(np.int16)
    assert ga.shape == ta.shape
    # Alpha band masks out the masked corner identically, and RGB bands agree on opaque pixels.
    np.testing.assert_array_equal(ga[3] == 255, ta[3] == 255)
    opaque = (ga[3] == 255) & (ta[3] == 255)
    assert opaque.any()
    assert not opaque.all(), "expected masked corner to produce transparent output pixels"
    assert int(np.max(np.abs(ga[:3, opaque] - ta[:3, opaque]))) <= 1
