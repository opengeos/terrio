"""Rasters read whole have the file's mask, as those read by window do."""

import io
import zipfile

import numpy as np
import pytest

import terrio

PIXELS = np.arange(1, 49, dtype=np.uint8).reshape(6, 8)
MASK = np.where(PIXELS % 5 == 0, 0, 255).astype(np.uint8)


@pytest.fixture
def tif(tmp_path):
    path = tmp_path / "masked.tif"
    transform = (500000.0, 10.0, 0.0, 4500000.0, 0.0, -10.0)
    writer = terrio.GeoTiffWriter(
        str(path), 8, 6, 1, "uint8", transform, crs="EPSG:32631", mask=True
    )
    writer.write(PIXELS[None], MASK)
    writer.close()
    return path


def zipped(path):
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.write(path, "masked.tif")
    return buffer.getvalue()


def check(raster):
    assert not raster.is_lazy
    assert raster.has_mask
    assert np.array_equal(raster.read(1), PIXELS)
    assert np.array_equal(raster.read_mask(), MASK)
    assert np.array_equal(raster.read_mask(window=(2, 1, 4, 3)), MASK[1:4, 2:6])


def test_a_raster_opened_whole_has_the_mask(tif, tmp_path):
    archive = tmp_path / "masked.zip"
    archive.write_bytes(zipped(tif))
    for path in (str(tif), str(archive)):
        check(terrio.open(path))
        check(terrio.open_raster(path))


def test_a_raster_opened_from_bytes_has_the_mask(tif):
    check(terrio.open_bytes(tif.read_bytes(), "masked.tif"))
    check(terrio.open_bytes(zipped(tif), "masked.zip"))


def test_a_raster_opened_whole_has_the_mask_of_a_sidecar(tmp_path):
    path = tmp_path / "plain.tif"
    transform = (500000.0, 10.0, 0.0, 4500000.0, 0.0, -10.0)
    terrio.Raster.from_array(PIXELS[None], transform, "EPSG:32631").write(str(path))
    assert terrio.open_raster(str(path)).read_mask() is None
    sidecar = terrio.Raster.from_array(MASK[None], transform, "EPSG:32631")
    (tmp_path / "plain.tif.msk").write_bytes(sidecar.to_bytes("mask.tif"))
    lazy = terrio.open_raster(str(path), lazy=True)
    whole = terrio.open_raster(str(path))
    assert whole.has_mask == lazy.has_mask
    assert np.array_equal(whole.read_mask(), lazy.read_mask())


def test_a_raster_opened_whole_is_written_with_its_mask(tif, tmp_path):
    raster = terrio.open_raster(str(tif))
    for name in ("copy.tif", "copy.cog.tif"):
        out = tmp_path / name
        raster.write(str(out), driver="COG" if "cog" in name else None)
        check(terrio.open_raster(str(out)))
    check(terrio.open_bytes(raster.to_bytes("copy.tif"), "copy.tif"))


def test_a_raster_opened_whole_warps_as_its_path_does(tif):
    options = {"t_srs": "EPSG:4326", "dst_alpha": True}
    got = terrio.warp(terrio.open_raster(str(tif)), **options).read()
    assert np.array_equal(got, terrio.warp(str(tif), **options).read())
    assert (got[-1] == 0).any()
