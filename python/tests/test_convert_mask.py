"""`terrio.convert` keeps a source's mask with `srcwin` and `overview`, and refuses `t_srs` on a
masked source, as the CLI's convert does (it dropped the mask without a word)."""

import numpy as np
import pytest

import terrio
import terrio.rio as rio
from terrio.rio.enums import Resampling
from terrio.rio.transform import from_origin

SIZE = 64
WINDOW = (8, 4, 40, 36)


def _source(path, kind, monkeypatch):
    """A tiled GeoTIFF with one overview and a mask: internal, in a `.msk` sidecar, or none."""
    rng = np.random.default_rng(3)
    pixels = rng.integers(1, 250, (1, SIZE, SIZE)).astype("uint8")
    mask = np.full((SIZE, SIZE), 255, "uint8")
    mask[:, :10] = 0
    mask[20:30, 15:50] = 0
    if kind == "sidecar":
        monkeypatch.setenv("GDAL_TIFF_INTERNAL_MASK", "NO")
    with rio.open(
        path, "w", driver="GTiff", width=SIZE, height=SIZE, count=1, dtype="uint8",
        crs="EPSG:32631", transform=from_origin(500000, 4500000, 10, 10),
        tiled=True, blockxsize=16, blockysize=16,
    ) as dst:  # fmt: skip
        dst.write(pixels)
        dst.build_overviews([2], Resampling.nearest)
        if kind != "none":
            dst.write_mask(mask)
    monkeypatch.undo()
    return path


def _expected(path, option):
    """The pixels and the mask the CLI writes: the source's own, of the window or the overview."""
    with rio.open(path, overview_level=0) if option == "overview" else rio.open(path) as s:
        pixels, mask = s.read(), s.read_masks()[0]
    if option == "srcwin":
        x, y, w, h = WINDOW
        return pixels[:, y : y + h, x : x + w], mask[y : y + h, x : x + w]
    return pixels, mask


@pytest.mark.parametrize("fmt", ["GTiff", "COG"])
@pytest.mark.parametrize("kind", ["internal", "sidecar", "none"])
@pytest.mark.parametrize("option", ["plain", "srcwin", "overview", "t_srs"])
def test_convert_keeps_the_source_mask_or_refuses(tmp_path, monkeypatch, option, kind, fmt):
    src = _source(str(tmp_path / "src.tif"), kind, monkeypatch)
    dst = str(tmp_path / "out.tif")
    kwargs = {
        "plain": {},
        "srcwin": {"srcwin": WINDOW},
        "overview": {"overview": 0},
        "t_srs": {"t_srs": "EPSG:4326"},
    }[option]
    if option == "t_srs" and kind != "none":
        with pytest.raises(Exception, match="reprojection does not preserve dataset masks"):
            terrio.convert(src, dst, format=fmt, **kwargs)
        return
    terrio.convert(src, dst, format=fmt, **kwargs)
    with rio.open(dst) as d:
        pixels, mask = d.read(), d.read_masks()[0]
    if option == "t_srs":
        assert d.crs.to_epsg() == 4326
        return
    want_pixels, want_mask = _expected(src, option)
    assert np.array_equal(pixels, want_pixels)
    assert np.array_equal(mask, want_mask)


def test_convert_refuses_a_masked_window_to_a_format_without_masks(tmp_path, monkeypatch):
    src = _source(str(tmp_path / "src.tif"), "internal", monkeypatch)
    with pytest.raises(Exception, match="does not preserve dataset masks"):
        terrio.convert(src, str(tmp_path / "out.png"), srcwin=WINDOW)
    assert not (tmp_path / "out.png").exists()
