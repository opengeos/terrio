"""PNG adaptive row filtering (None first, matching libpng 1.6) and Deflate IDAT compression.

Verifies that all-zero rows receive filter byte 0 (None), sparse/smooth/ramp/empty tiles
produce compact IDAT payloads across ZLEVEL 1, 6 and 9, and all written PNGs decode
pixel-identically in both terrio and GDAL (via rasterio when available).
"""

import struct
import zlib

import numpy as np
import pytest

import terrio
import terrio.rio as rio

N = 256


def _idat_and_rows(png: bytes) -> tuple[bytes, bytes]:
    assert png.startswith(b"\x89PNG\r\n\x1a\n")
    pos, idat = 8, b""
    while pos < len(png):
        length, kind = struct.unpack(">I4s", png[pos : pos + 8])
        if kind == b"IDAT":
            idat += png[pos + 8 : pos + 8 + length]
        pos += 12 + length
    return idat, zlib.decompress(idat)


def _write_png_bytes(tmp_path, array: np.ndarray, zlevel: int = 6) -> bytes:
    path = tmp_path / f"tile_z{zlevel}.png"
    raster = terrio.Raster.from_array(array, (0.0, 1.0, 0.0, 0.0, 0.0, -1.0))
    raster.write(str(path), driver="PNG", options={"ZLEVEL": str(zlevel)})
    with rio.open(path) as src:
        np.testing.assert_array_equal(src.read(), array)
    return path.read_bytes()


def test_empty_rgba_uses_none_filter_and_compact_idat(tmp_path):
    empty = np.zeros((4, N, N), np.uint8)
    stride = N * 4 + 1
    for zlevel in (1, 6, 9):
        png = _write_png_bytes(tmp_path, empty, zlevel)
        idat, rows = _idat_and_rows(png)
        assert len(rows) == N * stride
        assert set(rows[::stride]) == {0}, f"ZLEVEL={zlevel}: expected only None (0) filter"
        assert len(idat) <= 350, f"ZLEVEL={zlevel}: empty RGBA IDAT was {len(idat)} B"


def test_sparse_corner_rgba_uses_none_for_zero_rows(tmp_path):
    rng = np.random.default_rng(12)
    y, x = np.mgrid[0:80, 0:80]
    array = np.zeros((4, N, N), np.uint8)
    smooth = np.stack([x * 2 + 20, y * 2 + 40, (x + y) + 30])
    array[:3, :80, :80] = np.clip(smooth + rng.normal(0, 4, (3, 80, 80)), 10, 245).astype(np.uint8)
    array[3, :80, :80] = 255
    stride = N * 4 + 1
    png6 = _write_png_bytes(tmp_path, array, 6)
    idat6, rows6 = _idat_and_rows(png6)
    # Rows 80..256 are all zero and must get filter None (0), including row 80 right after data.
    assert set(rows6[80 * stride :: stride]) == {0}
    png1 = _write_png_bytes(tmp_path, array, 1)
    idat1, _ = _idat_and_rows(png1)
    zlib_l1 = len(zlib.compress(rows6, level=1))
    assert len(idat1) <= zlib_l1, (
        f"ZLEVEL=1 IDAT ({len(idat1)} B) exceeded zlib level 1 ({zlib_l1} B)"
    )
    assert len(idat6) <= len(idat1)


def test_ramps_rgba_matches_compact_idat_across_zlevels(tmp_path):
    y, x = np.mgrid[0:N, 0:N]
    ramps = np.stack([y, x, (x + y) // 4, np.full((N, N), 255)]).astype(np.uint8)
    stride = N * 4 + 1
    idat6, rows6 = _idat_and_rows(_write_png_bytes(tmp_path, ramps, 6))
    idat1, _ = _idat_and_rows(_write_png_bytes(tmp_path, ramps, 1))
    assert rows6[0] == 1  # Sub on row 0
    assert set(rows6[stride::stride]) == {4}  # Paeth on rows 1..256
    assert len(idat6) <= 1_150, f"ramps ZLEVEL=6 IDAT was {len(idat6)} B"
    assert len(idat1) <= 2_500, f"ramps ZLEVEL=1 IDAT was {len(idat1)} B"


def test_render_empty_png_uses_none_filter():
    # A raster with all-nodata pixels renders to an all-zero transparent RGBA PNG.
    nodata_grid = np.full((1, N, N), -9999.0, dtype=np.float32)
    raster = terrio.Raster.from_array(nodata_grid, (0.0, 1.0, 0.0, 0.0, 0.0, -1.0), nodata=-9999.0)
    png = terrio.render(raster, width=N, height=N)
    idat, rows = _idat_and_rows(png)
    stride = N * 4 + 1
    assert set(rows[::stride]) == {0}
    assert len(idat) <= 350


@pytest.mark.parametrize("bands", [1, 2, 3, 4])
@pytest.mark.parametrize("dtype", ["uint8", "uint16"])
def test_gdal_roundtrip_all_band_counts_and_bit_depths(tmp_path, bands, dtype):
    rasterio = pytest.importorskip("rasterio")
    rng = np.random.default_rng(100 + bands)
    high = 256 if dtype == "uint8" else 65536
    array = rng.integers(0, high, size=(bands, 37, 41), dtype=dtype)
    # Include an all-zero row mid-image to exercise None selection alongside predictive filters.
    array[:, 13, :] = 0
    for zlevel in (1, 6, 9):
        path = tmp_path / f"b{bands}_{dtype}_z{zlevel}.png"
        raster = terrio.Raster.from_array(array, (0.0, 1.0, 0.0, 0.0, 0.0, -1.0))
        raster.write(str(path), driver="PNG", options={"ZLEVEL": str(zlevel)})
        with rasterio.open(path) as gdal_src:
            np.testing.assert_array_equal(gdal_src.read(), array)
        with rio.open(path) as terrio_src:
            np.testing.assert_array_equal(terrio_src.read(), array)
