"""A COG's overviews are computed in the source's blocks, whichever way it is written.

GDAL's COG driver chunks the overviews it computes by the source's block (a power of two from 64
to 4096), and a Float64 cubic overview across infinities, which turn to NaN, changes with it.
`convert` follows it; `write`, `to_bytes` and the pipeline's outputs must write the same pixels.
"""

import pathlib

import numpy as np
import pytest

import terrio

COLS, ROWS = 4096, 2048
TRANSFORM = [0.0, 1.0, 0.0, float(ROWS), 0.0, -1.0]


def _source(tmp_path, tile):
    """A Float64 GeoTIFF of `tile`-pixel tiles: +inf before column 1034, -1 after."""
    values = np.where(np.arange(COLS) < 1034, np.inf, -1.0) * np.ones((ROWS, 1))
    path = str(tmp_path / f"source-{tile}.tif")
    raster = terrio.Raster.from_array(values[None], TRANSFORM, "EPSG:32631", None)
    raster.write(path, driver="GTiff", tile_size=tile, compress="DEFLATE")
    return path


def _overview(path):
    raster = terrio.open_raster(path, lazy=True)
    width, height = raster.overviews[0]
    return raster.read(1, window=(0, 0, width, height), overview=0)


@pytest.mark.parametrize("tile", [512, 128])
def test_every_writer_computes_overviews_as_convert_does(tmp_path, tile):
    src = _source(tmp_path, tile)
    converted = str(tmp_path / "convert.tif")
    terrio.convert(src, converted, format="COG")
    expected = _overview(converted)
    nan = int(np.isnan(expected).sum())
    # GDAL 3.13.3's overview has 6144 NaN pixels with 512-pixel chunks, 10232 with 128-pixel ones.
    assert nan == (6144 if tile == 512 else 10232)

    written = str(tmp_path / "write.tif")
    terrio.open_raster(src, lazy=True).write(written, driver="COG")
    assert pathlib.Path(written).read_bytes() == pathlib.Path(converted).read_bytes()

    got = terrio.open_raster(src, lazy=True).to_bytes("bytes.tif", driver="COG")
    assert got == pathlib.Path(converted).read_bytes()

    piped = str(tmp_path / "pipe.tif")
    result = terrio.pipeline(f"read '{src}' ! write '{piped}' --of COG")
    piped_bytes = tmp_path / "pipe-bytes.tif"
    piped_bytes.write_bytes(result.output_bytes()[piped])
    result.write_outputs()
    for path in (piped, str(piped_bytes)):
        np.testing.assert_array_equal(_overview(path), expected, err_msg=path)


def test_a_raster_in_memory_has_no_source_block(tmp_path):
    """A raster read whole has no source blocks: its overviews are computed in 128-pixel chunks."""
    src = _source(tmp_path, 512)
    written = str(tmp_path / "write.tif")
    terrio.open_raster(src).write(written, driver="COG")
    assert int(np.isnan(_overview(written)).sum()) == 10232
    got = terrio.open_raster(src).to_bytes("bytes.tif", driver="COG")
    assert got == pathlib.Path(written).read_bytes()
