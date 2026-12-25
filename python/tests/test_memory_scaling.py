"""The peak memory of Python operations at two input sizes, against `data/memory_scaling.txt`.

Each operation runs in a child process, with one thread and a 4 MiB block cache, on inputs of
`SMALL` and `LARGE` pixels on a side (16 times the pixels). The peak is the most resident memory of
the child during the operation, above what it held before: Python's own tracing does not see
terrio's allocations. An operation that holds its input grows with it; one that works piece by
piece would hold about as much at both sizes. A peak that moves by more than 10% (and 2 MiB) from
the table fails the test; a pull request that changes one writes the table again:

    TERRIO_UPDATE_MEMORY_SCALING=1 pytest python/tests/test_memory_scaling.py
"""

import os
import subprocess
import sys
from pathlib import Path

import numpy as np
import pytest

import terrio
import terrio.rio as rio

# A child can reset its peak (`/proc/self/clear_refs`) and call glibc's `prctl` and `malloc_trim`,
# as `CHILD` does; tried in a child, as the reset would change this process's own peak.
PROBE = """
import ctypes
open("/proc/self/clear_refs", "w").write("5")
libc = ctypes.CDLL("libc.so.6")
libc.prctl, libc.malloc_trim
"""


def _measurable():
    return (
        sys.platform == "linux"
        and subprocess.run([sys.executable, "-c", PROBE], capture_output=True).returncode == 0
    )


pytestmark = pytest.mark.skipif(
    not _measurable(), reason="needs Linux with glibc and a writable clear_refs"
)

SMALL, LARGE = 1024, 4096
TABLE = Path(__file__).parent / "data" / "memory_scaling.txt"

# name: (setup, operation), run with `d` the input directory and `o` a new output path.
# Not `convert` to Zarr: its chunks are written on other threads, and its peak depends on how
# far they run ahead (38 to 47 MiB at the large size).
CASES = {
    "convert_cog": (
        "",
        "terrio.convert(f'{d}/dem.tif', o + '.tif', format='COG', compress='DEFLATE')",
    ),
    "warp": ("", "terrio.warp(f'{d}/dem.tif', o + '.tif', t_srs='EPSG:4326')"),
    "mosaic": ("", "terrio.mosaic([f'{d}/left.tif', f'{d}/right.tif'], o + '.tif')"),
    "polygonize": ("", "terrio.polygonize(f'{d}/classes.tif', o + '.fgb')"),
    "open_geojson": ("", "terrio.open_vector(f'{d}/squares.geojson')"),
    # The array is loaded from the measured input before the warm run, which writes it too.
    "xarray_to_zarr": (
        "import xarray, terrio.xarray\n"
        "a = xarray.open_dataarray(f'{d}/dem.tif', engine='terrio').load()",
        "a.terrio.to_raster(o + '.zarr', format='ZARR_V3')",
    ),
    # The cells of the benchmark matrix.
    "mosaic_cog_resampled": (
        "",
        "terrio.mosaic([f'{d}/left.tif', f'{d}/right.tif'], o + '.tif', tr=(45.0, 45.0),"
        " resampling='bilinear', format='COG', compress='DEFLATE')",
    ),
    # Reads no pixels: a guard that the VRT stays a few headers.
    "mosaic_vrt": ("", "terrio.mosaic([f'{d}/left.tif', f'{d}/right.tif'], o + '.vrt')"),
    "open_fgb": ("", "terrio.open_vector(f'{d}/squares.fgb')"),
    "reproject_numpy": (
        "import xarray, terrio.xarray\n"
        "a = xarray.open_dataarray(f'{d}/dem.tif', engine='terrio').load()",
        "a.terrio.reproject('EPSG:4326')",
    ),
    "write_gpkg": (
        "v = terrio.open_vector(f'{d}/squares.geojson')",
        "terrio.write_vector(v, o + '.gpkg')",
    ),
}

CHILD = """
import ctypes, sys
# No transparent huge pages (PR_SET_THP_DISABLE): pages of 4 KiB, whatever the machine's setting.
ctypes.CDLL("libc.so.6").prctl(41, 1, 0, 0, 0)
import terrio
d, o, w = sys.argv[1], sys.argv[2], sys.argv[3]
{setup}
# A first run on the small input loads the EPSG table and the codecs.
# Run inside thread_limit(1) so tiled GeoTIFF/COG writes compress on the calling thread instead of
# racing with a rayon worker thread (RAYON_NUM_THREADS=1 alone still allows async pool dispatch).
def run(d, o):
    with terrio.thread_limit(1):
        {op}
run(w, o + "_warm")
import gc
gc.collect()
# Gives the warm run's freed memory back, so that the counted run's own pages show in its peak.
ctypes.CDLL("libc.so.6").malloc_trim(0)
def status(key):
    return int(next(l for l in open("/proc/self/status") if l.startswith(key)).split()[1])
# Resets the peak resident set (VmHWM) to the current one.
open("/proc/self/clear_refs", "w").write("5")
base = status("VmRSS:")
run(d, o)
print(status("VmHWM:") - base)
"""


def _write(path, data, **profile):
    profile = dict(
        driver="GTiff",
        count=1,
        tiled=True,
        blockxsize=256,
        blockysize=256,
        compress="deflate",
        **profile,
    )
    with rio.open(
        path, "w", width=data.shape[1], height=data.shape[0], dtype=data.dtype, **profile
    ) as dst:
        dst.write(data[None])


def _inputs(d, side):
    """A Float32 terrain with noise (also cut in two halves), a Byte raster of 4 classes in
    patches of 8 pixels and squares of 16 pixels (GeoJSON and FlatGeobuf), at 30 m in UTM zone
    31N."""
    d.mkdir()
    transform = rio.transform.from_origin(400_000.0, 5_100_000.0, 30.0, 30.0)
    geo = dict(crs="EPSG:32631", transform=transform)
    r, c = np.mgrid[0:side, 0:side]
    noise = ((r * side + c) * 2_654_435_761 >> 7) % 1000
    dem = (500 + 200 * np.sin(c / 97) * np.cos(r / 131) + noise / 20).astype("float32")
    _write(d / "dem.tif", dem, **geo)
    half = side // 2
    _write(d / "left.tif", dem[:, :half], **geo)
    right = rio.transform.from_origin(400_000.0 + half * 30.0, 5_100_000.0, 30.0, 30.0)
    _write(d / "right.tif", dem[:, half:], crs="EPSG:32631", transform=right)
    patch = ((c // 8) * 7919 + r // 8) * 2_654_435_761 >> 7
    _write(d / "classes.tif", np.array([1, 3, 5, 7], "uint8")[patch % 1000 % 4], **geo)
    n, size = side // 16, 16 * 30.0
    features = []
    for k in range(n * n):
        x, y = 400_000.0 + k % n * size, 5_100_000.0 - (k // n + 1) * size
        ring = [[x, y], [x + size, y], [x + size, y + size], [x, y + size], [x, y]]
        features.append(
            f'{{"type":"Feature","properties":{{}},"geometry":{{"type":"Polygon","coordinates":[{ring}]}}}}'
        )
    crs = '"crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::32631"}}'
    (d / "squares.geojson").write_text(
        '{"type":"FeatureCollection",' + crs + ',"features":[' + ",".join(features) + "]}"
    )
    terrio.write_vector(terrio.open_vector(str(d / "squares.geojson")), str(d / "squares.fgb"))


def _peak(name, d, o, warm):
    setup, op = CASES[name]
    env = {**os.environ, "RAYON_NUM_THREADS": "1", "TERRIO_CACHEMAX": str(4 << 20)}
    result = subprocess.run(
        [sys.executable, "-c", CHILD.format(setup=setup, op=op), str(d), str(o), str(warm)],
        capture_output=True,
        text=True,
        timeout=600,
        env=env,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    return int(result.stdout.split()[-1]) / 1024


def _parse(text):
    rows = [line.split() for line in text.splitlines() if line.strip() and not line.startswith("#")]
    return {row[0]: (float(row[1]), float(row[2])) for row in rows}


def test_operations_take_the_peak_memory_of_the_table(tmp_path):
    pytest.importorskip("xarray")
    small, large = tmp_path / "small", tmp_path / "large"
    _inputs(small, SMALL)
    _inputs(large, LARGE)
    got = {
        name: (
            _peak(name, small, tmp_path / f"{name}_small", small),
            _peak(name, large, tmp_path / f"{name}_large", small),
        )
        for name in CASES
    }
    table = "# case peak_small_MiB peak_large_MiB: written by tests/test_memory_scaling.py\n"
    table += "".join(f"{name} {lo:.1f} {hi:.1f}\n" for name, (lo, hi) in got.items())
    if os.environ.get("TERRIO_UPDATE_MEMORY_SCALING") == "1":
        TABLE.write_text(table)
        return
    want = _parse(TABLE.read_text())
    assert list(want) == list(got), f"the cases of the table:\n{table}"

    def moved(a, b):
        return abs(a - b) > max(0.10 * b, 2.0)

    changed = [
        f"{name}: {g[0]:.1f} {g[1]:.1f} MiB, the table has {w[0]} {w[1]}"
        for (name, g), w in zip(got.items(), want.values(), strict=True)
        if moved(g[0], w[0]) or moved(g[1], w[1])
    ]
    assert not changed, (
        "peaks moved, write the table again if expected:\n" + "\n".join(changed) + "\n\n" + table
    )
