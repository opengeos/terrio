"""`terrio.convert` of a GeoTIFF to a GeoTIFF or a Zarr store streams it, as the CLI's convert does.

It read the whole raster, then wrote it: a 2 GiB COG peaked at 3.8 GB, and under a smaller memory
limit the convert was refused (`ResourceLimitError`) where GDAL's translate copies in ~130 MB. The
source is sparse (its blocks never written: a few KB on disk, 288 MiB of pixels).
"""

import os
import subprocess
import sys
from pathlib import Path

import numpy as np
import pytest

import terrio
import terrio.rio as rio
from terrio.rio.windows import Window

# uint16: 288 MiB of pixels, more than the 128 MiB the child sets as its resident-set limit (not
# enforced by Linux, but the memory terrio sizes its strips and write-back by, as a cgroup's).
SIZE = 12288

CHILD = """
import resource
import sys
import terrio
_, hard = resource.getrlimit(resource.RLIMIT_RSS)
resource.setrlimit(resource.RLIMIT_RSS, (min(hard, 128 << 20) if hard >= 0 else 128 << 20, hard))
terrio.convert(sys.argv[1], sys.argv[2], format=sys.argv[3], compress="DEFLATE", tile_size=512)
# The process's own peak (ru_maxrss carries the parent's over across fork and exec).
print(next(l for l in open("/proc/self/status") if l.startswith("VmHWM:")).split()[1])
"""


@pytest.fixture(scope="module")
def large(tmp_path_factory):
    path = tmp_path_factory.mktemp("convert_streams") / "big.tif"
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=SIZE,
        height=SIZE,
        count=1,
        dtype="uint16",
        nodata=0,
        tiled=True,
        blockxsize=512,
        blockysize=512,
        compress="deflate",
        sparse_ok=True,
    ) as dst:
        dst.write(
            np.full((1, 512, 512), 9, "uint16"), window=Window(SIZE - 512, SIZE - 512, 512, 512)
        )
    return path


def _convert_capped(src, dst):
    """Converts `src` to the GeoTIFF `dst` in a child limited as `CHILD` is; its peak, in KiB."""
    unset = ("TERRIO_MAX_DECLARED_BYTES", "TERRIO_MAX_BANDS")
    result = subprocess.run(
        [sys.executable, "-c", CHILD, str(src), str(dst), "GTiff"],
        capture_output=True,
        text=True,
        timeout=300,
        # Four threads, as the bound was measured: each holds its own decode and compress buffers.
        env={**{k: v for k, v in os.environ.items() if k not in unset}, "RAYON_NUM_THREADS": "4"},
    )
    assert result.returncode == 0, result.stdout + result.stderr
    return int(result.stdout.split()[-1])


@pytest.mark.skipif(sys.platform != "linux", reason="uses the Linux usable-memory policy")
def test_a_geotiff_larger_than_memory_converts_in_bounded_memory(large, tmp_path):
    dst = tmp_path / "copy.tif"
    peak_kib = _convert_capped(large, dst)
    # Measured 202-207 MiB (Python and terrio alone ~50); read whole, the pixels alone are 288 MiB.
    assert peak_kib < 250 << 10, f"peak {peak_kib} KiB for 288 MiB of pixels"
    with rio.open(dst) as d:
        assert (d.width, d.height, d.count, d.dtypes[0], d.nodata) == (SIZE, SIZE, 1, "uint16", 0)
        assert d.block_shapes[0] == (512, 512)
        corner = d.read(1, window=Window(SIZE - 600, SIZE - 600, 600, 600))
    assert not corner[:88, :].any() and not corner[:, :88].any() and (corner[88:, 88:] == 9).all()


@pytest.mark.skipif(sys.platform != "linux", reason="uses the Linux usable-memory policy")
def test_an_output_written_back_under_a_memory_limit_is_exact(tmp_path):
    """Under the limit the output is written to its device every 16 MiB (an eighth of 128 MiB),
    which 32 MiB of noise (DEFLATE does not shrink it) crosses; its strips are smaller, too. The
    copy is the one made without a limit, byte for byte."""
    pixels = np.random.default_rng(7).integers(0, 1 << 16, (1, 4096, 4096), dtype="uint16")
    src, dst = tmp_path / "noise.tif", tmp_path / "copy.tif"
    with rio.open(
        src,
        "w",
        driver="GTiff",
        width=4096,
        height=4096,
        count=1,
        dtype="uint16",
        tiled=True,
        blockxsize=512,
        blockysize=512,
    ) as f:
        f.write(pixels)
    _convert_capped(src, dst)
    assert dst.stat().st_size > 32 << 20
    with rio.open(dst) as d:
        assert np.array_equal(d.read(), pixels)
    unlimited = tmp_path / "unlimited.tif"
    terrio.convert(str(src), str(unlimited), format="GTiff", compress="DEFLATE", tile_size=512)
    assert dst.read_bytes() == unlimited.read_bytes()
    # A device has no pages of its own to write back: it is skipped, and the copy succeeds.
    _convert_capped(src, "/dev/null")


DATA = Path(__file__).resolve().parents[2] / "crates" / "terrio" / "tests" / "data"


@pytest.mark.parametrize("name", ["resampled_reads/rgb_mask.tif", "approx_min_max_mask_blocks.tif"])
def test_a_converted_geotiff_keeps_its_mask_and_its_lack_of_georeferencing(tmp_path, name):
    """As GDAL's translate: the input's mask is written (the whole read dropped it), and an input
    without a geotransform is written without one (the whole read wrote a pixel-sized one)."""
    dst = tmp_path / "copy.tif"
    terrio.convert(str(DATA / name), str(dst), format="GTiff")
    with rio.open(DATA / name) as s, rio.open(dst) as d:
        assert np.array_equal(d.read(), s.read())
        assert np.array_equal(d.read_masks(), s.read_masks())
        assert d.transform == s.transform and d.crs == s.crs


# The resident-set limit is the memory terrio sizes its strips by (as SIZE's comment says), not one
# Linux enforces: the bound is the VmHWM peak the test asserts.
ZARR_CHILD = """
import resource
import sys
import terrio
_, hard = resource.getrlimit(resource.RLIMIT_RSS)
resource.setrlimit(resource.RLIMIT_RSS, (min(hard, 128 << 20) if hard >= 0 else 128 << 20, hard))
options = {"FORMAT": "ZARR_V3", "BLOCKSIZE": "512,512", "OVERVIEW_LEVELS": "2,4"}
terrio.convert(sys.argv[1], sys.argv[2], format="Zarr", compress="ZSTD", options=options)
print(next(l for l in open("/proc/self/status") if l.startswith("VmHWM:")).split()[1])
"""


@pytest.mark.skipif(sys.platform != "linux", reason="uses the Linux usable-memory policy")
def test_a_geotiff_converts_to_a_zarr_pyramid_in_bounded_memory(large, tmp_path):
    dst = tmp_path / "copy.zarr"
    unset = ("TERRIO_MAX_DECLARED_BYTES", "TERRIO_MAX_BANDS")
    result = subprocess.run(
        [sys.executable, "-c", ZARR_CHILD, str(large), str(dst)],
        capture_output=True,
        text=True,
        timeout=300,
        env={**{k: v for k, v in os.environ.items() if k not in unset}, "RAYON_NUM_THREADS": "4"},
    )
    assert result.returncode == 0, result.stdout + result.stderr
    peak_kib = int(result.stdout.split()[-1])
    # Measured 200 MiB: the full resolution's 288 MiB of pixels, and its overviews', are never
    # held whole.
    assert peak_kib < 250 << 10, f"peak {peak_kib} KiB for 288 MiB of pixels"
    assert sorted(p.name for p in dst.iterdir() if p.name.startswith("ovr_")) == [
        "ovr_2x",
        "ovr_4x",
    ]
    with rio.open(dst) as src:
        assert (
            src.read(1, window=Window(SIZE - 512, SIZE - 512, 512, 512)).tolist()
            == [[9] * 512] * 512
        )
        assert src.read(1, window=Window(0, 0, 512, 512)).max() == 0
