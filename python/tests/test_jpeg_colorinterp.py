"""JPEGs (1-band gray and 3-band RGB), read and copied to GeoTIFF/COG as GDAL does.

GDAL's JPEG driver reports gray for 1-component JPEGs and red, green, blue for 3-component JPEGs
(`JPGRasterBand::GetColorInterpretation` in `frmts/jpeg/jpgdataset.cpp`, GDAL 3.13.3). Copies to
GeoTIFF, COG, and JPEG-compressed COG preserve those roles. Skipped without rasterio.
"""

import numpy as np
import pytest

rasterio = pytest.importorskip("rasterio")
pytest.importorskip("rasterio.shutil")

from rasterio.transform import from_origin  # noqa: E402

import terrio  # noqa: E402
import terrio.rio  # noqa: E402
import terrio.rio.shutil  # noqa: E402


def _write_gdal_jpeg(path, bands):
    height, width = 64, 64
    y, x = np.mgrid[0:height, 0:width]
    if bands == 1:
        data = ((2 * x + y) % 256).astype("uint8")[None, :, :]
    else:
        data = np.stack([np.full((height, width), 200), 2 * x + 40, 2 * y + 20]).astype("uint8")
    with rasterio.open(
        path,
        "w",
        driver="JPEG",
        width=width,
        height=height,
        count=bands,
        dtype="uint8",
        transform=from_origin(0, height, 1, 1),
    ) as dst:
        dst.write(data)
    return str(path)


@pytest.mark.parametrize("bands", [1, 3], ids=["gray", "rgb"])
def test_jpeg_colorinterp_matches_gdal(tmp_path, bands):
    src = _write_gdal_jpeg(tmp_path / f"src_{bands}.jpg", bands)
    with rasterio.open(src) as g, terrio.rio.open(src) as t:
        assert [c.name for c in t.colorinterp] == [c.name for c in g.colorinterp]
    expected_names = ["Gray"] if bands == 1 else ["Red", "Green", "Blue"]
    assert [m["color_interp"] for m in terrio.open(src).band_metadata] == expected_names
    assert [m["color_interp"] for m in terrio.open_raster(src).band_metadata] == expected_names


@pytest.mark.parametrize(
    "options",
    [{"driver": "GTiff"}, {"driver": "COG"}, {"driver": "COG", "compress": "JPEG"}],
    ids=["gtiff", "cog", "cog-jpeg"],
)
def test_rgb_jpeg_shutil_copy_matches_gdal(tmp_path, options):
    src = _write_gdal_jpeg(tmp_path / "rgb.jpg", 3)
    gdal_out = tmp_path / "gdal.tif"
    terrio_out = tmp_path / "terrio.tif"
    rasterio.shutil.copy(src, gdal_out, **options)
    terrio.rio.shutil.copy(src, terrio_out, **options)
    with rasterio.open(gdal_out) as g, terrio.rio.open(terrio_out) as t:
        assert (
            [c.name for c in t.colorinterp]
            == [c.name for c in g.colorinterp]
            == [
                "red",
                "green",
                "blue",
            ]
        )


def test_cmyk_jpeg_read_and_shutil_copy_keep_cmyk_roles(tmp_path):
    """A 4-band CMYK JPEG (exposed as 4 bands by terrio, matching GDAL with GDAL_JPEG_TO_RGB=NO)
    keeps cyan, magenta, yellow, black through `terrio.rio.open` and `shutil.copy` to GTiff/COG."""
    height, width = 32, 32
    y, x = np.mgrid[0:height, 0:width]
    cmyk = np.stack(
        [
            (x * 7) % 256,
            (y * 7) % 256,
            ((x + y) * 5) % 256,
            np.full((height, width), 40),
        ]
    ).astype("uint8")
    src = tmp_path / "cmyk.jpg"
    with rasterio.open(
        src,
        "w",
        driver="JPEG",
        width=width,
        height=height,
        count=4,
        dtype="uint8",
        transform=from_origin(0, height, 1, 1),
    ) as dst:
        dst.write(cmyk)

    want = ["cyan", "magenta", "yellow", "black"]
    with rasterio.Env(GDAL_JPEG_TO_RGB="NO"):
        with rasterio.open(src) as g, terrio.rio.open(src) as t:
            assert [c.name for c in t.colorinterp] == [c.name for c in g.colorinterp] == want

    for name, options in (("cmyk.tif", {"driver": "GTiff"}), ("cmyk-cog.tif", {"driver": "COG"})):
        out = tmp_path / name
        terrio.rio.shutil.copy(src, out, **options)
        with terrio.rio.open(out) as t:
            assert [c.name for c in t.colorinterp] == want, name
