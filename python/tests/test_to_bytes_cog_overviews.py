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


def _source(tmp_path, kind):
    raster = terrio.Raster.from_array(_pixels(), TRANSFORM, "EPSG:32631", 0)
    if kind == "memory":
        return raster
    path = str(tmp_path / f"{kind}.tif")
    raster.write(path, driver="GTiff", tile_size=256, compress="DEFLATE")
    if kind == "overviews":
        terrio.add_overviews(path, FACTORS)
    return terrio.open_raster(path, lazy=True)


def _levels(path):
    return len(terrio.open_raster(path, lazy=True).overviews)


@pytest.mark.parametrize("compress", ["DEFLATE", "LZW"])
@pytest.mark.parametrize("driver", ["COG", "GTiff"])
@pytest.mark.parametrize("kind", ["overviews", "none", "memory"])
def test_to_bytes_is_the_file_write_writes(tmp_path, kind, driver, compress):
    out = str(tmp_path / "out.tif")
    source = _source(tmp_path, kind)
    source.write(out, driver=driver, compress=compress)
    expected = pathlib.Path(out).read_bytes()
    got = _source(tmp_path, kind).to_bytes("out.tif", driver=driver, compress=compress)
    assert got == expected
    returned = str(tmp_path / "returned.tif")
    pathlib.Path(returned).write_bytes(got)
    assert _levels(returned) == _levels(out)
    if kind == "overviews" and driver == "COG":
        assert _levels(returned) == len(FACTORS)
