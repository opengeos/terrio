"""`terrio.translate(src, dst)` writes the file `terrio translate` writes with the same options.

The output alone lacks what the file takes from the source: its overviews (a COG copies them, or
GDAL's virtual overviews of them when resized, windowed or retyped), its dataset mask and the
absence of a geotransform. The sizes expected of the overviews are GDAL 3.13.3's
(`gdal_translate -of COG`).
"""

import sys

import numpy as np
import pytest

import terrio
from terrio import rio
from terrio._terrio import cli_main
from terrio.rio.transform import from_origin

SIZE = 3000


def _write(path, data, mask=None, **profile):
    profile = {
        "driver": "GTiff",
        "width": data.shape[1],
        "height": data.shape[0],
        "count": 1,
        "dtype": data.dtype.name,
        "tiled": True,
        "blockxsize": 256,
        "blockysize": 256,
        **profile,
    }
    with rio.open(path, "w", **profile) as dst:
        dst.write(data, 1)
        if mask is not None:
            dst.write_mask(mask)
    return str(path)


def _values(size, dtype="uint16"):
    top = min(60000, np.iinfo(dtype).max)
    return np.random.default_rng(1847).integers(1, top, (size, size)).astype(dtype)


@pytest.fixture(scope="module")
def pyramid(tmp_path_factory):
    """A georeferenced GeoTIFF with overviews at factors 2, 4 and 8."""
    path = tmp_path_factory.mktemp("pyramid") / "src.tif"
    _write(path, _values(SIZE), crs="EPSG:32631", transform=from_origin(500000, 5000000, 10, 10))
    terrio.add_overviews(str(path), [2, 4, 8], resampling="average")
    return str(path)


def _cli(src, dst, *args):
    argv = ["terrio", "translate", src, str(dst), *args]
    assert cli_main(argv, [sys.executable]) == 0
    return dst.read_bytes()


CASES = {
    "copy": ({}, [], [(1500, 1500), (750, 750), (375, 375)]),
    "outsize": (
        {"outsize": (1501, 1501)},
        ["--outsize", "1501", "1501"],
        [(750, 750), (375, 375), (188, 188)],
    ),
    "tr": ({"tr": (23, 23)}, ["--tr", "23", "23"], [(326, 326), (163, 163)]),
    "srcwin": (
        {"srcwin": (7, 9, 2001, 1999)},
        ["--srcwin", "7", "9", "2001", "1999"],
        [(1001, 1000), (500, 500), (250, 250)],
    ),
    "ot": ({"ot": "Float32"}, ["--ot", "Float32"], [(1500, 1500), (750, 750), (375, 375)]),
    "average": (
        {"outsize": (1501, 1501), "resampling": "average"},
        ["--outsize", "1501", "1501", "-r", "average"],
        [(750, 750), (375, 375), (188, 188)],
    ),
}


@pytest.mark.parametrize("lazy", [False, True], ids=["path", "lazy"])
@pytest.mark.parametrize("case", CASES)
def test_a_cog_takes_the_overviews_the_command_gives_it(tmp_path, pyramid, case, lazy):
    """A path and a lazy `Raster` give the command's bytes, and GDAL's overview sizes."""
    kwargs, args, sizes = CASES[case]
    src = terrio.open_raster(pyramid, lazy=True) if lazy else pyramid
    ours = tmp_path / "python.tif"
    returned = terrio.translate(src, str(ours), format="COG", **kwargs)
    assert ours.read_bytes() == _cli(pyramid, tmp_path / "cli.tif", "-f", "COG", *args)
    assert [tuple(s) for s in terrio.open_raster(str(ours), lazy=True).overviews] == sizes
    # The Raster returned is the one translated without a destination.
    alone = terrio.translate(src, **kwargs)
    np.testing.assert_array_equal(returned.read(), alone.read())
    assert returned.metadata == alone.metadata
    assert returned.transform == alone.transform


def _assert_same_file(ours, cli, driver):
    """The same COG, byte for byte, or the same GeoTIFF, whose directory the command, which writes
    it a strip at a time, places elsewhere."""
    if driver == "COG":
        assert ours.read_bytes() == cli.read_bytes()
        return
    with rio.open(ours) as a, rio.open(cli) as b:
        assert a.profile == b.profile
        assert a.tags() == b.tags()
        np.testing.assert_array_equal(a.read(), b.read())
        np.testing.assert_array_equal(a.dataset_mask(), b.dataset_mask())


@pytest.mark.parametrize("driver", ["GTiff", "COG"])
@pytest.mark.parametrize(
    "kwargs,args",
    [
        ({}, []),
        ({"ot": "Float32"}, ["--ot", "Float32"]),
        ({"outsize": (150, 150)}, ["--outsize", "150", "150"]),
    ],
    ids=["copy", "ot", "outsize"],
)
def test_the_dataset_mask_is_written(tmp_path, driver, kwargs, args):
    data = _values(300, "uint8")
    mask = np.full(data.shape, 255, "uint8")
    mask[40:120, 60:200] = 0
    src = _write(tmp_path / "src.tif", data, mask, crs="EPSG:32631")
    ours = tmp_path / "python.tif"
    terrio.translate(src, str(ours), format=driver, **kwargs)
    _cli(src, tmp_path / "cli.tif", "-f", driver, *args)
    _assert_same_file(ours, tmp_path / "cli.tif", driver)
    step = 300 // kwargs.get("outsize", (300, 300))[0]
    with rio.open(ours) as ds:
        expected = mask if step == 1 else mask[1::2, 1::2]
        np.testing.assert_array_equal(ds.dataset_mask(), expected)


def test_a_format_without_masks_refuses_a_masked_source(tmp_path):
    """As the command, instead of dropping the mask."""
    data = _values(64, "uint8")
    src = _write(tmp_path / "src.tif", data, np.where(data > 99, 255, 0).astype("uint8"))
    with pytest.raises(terrio.TerrioError, match="does not preserve dataset masks"):
        terrio.translate(src, str(tmp_path / "out.png"))
    assert not (tmp_path / "out.png").exists()


@pytest.mark.parametrize("driver", ["GTiff", "COG"])
def test_an_absent_geotransform_stays_absent(tmp_path, driver):
    src = tmp_path / "src.tif"
    seed = _write(tmp_path / "seed.tif", _values(300))
    _cli(seed, src, "--co", "GEOREFERENCED=NO")
    ours = tmp_path / "python.tif"
    terrio.translate(str(src), str(ours), format=driver, ot="Float32")
    _cli(str(src), tmp_path / "cli.tif", "-f", driver, "--ot", "Float32")
    _assert_same_file(ours, tmp_path / "cli.tif", driver)
    with rio.open(ours) as ds:
        assert ds.transform.is_identity


def test_an_output_replaces_its_source(tmp_path, pyramid):
    """The source is read, with its overviews, before the file is replaced."""
    from shutil import copyfile

    path, expected = tmp_path / "in_place.tif", tmp_path / "expected.tif"
    copyfile(pyramid, path)
    terrio.translate(pyramid, str(expected), format="COG", outsize=(1501, 1501))
    terrio.translate(str(path), str(path), format="COG", outsize=(1501, 1501))
    assert path.read_bytes() == expected.read_bytes()
