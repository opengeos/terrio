"""How many times the computation of a remote `open_stac` cube waits for the server.

Its round trips are the longest chain of requests each sent after an earlier one's answer: from a
cloud store, a computation takes about that many times the store's latency, plus its bytes over
its bandwidth. dask computes the chunks one after another here, so each chunk that was not fetched
ahead adds its own to the chain. The server answers each request after `LATENCY`, well above the
time the work between two requests takes.

The counts move by a few between runs, as the fetches run on many threads. So each case has a
limit, between those counts and what it takes with nothing fetched ahead (12 from an overview, 21
for merged days, else 30), and not a row in an exact table.
"""

import sys

import numpy as np
import pytest
from test_remote_reads import Server

import terrio
import terrio.rio as rio

xarray = pytest.importorskip("xarray")
dask = pytest.importorskip("dask")

import terrio.xarray as txr  # noqa: E402

LATENCY = 0.2
DATES, SIDE, CHUNK = 6, 512, 256
X0, Y0 = 500_000.0, 5_000_000.0


def _inputs(d):
    """`DATES` COGs of 2 x 2 tiles of noise with an overview, a corner of every other one empty."""
    rng = np.random.default_rng(1)
    for k in range(DATES):
        data = rng.integers(1, 10_000, (SIDE, SIDE), "uint16")
        data[:20, : 20 * (k % 2)] = 0
        with rio.open(
            d / f"plain{k}.tif", "w", driver="GTiff", width=SIDE, height=SIDE, count=1, nodata=0,
            dtype="uint16", crs="EPSG:32631", transform=rio.transform.from_origin(X0, Y0, 10, 10),
        ) as dst:  # fmt: skip
            dst.write(data[None])
        plain, cog = str(d / f"plain{k}.tif"), str(d / f"{k}.tif")
        terrio.convert(plain, cog, format="COG", compress="DEFLATE", tile_size=CHUNK)


def _items(url, merged):
    for k in range(DATES):
        # Two images a day when merged, first the one with an empty corner.
        day, hour = (k // 2, 1 - k % 2) if merged else (k, 0)
        when = f"2024-06-{day + 1:02}T0{hour}:00:00Z"
        yield {
            "type": "Feature", "stac_version": "1.0.0", "id": str(k), "bbox": None,
            "geometry": None, "properties": {"datetime": when, "proj:code": "EPSG:32631"},
            "assets": {"red": {
                "href": f"{url}/{k}.tif", "type": "image/tiff", "proj:shape": [SIDE, SIDE],
                "proj:transform": [10, 0, X0, 0, -10, Y0],
            }},
        }  # fmt: skip


def _next_zone():
    """A grid of the next UTM zone, over the images."""
    n = SIDE
    centres = {"y": 5_016_770 - 10 * np.arange(n) - 5.0, "x": 28_400 + 10 * np.arange(n) + 5.0}
    grid = xarray.DataArray(np.zeros((n, n), "uint8"), centres, ("y", "x"))
    return grid.terrio.write_crs("EPSG:32632")


def _cube(url, merge_days=False, **options):
    options |= {"merge_days": merge_days, "chunks": {"time": 1, "y": CHUNK, "x": CHUNK}}
    return txr.open_stac(list(_items(url, merge_days)), ["red"], masked=True, **options).red


def _zones():
    side = SIDE * 10 / 4
    for k in range(16):
        x, y = X0 + k % 4 * side, Y0 - k // 4 * side
        ring = [(x, y), (x + side, y), (x + side, y - side), (x, y - side), (x, y)]
        yield {"type": "Polygon", "coordinates": [ring]}


# case: (what is computed, the most round trips it may take)
CASES = {
    "mean": (lambda url: _cube(url).mean("time"), 15),
    "zonal_stats": (
        lambda url: _cube(url).terrio.zonal_stats(
            list(_zones()), stats=["mean"], geometry_format="wkb"
        ),
        15,
    ),
    "from an overview": (lambda url: _cube(url, resolution=20).mean("time"), 6),
    "next zone": (lambda url: _cube(url, like=_next_zone()).mean("time"), 15),
    "merged days": (lambda url: _cube(url, merge_days=True).mean("time"), 15),
}


def _round_trips(times):
    """The longest chain of requests each sent after an earlier one's answer."""
    depth = []
    times = sorted(times)
    for k, (came, _) in enumerate(times):
        depth.append(1 + max((depth[j] for j in range(k) if times[j][1] <= came), default=0))
    return max(depth, default=0)


@pytest.fixture(scope="module")
def images(tmp_path_factory):
    d = tmp_path_factory.mktemp("cube")
    _inputs(d)
    return d


@pytest.mark.skipif(
    sys.platform != "linux", reason="other systems schedule the threads less evenly"
)
@pytest.mark.parametrize("case", CASES)
def test_a_remote_cube_waits_for_the_server_a_few_times_only(images, case):
    compute, most = CASES[case]
    server = Server(images, latency=LATENCY)
    try:
        terrio.clear_http_cache()
        with dask.config.set(scheduler="sync"):
            assert np.isfinite(compute(server.url).values).any()
        trips = _round_trips(server.times)
    finally:
        server.close()
        terrio.clear_http_cache()
    print(f"{case}: {trips} round trips, {len(server.log)} requests")
    assert 1 <= trips <= most


def test_round_trips_are_the_longest_chain_of_requests():
    # Two requests at once, one after their answers, and one that overlaps it.
    assert _round_trips([(0, 1), (0, 1.1), (1.2, 2.2), (1.05, 3)]) == 2
    assert _round_trips([(2, 3), (0, 1), (1, 2)]) == 3
    assert _round_trips([]) == 0
