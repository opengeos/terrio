"""Source and destination alpha bands in `terrio.warp` (#1385)."""

from __future__ import annotations

import numpy as np
import pytest

import terrio
from terrio.rio.enums import ColorInterp
from terrio.rio.transform import from_origin

GT = (500000.0, 100.0, 0.0, 4500000.0, 0.0, -100.0)


def _rgba_arrays(size: int = 16) -> np.ndarray:
    yy, xx = np.mgrid[0:size, 0:size]
    r = ((xx * 17 + yy * 13 + 10) % 256).astype("uint8")
    g = ((xx * 7 + yy * 29 + 20) % 256).astype("uint8")
    b = ((xx * 23 + yy * 11 + 30) % 256).astype("uint8")
    a = np.full((size, size), 255, dtype="uint8")
    # Transparent interior hole and border, plus partial alpha gradient.
    a[4:8, 5:9] = 0
    a[-2:, :] = 0
    a[:, -2:] = 0
    partial = np.array([15, 16, 64, 128, 192, 255, 1, 128], dtype="uint8")
    a[size - 4, : len(partial)] = partial
    a[size - 3, : len(partial)] = partial
    # Distinct RGB behind transparent pixels to catch any alpha leakage.
    r[a == 0] = 250
    g[a == 0] = 5
    b[a == 0] = 250
    return np.stack([r, g, b, a])


def _write_rgba(path, data: np.ndarray, *, tag_alpha: bool = True, crs: str = "EPSG:3857") -> str:
    count, height, width = data.shape
    with terrio.rio.open(
        str(path),
        "w",
        driver="GTiff",
        height=height,
        width=width,
        count=count,
        dtype=str(data.dtype),
        crs=crs,
        transform=from_origin(GT[0], GT[3], GT[1], -GT[5]),
    ) as dst:
        dst.write(data)
        if tag_alpha and count == 4:
            dst.colorinterp = [
                ColorInterp.red,
                ColorInterp.green,
                ColorInterp.blue,
                ColorInterp.alpha,
            ]
    return str(path)


def test_warp_alpha_options_and_auto_detection(tmp_path):
    """Auto-detection, opt-out, explicit 1-based bands, dst_alpha, and compositing."""
    rgba_data = _rgba_arrays(16)
    rgba_path = _write_rgba(tmp_path / "rgba.tif", rgba_data, tag_alpha=True)
    rgb_path = _write_rgba(tmp_path / "rgb.tif", rgba_data[:3], tag_alpha=False)
    untagged_path = _write_rgba(tmp_path / "untagged.tif", rgba_data[:3], tag_alpha=False)

    # Auto-detect matches explicit src_alpha=4, dst_alpha=4 and preserves Alpha interpretation.
    for method in ("near", "bilinear", "cubic"):
        auto = terrio.warp(rgba_path, ts=(24, 24), resampling=method)
        explicit = terrio.warp(rgba_path, ts=(24, 24), resampling=method, src_alpha=4, dst_alpha=4)
        assert auto.count == 4
        np.testing.assert_array_equal(auto.read(), explicit.read())
        out_path = tmp_path / f"auto_{method}.tif"
        terrio.warp(rgba_path, str(out_path), ts=(24, 24), resampling=method)
        with terrio.rio.open(str(out_path)) as ds:
            assert list(ds.colorinterp) == [
                ColorInterp.red,
                ColorInterp.green,
                ColorInterp.blue,
                ColorInterp.alpha,
            ]

    # Opt-out variants all warp band 4 as an ordinary data band.
    off_false = terrio.warp(rgba_path, ts=(24, 24), resampling="bilinear", src_alpha=False)
    off_zero = terrio.warp(rgba_path, ts=(24, 24), resampling="bilinear", src_alpha=0)
    off_none = terrio.warp(rgba_path, ts=(24, 24), resampling="bilinear", src_alpha="none")
    np.testing.assert_array_equal(off_false.read(), off_zero.read())
    np.testing.assert_array_equal(off_false.read(), off_none.read())
    auto_bil = terrio.warp(rgba_path, ts=(24, 24), resampling="bilinear")
    assert not np.array_equal(auto_bil.read(), off_false.read())

    # dst_alpha=True / "last" adds a 4th Alpha band to a 3-band RGB source.
    added_bool = terrio.warp(rgb_path, t_srs="EPSG:4326", resampling="bilinear", dst_alpha=True)
    added_last = terrio.warp(rgb_path, t_srs="EPSG:4326", resampling="bilinear", dst_alpha="last")
    assert added_bool.count == 4
    np.testing.assert_array_equal(added_bool.read(), added_last.read())
    alpha_band = np.asarray(added_bool.read(4))
    assert (alpha_band == 255).any()
    assert set(np.unique(alpha_band).tolist()).issubset({0, 255})

    # src_alpha=True / "last" with dst_alpha=False drops the last band of an untagged 3-band raster.
    dropped = terrio.warp(
        untagged_path, ts=(20, 20), resampling="bilinear", src_alpha=True, dst_alpha=False
    )
    dropped_last = terrio.warp(
        untagged_path, ts=(20, 20), resampling="bilinear", src_alpha="last", dst_alpha="none"
    )
    assert dropped.count == 2
    np.testing.assert_array_equal(dropped.read(), dropped_last.read())

    # Non-alpha raster warps identically with default auto vs explicit opt-out.
    plain_auto = terrio.warp(rgb_path, t_srs="EPSG:4326", resampling="cubic")
    plain_off = terrio.warp(
        rgb_path, t_srs="EPSG:4326", resampling="cubic", src_alpha=False, dst_alpha=False
    )
    np.testing.assert_array_equal(plain_auto.read(), plain_off.read())

    # Multi-source compositing blends a semi-transparent top layer over an opaque bottom layer.
    bot = np.zeros((4, 8, 8), dtype="uint8")
    bot[0] = 200
    bot[3] = 255
    top = np.zeros((4, 8, 8), dtype="uint8")
    top[2] = 100
    top[3] = 128
    bot_path = _write_rgba(tmp_path / "bot.tif", bot, tag_alpha=True)
    top_path = _write_rgba(tmp_path / "top.tif", top, tag_alpha=True)
    comp = terrio.warp([bot_path, top_path], resampling="bilinear").read()
    assert int(comp[0, 4, 4]) in (99, 100)
    assert int(comp[2, 4, 4]) in (50, 51)
    assert int(comp[3, 4, 4]) == 255

    # Invalid alpha specifications fail closed.
    for bad in ("bogus", -1, 99):
        with pytest.raises(ValueError):
            terrio.warp(rgba_path, src_alpha=bad)
    with pytest.raises(ValueError):
        terrio.warp(rgba_path, dst_alpha=99)


@pytest.mark.usefixtures("gdal_warp_grid")
@pytest.mark.parametrize(
    "resampling", ["near", "bilinear", "cubic", "cubicspline", "lanczos", "average"]
)
def test_warp_rgba_matches_gdal_byte_identically(gdal, tmp_path, resampling):
    """4-band Byte RGBA warp with holes, edges and partial alpha matches GDAL byte-for-byte."""
    rgba_path = _write_rgba(tmp_path / "rgba.tif", _rgba_arrays(16), tag_alpha=True)

    # Upsampling (16x16 -> 24x24)
    expected = gdal.Warp(
        "", rgba_path, format="MEM", width=24, height=24, resampleAlg=resampling
    ).ReadAsArray()
    got = terrio.warp(rgba_path, ts=(24, 24), resampling=resampling).read()
    np.testing.assert_array_equal(got, expected)

    # Reprojection (EPSG:3857 -> EPSG:4326)
    expected_reproj = gdal.Warp(
        "", rgba_path, format="MEM", dstSRS="EPSG:4326", resampleAlg=resampling
    ).ReadAsArray()
    got_reproj = terrio.warp(rgba_path, t_srs="EPSG:4326", resampling=resampling).read()
    np.testing.assert_array_equal(got_reproj, expected_reproj)


@pytest.mark.usefixtures("gdal_warp_grid")
@pytest.mark.parametrize("resampling", ["bilinear", "cubic"])
def test_warp_alpha_flags_and_compositing_match_gdal(gdal, tmp_path, resampling):
    """Opt-out, dst_alpha creation, and multi-source RGBA compositing match GDAL byte-for-byte."""
    rgba_data = _rgba_arrays(16)
    rgba_path = _write_rgba(tmp_path / "rgba.tif", rgba_data, tag_alpha=True)
    rgb_path = _write_rgba(tmp_path / "rgb.tif", rgba_data[:3], tag_alpha=False)

    # Disable auto-detected source alpha (-nosrcalpha)
    expected_off = gdal.Warp(
        "",
        rgba_path,
        options=gdal.WarpOptions(
            options=["-of", "MEM", "-ts", "24", "24", "-r", resampling, "-nosrcalpha"]
        ),
    ).ReadAsArray()
    got_off = terrio.warp(rgba_path, ts=(24, 24), resampling=resampling, src_alpha=False).read()
    np.testing.assert_array_equal(got_off, expected_off)

    # Add destination alpha band to 3-band RGB (-dstalpha)
    expected_dst = gdal.Warp(
        "",
        rgb_path,
        format="MEM",
        dstSRS="EPSG:4326",
        resampleAlg=resampling,
        dstAlpha=True,
    ).ReadAsArray()
    got_dst = terrio.warp(rgb_path, t_srs="EPSG:4326", resampling=resampling, dst_alpha=True).read()
    np.testing.assert_array_equal(got_dst, expected_dst)

    # Multi-source partial-alpha compositing (GTiff so GDAL keeps dst alpha across passes)
    top = rgba_data.copy()
    top[0] = (255 - top[0]).astype("uint8")
    top[3] = np.where(top[3] > 0, 128, 0).astype("uint8")
    top_path = _write_rgba(tmp_path / "top.tif", top, tag_alpha=True)
    comp_path = str(tmp_path / f"gdal_comp_{resampling}.tif")
    expected_comp = gdal.Warp(
        comp_path,
        [rgba_path, top_path],
        width=24,
        height=24,
        resampleAlg=resampling,
    ).ReadAsArray()
    got_comp = terrio.warp([rgba_path, top_path], ts=(24, 24), resampling=resampling).read()
    np.testing.assert_array_equal(got_comp, expected_comp)
