"""`terrio.translate(src, dst)` to a lossless GeoTIFF or COG writes it a strip of rows at a time.

It calls the function `terrio translate` calls, so the file is the command's, and the `Raster`
returned is opened lazily on it: the output is held neither whole nor twice. Other outputs keep the
output in memory, as before.
"""

import sys

import numpy as np
import pytest

import terrio
from terrio import rio
from terrio._terrio import cli_main
from terrio.rio.transform import from_origin

SIZE = 700

OPTIONS = {
    "none": ({}, []),
    "bands and window": (
        {"bands": [2, 1], "srcwin": (50, 30, 400, 300)},
        ["-b", "2", "-b", "1", "--srcwin", "50", "30", "400", "300"],
    ),
    "outsize bilinear": (
        {"outsize": (350, 350), "resampling": "bilinear"},
        ["--outsize", "350", "350", "--resampling", "bilinear"],
    ),
    "type and scale": (
        {"ot": "Byte", "scale": (0, 60000, 0, 255)},
        ["--ot", "Byte", "--scale", "0", "60000", "0", "255"],
    ),
    "nodata": ({"a_nodata": 7}, ["--a-nodata", "7"]),
}

OUTPUTS = {
    "GeoTIFF": ("out.tif", {}, []),
    "GeoTIFF DEFLATE": ("out.tif", {"compress": "DEFLATE"}, ["--compress", "DEFLATE"]),
    "GeoTIFF LZW": ("out.tif", {"compress": "LZW"}, ["--compress", "LZW"]),
    "GeoTIFF ZSTD tiled": (
        "out.tiff",
        {"compress": "ZSTD", "tile_size": 256},
        ["--compress", "ZSTD", "--tile-size", "256"],
    ),
    "COG": ("out.tif", {"format": "COG"}, ["--format", "COG"]),
}


@pytest.fixture(scope="module")
def source(tmp_path_factory):
    """A two-band georeferenced GeoTIFF."""
    path = tmp_path_factory.mktemp("src") / "src.tif"
    data = np.random.default_rng(2021).integers(1, 60000, (2, SIZE, SIZE)).astype("uint16")
    profile = {
        "driver": "GTiff",
        "width": SIZE,
        "height": SIZE,
        "count": 2,
        "dtype": "uint16",
        "crs": "EPSG:32631",
        "transform": from_origin(500000, 5000000, 10, 10),
        "tiled": True,
        "blockxsize": 256,
        "blockysize": 256,
    }
    with rio.open(path, "w", **profile) as dst:
        dst.write(data)
    return str(path)


def _input(source, given):
    if given == "path":
        return source
    return terrio.open_raster(source, lazy=given == "lazy Raster")


@pytest.mark.parametrize("output", OUTPUTS)
@pytest.mark.parametrize("option", OPTIONS)
@pytest.mark.parametrize("given", ["path", "lazy Raster", "Raster in memory"])
def test_a_paths_lossless_geotiff_is_the_commands_and_the_raster_is_read_from_it(
    tmp_path, source, output, option, given
):
    name, write, args = OUTPUTS[output]
    kwargs, cli_args = OPTIONS[option]
    expected = terrio.translate(source, **kwargs)
    dst = tmp_path / name
    returned = terrio.translate(_input(source, given), str(dst), **kwargs, **write)
    # A Raster given keeps the output in memory: its COG would get overviews computed, not its own.
    assert returned.is_lazy == (given == "path")
    np.testing.assert_array_equal(returned.read(), expected.read())
    assert returned.transform == expected.transform
    assert returned.nodata == expected.nodata
    if given == "path":
        cli = tmp_path / ("cli" + dst.suffix)
        assert (
            cli_main(["terrio", "translate", source, str(cli), *args, *cli_args], [sys.executable])
            == 0
        )
        assert dst.read_bytes() == cli.read_bytes()


@pytest.mark.parametrize(
    ("name", "write"),
    [
        ("out.tif", {"compress": "JPEG", "ot": "Byte"}),
        ("out.png", {"ot": "Byte"}),
        ("out.gtiff", {"format": "GTiff"}),
    ],
)
def test_other_outputs_keep_the_output_in_memory(tmp_path, source, name, write):
    returned = terrio.translate(source, str(tmp_path / name), bands=[1], **write)
    assert not returned.is_lazy
    expected = terrio.translate(source, bands=[1], ot=write.get("ot"))
    np.testing.assert_array_equal(returned.read(), expected.read())
    assert (tmp_path / name).exists()


def test_a_refused_translate_leaves_the_file_it_would_replace(tmp_path, source):
    dst = tmp_path / "out.tif"
    terrio.translate(source, str(dst))
    before = dst.read_bytes()
    with pytest.raises(ValueError, match="falls completely outside"):
        terrio.translate(source, str(dst), srcwin=(SIZE + 10, 0, 10, 10))
    assert dst.read_bytes() == before


def test_a_file_whose_raster_is_still_held_is_written_again(tmp_path, source):
    """A notebook cell run twice: the first `Raster` still reads `dst` when it is replaced."""
    dst = tmp_path / "out.tif"
    first = terrio.translate(source, str(dst), bands=[1])
    assert first.is_lazy
    second = terrio.translate(source, str(dst), bands=[2])
    np.testing.assert_array_equal(second.read(), terrio.translate(source, bands=[2]).read())


ALLOWED_CHILD = r"""
import sys
import numpy as np
import terrio
src, out = sys.argv[1], sys.argv[2]
expected = terrio.translate(src).read()
terrio.set_allowed_drivers(["PNG"], kind="raster")
for name, call in [("translate", lambda: terrio.translate(src, out + "t.tif")),
                   ("mosaic", lambda: terrio.mosaic([src], out + "m.tif"))]:
    r = call()
    print(name, r.is_lazy, bool(np.array_equal(r.read(), expected)))
"""


def test_an_output_the_allowed_drivers_cannot_read_back_stays_in_memory(tmp_path, source):
    """With only PNG allowed, the GeoTIFF written cannot be reopened: the output stays in memory."""
    import subprocess

    png = tmp_path / "src.png"
    terrio.translate(source, str(png), bands=[1])
    p = subprocess.run(
        [sys.executable, "-c", ALLOWED_CHILD, str(png), str(tmp_path / "o")],
        capture_output=True,
        text=True,
        check=False,
    )
    assert p.returncode == 0, p.stderr[-800:]
    assert p.stdout.split("\n")[:2] == ["translate False True", "mosaic False True"], (
        p.stdout + p.stderr[-800:]
    )
