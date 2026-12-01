"""Color tables, category names, and raster attribute tables (RATs) on Python Raster."""

from __future__ import annotations

import numpy as np

import terrio

TRANSFORM = (140.0, 0.01, 0.0, -30.0, 0.0, -0.01)


def test_geotiff_color_table_categories_and_rat_roundtrip(tmp_path):
    """GeoTIFF palette, PAM categories and GDAL_METADATA RAT round-trip in Python."""
    data = (np.arange(16, dtype=np.uint8).reshape(1, 4, 4)) % 3
    palette = [(10, 20, 30, 255), (200, 0, 0, 255), (0, 200, 0, 255)]
    categories = ["water", "urban & road", "forest <old>"]
    rat = {
        "row0Min": 10.0,
        "binSize": 2.5,
        "tableType": "thematic",
        "fieldDefn": [
            {"index": 0, "name": "Value", "type": 0, "usage": 5},
            {"index": 1, "name": "Area", "type": 1, "usage": 0},
            {"index": 2, "name": "Class", "type": 2, "usage": 2},
        ],
        "row": [
            {"index": 0, "f": [0, 1.25, "water"]},
            {"index": 1, "f": [1, 2.5, "urban & road"]},
            {"index": 2, "f": [2, 3.75, "forest <old>"]},
        ],
    }

    path = tmp_path / "classes.tif"
    raster = terrio.Raster.from_array(data, TRANSFORM)
    raster.write(
        str(path),
        colormap=palette,
        band_metadata=[{"color_interp": "Palette", "categories": categories, "rat": rat}],
    )
    assert (tmp_path / "classes.tif.aux.xml").is_file()

    for lazy in (True, False):
        opened = terrio.open_raster(str(path), lazy=lazy)
        assert opened.color_table is not None
        assert len(opened.color_table) == 256
        assert opened.color_table[:3] == palette
        assert opened.band_categories(1) == categories
        assert opened.band_rat(1) == rat
        assert opened.band_metadata[0]["categories"] == categories
        assert opened.band_metadata[0]["rat"] == rat

    summary = terrio.info(str(path))
    b1 = summary["bands"][0]
    assert b1["colorTable"]["palette"] == "RGB"
    assert b1["colorTable"]["count"] == 256
    assert b1["colorTable"]["entries"][:3] == [list(c) for c in palette]
    assert b1["categories"] == categories
    assert b1["rat"] == rat

    # Copy to PNG preserves palette, categories, and RAT via PLTE + .png.aux.xml.
    png_path = tmp_path / "classes.png"
    terrio.translate(str(path), str(png_path))
    png = terrio.open_raster(str(png_path))
    assert png.color_table is not None
    assert png.color_table[:3] == palette
    assert png.band_categories(1) == categories
    assert png.band_rat(1) == rat
