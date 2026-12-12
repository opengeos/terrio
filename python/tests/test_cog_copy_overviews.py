"""A COG written from a GeoTIFF with overviews copies them, as GDAL's COG driver does.

`gdal_translate -of COG` (`OVERVIEWS=AUTO`, the default) writes the source's overviews at the
sizes and with the pixels it stores them, not new ones computed with the COG's cubic resampling.
Each case writes a GeoTIFF with overviews with GDAL (rasterio), converts it with GDAL and with
terrio (`terrio.convert`, `Raster.write` and `write_raster`) and compares every level of every
band: the overview count, sizes and values. Skipped without rasterio.
"""

import numpy as np
import pytest

import terrio

rasterio = pytest.importorskip("rasterio")
import rasterio.shutil  # noqa: E402, F811 - importorskip assigned rasterio
from rasterio.enums import Resampling as RR  # noqa: E402
from rasterio.transform import from_origin  # noqa: E402


def _source(path, width, height, bands, factors, resampling=RR.average, nodata=None):
    rng = np.random.default_rng(width + height + bands)
    data = rng.integers(1, 60000, (bands, height, width)).astype("uint16")
    if nodata is not None:
        data[:, rng.random((height, width)) < 0.05] = nodata
    with rasterio.open(
        path,
        "w",
        driver="GTiff",
        width=width,
        height=height,
        count=bands,
        dtype="uint16",
        nodata=nodata,
        crs="EPSG:32631",
        transform=from_origin(500000, 4500000, 10, 10),
        tiled=True,
        blockxsize=256,
        blockysize=256,
        compress="deflate",
    ) as dst:
        dst.write(data)
        if factors:
            dst.build_overviews(factors, resampling)
    return str(path)


def _levels(path):
    """Every level (full resolution, then each overview) of a file, read by GDAL."""
    with rasterio.open(path) as ds:
        count = len(ds.overviews(1))
        out = [ds.read()]
    for i in range(count):
        with rasterio.open(path, overview_level=i) as ds:
            out.append(ds.read())
    return out


def _assert_same_levels(expected, actual, what):
    a, b = _levels(expected), _levels(actual)
    assert [x.shape for x in b] == [x.shape for x in a], f"{what}: level sizes"
    for i, (x, y) in enumerate(zip(a, b, strict=True)):
        assert np.array_equal(x, y), f"{what}: level {i} differs"


def _gdal(src, dst, **options):
    rasterio.shutil.copy(src, dst, driver="COG", compress="deflate", **options)
    return str(dst)


def _terrio(route, src, dst, **options):
    """The COG terrio writes from `src` through one of its entry points."""
    co = {k.upper(): str(v) for k, v in options.items()}
    dst = str(dst)
    if route == "convert":
        terrio.convert(src, dst, format="COG", compress="DEFLATE", options=co)
    elif route == "write":
        terrio.open_raster(src, lazy=True).write(dst, driver="COG", compress="DEFLATE", options=co)
    else:
        terrio.write_raster(
            terrio.open_raster(src, lazy=True), dst, "COG", compress="DEFLATE", options=co
        )
    return dst


ROUTES = ["convert", "write", "write_raster"]
# (width, height, bands, overview factors, nodata): gdaladdo's ceil sizes, factors a COG would not
# choose (3 and 9), fewer levels than the COG's, more levels than it computes.
CASES = [
    (3001, 2999, 1, [2, 4, 8], None),
    (1001, 999, 3, [2, 4], 0),
    (3001, 2999, 1, [3, 9], 7),
    (3001, 2999, 1, [2], None),
    (3001, 2999, 1, [2, 4, 8, 16, 32, 64], None),
]


@pytest.mark.parametrize("route", ROUTES)
@pytest.mark.parametrize("case", CASES, ids=lambda c: "x".join(map(str, c[:3])) + f"-{c[3]}")
def test_a_cog_copies_the_overviews_of_its_source(tmp_path, route, case):
    width, height, bands, factors, nodata = case
    src = _source(tmp_path / "src.tif", width, height, bands, factors, nodata=nodata)
    gdal = _gdal(src, tmp_path / "gdal.tif")
    ours = _terrio(route, src, tmp_path / "terrio.tif")
    with rasterio.open(gdal) as g, rasterio.open(ours) as t:
        assert t.overviews(1) == g.overviews(1)
        assert t.nodata == g.nodata
        assert t.crs == g.crs and t.transform == g.transform
        assert t.tags(ns="IMAGE_STRUCTURE").get("OVERVIEW_RESAMPLING") == g.tags(
            ns="IMAGE_STRUCTURE"
        ).get("OVERVIEW_RESAMPLING")
    _assert_same_levels(gdal, ours, f"{route} {case}")
    # The source's own overviews, not a coincidence of resampling: the COG's cubic ones differ.
    computed = _terrio(route, src, tmp_path / "computed.tif", overviews="IGNORE_EXISTING")
    levels, copied = _levels(computed), _levels(ours)
    assert len(levels) != len(copied) or any(
        not np.array_equal(a, b) for a, b in zip(levels, copied, strict=True)
    )


@pytest.mark.parametrize("route", ROUTES)
def test_the_overviews_option_is_gdals(tmp_path, route):
    src = _source(tmp_path / "src.tif", 3001, 2999, 1, [2, 4, 8])
    for mode in ("AUTO", "FORCE_USE_EXISTING", "IGNORE_EXISTING", "NONE"):
        gdal = _gdal(src, tmp_path / f"gdal-{mode}.tif", overviews=mode)
        ours = _terrio(route, src, tmp_path / f"terrio-{mode}.tif", overviews=mode)
        _assert_same_levels(gdal, ours, f"{route} OVERVIEWS={mode}")
    for count in (0, 1, 9):
        gdal = _gdal(src, tmp_path / f"gdal-{count}.tif", overview_count=count)
        ours = _terrio(route, src, tmp_path / f"terrio-{count}.tif", overview_count=count)
        _assert_same_levels(gdal, ours, f"{route} OVERVIEW_COUNT={count}")
    # The overview resampling does not apply to copied overviews, as in GDAL.
    gdal = _gdal(src, tmp_path / "gdal-resampling.tif", overview_resampling="nearest")
    ours = _terrio(route, src, tmp_path / "terrio-resampling.tif", overview_resampling="nearest")
    _assert_same_levels(gdal, ours, f"{route} OVERVIEW_RESAMPLING=NEAREST")
    with pytest.raises(terrio.TerrioError, match="OVERVIEWS"):
        _terrio(route, src, tmp_path / "bad.tif", overviews="SOMETIMES")


def test_a_raster_read_whole_has_no_overviews_to_copy(tmp_path):
    """Only a lazy raster keeps the file its overviews are in: a raster read whole holds pixels."""
    src = _source(tmp_path / "src.tif", 3001, 2999, 1, [3, 9])
    eager = str(tmp_path / "eager.tif")
    terrio.open_raster(src).write(eager, driver="COG", compress="DEFLATE")
    with rasterio.open(eager) as ds:
        assert ds.overviews(1) == [2, 4, 8]


def test_a_source_without_overviews_gets_computed_ones(tmp_path):
    src = _source(tmp_path / "src.tif", 3001, 2999, 1, [])
    _assert_same_levels(
        _gdal(src, tmp_path / "gdal.tif"), _terrio("convert", src, tmp_path / "t.tif"), "none"
    )
    _assert_same_levels(
        _gdal(src, tmp_path / "g2.tif", overviews="FORCE_USE_EXISTING"),
        _terrio("convert", src, tmp_path / "t2.tif", overviews="FORCE_USE_EXISTING"),
        "FORCE_USE_EXISTING",
    )


def _masks(path):
    """The dataset mask of every level, read by GDAL."""
    with rasterio.open(path) as ds:
        count = len(ds.overviews(1))
        out = [ds.dataset_mask()]
    for i in range(count):
        with rasterio.open(path, overview_level=i) as ds:
            out.append(ds.dataset_mask())
    return out


def test_a_mask_whose_overviews_have_no_masks_is_kept(tmp_path):
    """GDAL copies the overviews and generates the mask pyramid from the source's mask."""
    src = str(tmp_path / "src.tif")
    rng = np.random.default_rng(5)
    data = rng.integers(1, 250, (3, 999, 1001)).astype("uint8")
    mask = (rng.random((999, 1001)) > 0.3).astype("uint8") * 255
    with rasterio.open(
        src, "w", driver="GTiff", width=1001, height=999, count=3, dtype="uint8",
        crs="EPSG:32631", transform=from_origin(500000, 4500000, 10, 10),
        tiled=True, blockxsize=256, blockysize=256, compress="deflate",
    ) as dst:  # fmt: skip
        dst.write(data)
        dst.build_overviews([2, 4], RR.average)
        dst.write_mask(mask)  # after the overviews, which then have none
    gdal = _gdal(src, tmp_path / "gdal.tif")
    ours = _terrio("convert", src, tmp_path / "terrio.tif")
    _assert_same_levels(gdal, ours, "mask after the overviews")
    for i, (a, b) in enumerate(zip(_masks(gdal), _masks(ours), strict=True)):
        assert np.array_equal(a, b), f"level {i} mask differs"


def test_overviews_not_copied_are_reported_by_write(tmp_path):
    """A mask given with the call gets a generated mask pyramid: the overviews are computed."""
    src = _source(tmp_path / "src.tif", 1001, 999, 1, [2, 4])
    mask = np.full((999, 1001), 255, dtype="uint8")
    raster = terrio.open_raster(src, lazy=True)
    with pytest.warns(UserWarning, match="computed"):
        raster.write(str(tmp_path / "out.tif"), driver="COG", mask=mask)


def test_declined_masked_write_emits_one_warning_without_caller_mask_warning(tmp_path):
    """A declined masked copy warns once with the real reason, not a caller-mask warning."""
    import warnings

    src = str(tmp_path / "masked.tif")
    rng = np.random.default_rng(7)
    data = rng.integers(1, 250, (3, 256, 256)).astype("uint8")
    mask = (rng.random((256, 256)) > 0.3).astype("uint8") * 255
    with rasterio.open(
        src, "w", driver="GTiff", width=256, height=256, count=3, dtype="uint8",
        crs="EPSG:32631", transform=from_origin(500000, 4500000, 10, 10),
        tiled=True, blockxsize=64, blockysize=64, compress="deflate",
    ) as dst:  # fmt: skip
        dst.write(data)
        dst.write_mask(mask)
        dst.build_overviews([2, 4], RR.average)
    raster = terrio.open_raster(src, lazy=True)
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        raster.write(src, driver="COG")
    messages = [str(w.message) for w in caught]
    assert len(messages) == 1, messages
    assert "computed" in messages[0]
    assert "mask given with the options" not in messages[0]
