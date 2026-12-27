"""`terrio.mosaic(paths, dst)` writes the file `terrio mosaic` writes with the same options.

Both call the same function, which reads the sources by windows and writes a GeoTIFF a strip of
rows at a time, a COG too. The `Raster` returned is opened lazily on that file, so that the mosaic
is held neither whole nor twice.
"""

import os
import sys

import numpy as np
import pytest

import terrio
from terrio import rio
from terrio._terrio import cli_main
from terrio.rio.transform import from_origin

TILE = 400


def _write(path, data, *, origin=(500000, 5000000), res=10, crs="EPSG:32631", nodata=None):
    data = data if data.ndim == 3 else data[None]
    profile = {
        "driver": "GTiff",
        "width": data.shape[2],
        "height": data.shape[1],
        "count": data.shape[0],
        "dtype": data.dtype.name,
        "crs": crs,
        "transform": from_origin(origin[0], origin[1], res, res),
        "tiled": True,
        "blockxsize": 128,
        "blockysize": 128,
    }
    if nodata is not None:
        profile["nodata"] = nodata
    with rio.open(path, "w", **profile) as dst:
        dst.write(data)
    return str(path)


def _values(seed, shape, dtype="uint16"):
    rng = np.random.default_rng(seed)
    top = 30000 if np.dtype(dtype).kind == "f" else np.iinfo(dtype).max // 2
    return rng.integers(1, top, shape).astype(dtype)


def _tiles(folder, *, bands=1, dtype="uint16", nodata=None, overlap=0):
    """Four tiles side by side, one more tile east of them at half the resolution."""
    paths = []
    step = TILE - overlap
    for k, (col, row) in enumerate([(0, 0), (1, 0), (0, 1), (1, 1)]):
        data = _values(k, (bands, TILE, TILE), dtype)
        if nodata is not None:
            data[:, :20, :] = nodata
        origin = (500000 + col * step * 10, 5000000 - row * step * 10)
        paths.append(_write(folder / f"t{k}.tif", data, origin=origin, nodata=nodata))
    return paths


def _coarse(folder):
    """A tile of twice the pixel size, east of the others."""
    return _write(
        folder / "coarse.tif", _values(9, (TILE // 2, TILE // 2)), origin=(508000, 5000000), res=20
    )


def _utm32(folder):
    """A tile in another CRS, on the east side of the others."""
    return _write(
        folder / "utm32.tif", _values(8, (TILE, TILE)), origin=(240000, 5000000), crs="EPSG:32632"
    )


def _cli(paths, dst, *args):
    argv = ["terrio", "mosaic", *paths, str(dst), *args]
    assert cli_main(argv, [sys.executable]) == 0
    return dst.read_bytes()


def _kinds(folder):
    def made(name, build):
        (folder / name).mkdir()
        return build(folder / name)

    return {
        "adjacent": made("adjacent", _tiles),
        "bands": made("bands", lambda f: _tiles(f, bands=3, dtype="uint8")),
        "nodata": made("nodata", lambda f: _tiles(f, nodata=0, overlap=40)),
        "float": made("float", lambda f: _tiles(f, dtype="float32")),
        "resolutions": made("resolutions", lambda f: [*_tiles(f), _coarse(f)]),
        "crs": made("crs", lambda f: [*_tiles(f), _utm32(f)]),
    }


# (kind of sources, keyword arguments, command-line arguments)
CASES = {
    "adjacent": ("adjacent", {}, []),
    "bands": ("bands", {}, []),
    "nodata": ("nodata", {}, []),
    "nodata-set": (
        "nodata",
        {"srcnodata": 0, "dstnodata": 7},
        ["--srcnodata", "0", "--dstnodata", "7"],
    ),
    "float": ("float", {}, []),
    "separate": ("adjacent", {"separate": True}, ["--separate"]),
    "bands-chosen": ("bands", {"bands": [3, 1]}, ["-b", "3", "-b", "1"]),
    "tr": ("adjacent", {"tr": (20, 20)}, ["--tr", "20", "20"]),
    "tr-bilinear": (
        "adjacent",
        {"tr": (13, 13), "resampling": "bilinear"},
        ["--tr", "13", "13", "-r", "bilinear"],
    ),
    "te": (
        "adjacent",
        {"te": (500500, 4996000, 506500, 4999000)},
        ["--te", "500500", "4996000", "506500", "4999000"],
    ),
    "resolutions": ("resolutions", {}, []),
    "lowest": ("resolutions", {"resolution": "lowest"}, ["--resolution", "lowest"]),
    "reprojected": ("crs", {}, []),
}


@pytest.fixture(scope="module")
def kinds(tmp_path_factory):
    return _kinds(tmp_path_factory.mktemp("sources"))


@pytest.mark.parametrize("case", CASES)
def test_the_file_is_the_one_the_command_writes(tmp_path, kinds, case):
    """The same bytes, and the pixels of the mosaic computed in memory from the same sources."""
    kind, kwargs, args = CASES[case]
    paths = kinds[kind]
    ours = tmp_path / "python.tif"
    returned = terrio.mosaic(paths, str(ours), format="GTiff", **kwargs)
    assert ours.read_bytes() == _cli(paths, tmp_path / "cli.tif", "-f", "GTiff", *args)
    # The Raster returned reads the file; the sources given as Rasters give the same pixels.
    alone = terrio.mosaic([terrio.open_raster(p) for p in paths], **kwargs)
    assert returned.is_lazy
    assert (returned.count, returned.height, returned.width) == (
        alone.count,
        alone.height,
        alone.width,
    )
    assert returned.dtype == alone.dtype
    assert returned.nodata == alone.nodata
    assert returned.crs == alone.crs
    assert returned.transform == pytest.approx(alone.transform)
    np.testing.assert_array_equal(returned.read(), alone.read())


@pytest.mark.parametrize("case", CASES)
def test_a_cog_is_the_one_the_command_writes(tmp_path, kinds, case):
    """A lossless COG is written by strips too: the command's bytes, and the Raster returned reads
    the file, with the pixels of the mosaic computed in memory."""
    kind, kwargs, args = CASES[case]
    paths = kinds[kind]
    ours = tmp_path / "python.tif"
    returned = terrio.mosaic(paths, str(ours), format="COG", compress="DEFLATE", **kwargs)
    cli = _cli(paths, tmp_path / "cli.tif", "-f", "COG", "--compress", "DEFLATE", *args)
    assert ours.read_bytes() == cli
    alone = terrio.mosaic([terrio.open_raster(p) for p in paths], **kwargs)
    assert returned.is_lazy
    np.testing.assert_array_equal(returned.read(), alone.read())


@pytest.mark.parametrize(
    "kwargs,args",
    [
        ({"compress": "ZSTD", "tile_size": 64}, ["--compress", "ZSTD", "--tile-size", "64"]),
        ({"compress": "DEFLATE", "bigtiff": True}, ["--compress", "DEFLATE", "--bigtiff"]),
        ({"options": {"PREDICTOR": "2"}}, ["--co", "PREDICTOR=2"]),
    ],
    ids=["zstd-tiles", "bigtiff", "creation-option"],
)
def test_the_output_options_are_the_commands(tmp_path, kinds, kwargs, args):
    ours = tmp_path / "python.tif"
    terrio.mosaic(kinds["adjacent"], str(ours), format="GTiff", **kwargs)
    assert ours.read_bytes() == _cli(kinds["adjacent"], tmp_path / "cli.tif", "-f", "GTiff", *args)


@pytest.mark.parametrize(
    "kind,kwargs",
    [
        ("bands", {"compress": "JPEG", "format": "GTiff"}),
        ("bands", {"compress": "JPEG", "format": "COG"}),
        ("bands", {"options": {"COMPRESS": "JPEG", "JPEG_QUALITY": "40"}, "format": "GTiff"}),
        ("adjacent", {"options": {"NBITS": "12"}, "format": "GTiff"}),
        ("float", {"compress": "LERC", "options": {"MAX_Z_ERROR": "50"}, "format": "GTiff"}),
    ],
    ids=["jpeg-gtiff", "jpeg-cog", "jpeg-option", "nbits", "lossy-lerc"],
)
@pytest.mark.filterwarnings("ignore:One or more pixels clipped")
def test_a_lossy_file_leaves_the_mosaic_in_memory(tmp_path, kinds, kind, kwargs):
    """The pixels returned are the mosaic computed, as before, not those a lossy file stores."""
    paths = kinds[kind]
    returned = terrio.mosaic(paths, str(tmp_path / "lossy.tif"), **kwargs)
    alone = terrio.mosaic([terrio.open_raster(p) for p in paths])
    assert not returned.is_lazy
    np.testing.assert_array_equal(returned.read(), alone.read())
    assert (tmp_path / "lossy.tif").exists()


def test_a_format_without_strips_is_written_whole(tmp_path):
    """PNG: the sources are read whole, as the command does, and the mosaic stays in memory."""
    paths = [
        _write(tmp_path / "a.tif", _values(1, (64, 64), "uint8"), origin=(0, 640)),
        _write(tmp_path / "b.tif", _values(2, (64, 64), "uint8"), origin=(640, 640)),
    ]
    ours = tmp_path / "python.png"
    returned = terrio.mosaic(paths, str(ours), format="PNG")
    assert not returned.is_lazy  # held in memory, as before: only a GeoTIFF streams
    _cli(paths, tmp_path / "cli.png", "-f", "PNG")
    with rio.open(ours) as a, rio.open(tmp_path / "cli.png") as b:
        np.testing.assert_array_equal(a.read(), b.read())
    np.testing.assert_array_equal(returned.read(), rio.open(ours).read())


def test_sources_in_memory_still_give_a_file(tmp_path, kinds):
    """Rasters in memory are not paths the command can read: the mosaic is written from them."""
    paths = kinds["adjacent"]
    rasters = [terrio.open_raster(p) for p in paths]
    expected = _cli(paths, tmp_path / "cli.tif", "-f", "COG")
    for given in (rasters, [paths[0], rasters[1], *paths[2:]]):
        ours = tmp_path / "memory.tif"
        returned = terrio.mosaic(given, str(ours), format="COG")
        assert ours.read_bytes() == expected
        np.testing.assert_array_equal(returned.read(), terrio.open_raster(str(ours)).read())


def test_an_output_replaces_its_source(tmp_path, kinds):
    """A source named as the output is read before the file is replaced."""
    from shutil import copyfile

    paths = kinds["adjacent"]
    first = tmp_path / "first.tif"
    copyfile(paths[0], first)
    expected = tmp_path / "expected.tif"
    terrio.mosaic([str(first), *paths[1:]], str(expected), format="GTiff")
    returned = terrio.mosaic([str(first), *paths[1:]], str(first), format="GTiff")
    # The command writes the sources whole when one is the output, so the bytes may differ.
    np.testing.assert_array_equal(
        terrio.open_raster(str(first)).read(), terrio.open_raster(str(expected)).read()
    )
    np.testing.assert_array_equal(returned.read(), terrio.open_raster(str(expected)).read())


def test_a_failed_mosaic_leaves_nothing_behind(tmp_path, kinds):
    one_band = kinds["adjacent"]
    three_bands = kinds["bands"]
    out = tmp_path / "bad.tif"
    with pytest.raises(terrio.TerrioError):
        terrio.mosaic([one_band[0], three_bands[1]], str(out))
    assert not out.exists()


def test_a_failed_mosaic_keeps_the_file_it_would_replace(tmp_path, kinds):
    out = tmp_path / "existing.tif"
    out.write_bytes(b"not a raster")
    with pytest.raises(terrio.TerrioError):
        terrio.mosaic([kinds["adjacent"][0], kinds["bands"][1]], str(out))
    assert out.read_bytes() == b"not a raster"


def _truncated(src, dst):
    """A copy of a tile that opens but cannot be read to the end."""
    data = src.read_bytes() if hasattr(src, "read_bytes") else open(src, "rb").read()
    dst.write_bytes(data[: len(data) // 2])
    return str(dst)


def test_a_failed_mosaic_keeps_a_file_with_another_link(tmp_path, kinds):
    """The command writes a hard-linked output in place: the Python mosaic does not, as before."""

    out = tmp_path / "linked.tif"
    other = tmp_path / "other.tif"
    out.write_bytes(b"old bytes")
    os.link(out, other)
    bad = _truncated(kinds["adjacent"][1], tmp_path / "bad.tif")
    with pytest.raises(terrio.TerrioError):
        terrio.mosaic([kinds["adjacent"][0], bad, *kinds["adjacent"][2:]], str(out))
    assert other.read_bytes() == b"old bytes"
    assert out.read_bytes() == b"old bytes"


@pytest.mark.parametrize("name", ["result.png", "result.dat", "result"])
def test_a_geotiff_without_a_tiff_name_stays_in_memory(tmp_path, kinds, name):
    """The Raster returned is read back from `dst` by its extension: only .tif and .tiff stream."""
    returned = terrio.mosaic(kinds["adjacent"], str(tmp_path / name), format="GTiff")
    assert not returned.is_lazy
    alone = terrio.mosaic([terrio.open_raster(p) for p in kinds["adjacent"]])
    np.testing.assert_array_equal(returned.read(), alone.read())


@pytest.mark.parametrize("name", ["upper.TIF", "two.Tiff"])
def test_a_tiff_name_in_any_case_streams(tmp_path, kinds, name):
    returned = terrio.mosaic(kinds["adjacent"], str(tmp_path / name), format="GTiff")
    assert returned.is_lazy


def _failing_mosaic_keeps(out, kinds, tmp_path):
    bad = _truncated(kinds["adjacent"][1], tmp_path / "bad.tif")
    with pytest.raises(terrio.TerrioError):
        terrio.mosaic([kinds["adjacent"][0], bad, *kinds["adjacent"][2:]], str(out))
    assert out.read_bytes() == b"old bytes"


@pytest.mark.skipif(not hasattr(os, "getgroups"), reason="no groups")
def test_a_failed_mosaic_keeps_a_file_the_command_cannot_stage_in_another_group(tmp_path, kinds):
    """A file in another group of the user is written in place by the command: not streamed."""
    others = [g for g in os.getgroups() if g != os.stat(tmp_path).st_gid]
    if not others:
        pytest.skip("the user has no second group")
    out = tmp_path / "grouped.tif"
    out.write_bytes(b"old bytes")
    os.chown(out, -1, others[0])
    _failing_mosaic_keeps(out, kinds, tmp_path)


@pytest.mark.skipif(
    not hasattr(os, "geteuid") or os.geteuid() == 0, reason="root ignores permissions"
)
def test_a_failed_mosaic_keeps_a_file_in_a_folder_that_refuses_new_files(tmp_path, kinds):
    folder = tmp_path / "locked"
    folder.mkdir()
    out = folder / "out.tif"
    out.write_bytes(b"old bytes")
    folder.chmod(0o555)
    try:
        _failing_mosaic_keeps(out, kinds, tmp_path)
    finally:
        folder.chmod(0o755)


def test_a_virtual_mosaic_refuses_a_hard_link_of_a_source(tmp_path, kinds):
    from shutil import copyfile

    paths = kinds["adjacent"]
    first = tmp_path / "first.tif"
    copyfile(paths[0], first)
    link = tmp_path / "link.vrt"
    os.link(first, link)
    before = first.read_bytes()
    with pytest.raises(terrio.TerrioError, match="cannot overwrite one of its sources"):
        terrio.mosaic([str(first), *paths[1:]], str(link))
    assert first.read_bytes() == before


def test_a_virtual_mosaic_refuses_to_overwrite_an_hdf4_subdataset_source(tmp_path):
    from pathlib import Path
    from shutil import copyfile

    fixture = Path(__file__).resolve().parents[2] / "crates/terrio/tests/data/hdf4/grids.hdf"
    hdf = tmp_path / "grids.hdf"
    copyfile(fixture, hdf)
    link = tmp_path / "link.vrt"
    os.link(hdf, link)
    before = hdf.read_bytes()
    subdataset = f'HDF4_EOS:EOS_GRID:"{hdf}":"MOD Grid":yx'
    with pytest.raises(terrio.TerrioError, match="cannot overwrite one of its sources"):
        terrio.mosaic([subdataset], str(hdf), format="VRT")
    assert hdf.read_bytes() == before
    with pytest.raises(terrio.TerrioError, match="cannot overwrite one of its sources"):
        terrio.mosaic([subdataset], str(link))
    assert hdf.read_bytes() == before
