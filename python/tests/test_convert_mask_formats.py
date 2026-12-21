"""`terrio.convert` of a masked raster keeps the mask in a GeoTIFF or a COG and refuses a format
that cannot hold it, as the CLI's convert does (it dropped the mask without a word)."""

import numpy as np
import pytest

import terrio
import terrio.rio as rio
from terrio.rio.transform import from_origin

SIZE = 64


def _source(tmp_path, kind, source, monkeypatch):
    """A GeoTIFF with an internal mask, a `.msk` sidecar or none, or a VRT over it."""
    rng = np.random.default_rng(3)
    pixels = rng.integers(1, 250, (1, SIZE, SIZE)).astype("uint8")
    mask = np.full((SIZE, SIZE), 255, "uint8")
    mask[:, :10] = 0
    mask[20:30, 15:50] = 0
    if kind == "sidecar":
        monkeypatch.setenv("GDAL_TIFF_INTERNAL_MASK", "NO")
    path = str(tmp_path / "src.tif")
    with rio.open(
        path, "w", driver="GTiff", width=SIZE, height=SIZE, count=1, dtype="uint8",
        crs="EPSG:32631", transform=from_origin(500000, 4500000, 10, 10),
        tiled=True, blockxsize=16, blockysize=16,
    ) as dst:  # fmt: skip
        dst.write(pixels)
        if kind != "none":
            dst.write_mask(mask)
    monkeypatch.undo()
    if source == "vrt":
        vrt = tmp_path / "src.vrt"
        vrt.write_text(
            f'<VRTDataset rasterXSize="{SIZE}" rasterYSize="{SIZE}"><SRS>EPSG:32631</SRS>'
            "<GeoTransform>500000,10,0,4500000,0,-10</GeoTransform>"
            '<VRTRasterBand dataType="Byte" band="1"><SimpleSource>'
            '<SourceFilename relativeToVRT="1">src.tif</SourceFilename><SourceBand>1</SourceBand>'
            "</SimpleSource></VRTRasterBand></VRTDataset>"
        )
        path = str(vrt)
    return path, pixels, mask


@pytest.mark.parametrize("source", ["tif", "vrt"])
@pytest.mark.parametrize("kind", ["internal", "sidecar", "none"])
@pytest.mark.parametrize(
    ("fmt", "ext"),
    [("GTiff", "tif"), ("COG", "tif"), ("PNG", "png"), ("Zarr", "zarr"), ("AAIGrid", "asc")],
)
def test_convert_keeps_the_source_mask_or_refuses(tmp_path, monkeypatch, source, kind, fmt, ext):
    src, pixels, mask = _source(tmp_path, kind, source, monkeypatch)
    dst = str(tmp_path / f"out.{ext}")
    # A VRT does not carry its sources' masks (as in GDAL and the CLI): converting it drops nothing.
    masked = kind != "none" and source == "tif"
    if masked and fmt not in ("GTiff", "COG"):
        with pytest.raises(Exception, match="does not preserve dataset masks"):
            terrio.convert(src, dst, format=fmt)
        assert not (tmp_path / f"out.{ext}").exists()
        return
    terrio.convert(src, dst, format=fmt)
    with rio.open(dst) as d:
        assert np.array_equal(d.read(), pixels)
        if fmt in ("GTiff", "COG"):
            assert np.array_equal(d.read_masks()[0], mask if masked else np.full_like(mask, 255))
