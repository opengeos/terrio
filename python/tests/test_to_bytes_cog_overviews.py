"""`Raster.to_bytes` returns the file `Raster.write` writes, overviews included.

A COG written from a GeoTIFF with overviews copies them, as GDAL's COG driver does; the bytes of
`to_bytes` must be that file, not a COG with overviews computed anew.
"""

import pathlib

import numpy as np
import pytest

import terrio

TRANSFORM = [500000.0, 10.0, 0.0, 4500000.0, 0.0, -10.0]
FACTORS = [2, 4, 8]


def _pixels():
    rng = np.random.default_rng(7)
    return rng.integers(1, 60000, (2, 1400, 1500)).astype("uint16")


def _source_path(tmp_path, kind):
    raster = terrio.Raster.from_array(_pixels(), TRANSFORM, "EPSG:32631", 0)
    path = str(tmp_path / f"{kind}.tif")
    raster.write(path, driver="GTiff", tile_size=256, compress="DEFLATE")
    if kind == "overviews":
        terrio.add_overviews(path, FACTORS)
    return path


def _open_source(kind, path=None):
    if kind == "memory":
        return terrio.Raster.from_array(_pixels(), TRANSFORM, "EPSG:32631", 0)
    return terrio.open_raster(path, lazy=True)


def _levels(path):
    return len(terrio.open_raster(path, lazy=True).overviews)


@pytest.mark.parametrize("compress", ["DEFLATE", "LZW"])
@pytest.mark.parametrize("driver", ["COG", "GTiff"])
@pytest.mark.parametrize("kind", ["overviews", "none", "memory"])
def test_to_bytes_is_the_file_write_writes(tmp_path, kind, driver, compress):
    out = str(tmp_path / "out.tif")
    path = None if kind == "memory" else _source_path(tmp_path, kind)
    _open_source(kind, path).write(out, driver=driver, compress=compress)
    expected = pathlib.Path(out).read_bytes()
    got = _open_source(kind, path).to_bytes("out.tif", driver=driver, compress=compress)
    assert got == expected
    returned = str(tmp_path / "returned.tif")
    pathlib.Path(returned).write_bytes(got)
    assert _levels(returned) == _levels(out)
    if kind == "overviews" and driver == "COG":
        assert _levels(returned) == len(FACTORS)


def test_to_bytes_masked_source_warns_and_computes_overviews(tmp_path):
    """A masked GeoTIFF with overviews cannot copy them into memory; to_bytes warns and computes."""
    pixels = _pixels()[:, :512, :512]
    mask = np.full((512, 512), 255, dtype="uint8")
    mask[:, :128] = 0
    src = str(tmp_path / "masked.tif")
    terrio.Raster.from_array(pixels, TRANSFORM, "EPSG:32631").write(
        src, driver="GTiff", tile_size=256, compress="DEFLATE", mask=mask
    )
    terrio.add_overviews(src, [2, 4])
    raster = terrio.open_raster(src, lazy=True)
    with pytest.warns(UserWarning, match="not copied"):
        got = raster.to_bytes("out.tif", driver="COG", compress="DEFLATE", tile_size=256)
    returned = str(tmp_path / "returned.tif")
    pathlib.Path(returned).write_bytes(got)
    out_raster = terrio.open_raster(returned, lazy=True)
    assert out_raster.has_mask
    np.testing.assert_array_equal(out_raster.read_mask(), mask)
    assert len(out_raster.overviews) == 1
