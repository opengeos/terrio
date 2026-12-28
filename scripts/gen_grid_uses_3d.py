# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Generate crates/terrio-crs/tests/data/grid_uses_3d.tsv: the grids of the operation PROJ 9.9.1
uses for a point with its height, every grid being present.

With its network on, PROJ takes every grid of its CDN for present and reads the parts it needs, so
the operation is the one ``proj_trans`` picks with all of them (``get_last_used_operation()`` after
``transform``), and its grids those of its pipeline, in its order.

Cases, each a source CRS, a target CRS, a point at 100 m, where PROJ places it, and the grids:

- pairs through geoid models on one side or both, with the datum shifts chained to them: NAVD88
  height (whose geoid models are on several realizations of NAD83) at points of the United States,
  LN02, ODN, NGF-IGN69, DHHN2016, EGM96 and EGM2008 heights;
- every EPSG compound CRS that is not deprecated and has an area of use, from WGS 84 (3D)
  (EPSG:4979) at the centre of its area.

Points PROJ places by a ballpark transformation (outside every geoid model, or between vertical
CRSs without one) are left out: none of its grids converts their height.

Usage: PROJ_NETWORK=ON python scripts/gen_grid_uses_3d.py (pyproj with PROJ 9.9.1; downloads about
50 MB from https://cdn.proj.org, 10 minutes)
"""

import re
import sys
import warnings
from pathlib import Path

import pyproj
import pyproj.network
from pyproj import Transformer
from pyproj.database import query_crs_info
from pyproj.enums import PJType
from pyproj.exceptions import ProjError

OUT = (
    Path(__file__).resolve().parents[1]
    / "crates/terrio-crs/tests/data/grid_uses_3d.tsv"
)
HEIGHT = 100.0

UNITED_STATES = [(-100, 40), (-150, 62), (-80.5, 27), (-120.5, 46)]
NAVD88 = [
    ("EPSG:6319", "EPSG:4269+5703"),
    ("EPSG:4979", "EPSG:4269+5703"),
    ("EPSG:6319", "EPSG:6318+5703"),
    ("EPSG:4269+5703", "EPSG:6319"),
    ("EPSG:4269+5703", "EPSG:4979"),
    ("EPSG:4269+5703", "EPSG:4326+3855"),
    ("EPSG:4326+3855", "EPSG:4269+5703"),
    ("EPSG:4267+5703", "EPSG:4979"),
    ("EPSG:4979", "EPSG:4267+5703"),
    ("EPSG:4269+5703", "EPSG:4326+5773"),
]
OTHERS = [
    ("EPSG:4979", "EPSG:4326+5773", 10, 50),
    ("EPSG:4326+5773", "EPSG:4979", 10, 50),
    ("EPSG:4979", "EPSG:4326+3855", 10, 50),
    ("EPSG:4326+5773", "EPSG:4326+3855", 10, 50),
    ("EPSG:4937", "EPSG:25832+7837", 10, 50),
    ("EPSG:25832+7837", "EPSG:4326+5773", 500000, 5550000),
    ("EPSG:2056+5728", "EPSG:4979", 2600000, 1200000),
    ("EPSG:4979", "EPSG:2056+5728", 7.44, 46.95),
    ("EPSG:4937", "EPSG:2056+5728", 7.44, 46.95),
    ("EPSG:21781+5728", "EPSG:4979", 600000, 200000),
    ("EPSG:4979", "EPSG:7405", -2, 54),
    ("EPSG:7405", "EPSG:4979", 400000, 456000),
    ("EPSG:4937", "EPSG:7405", -2, 54),
    ("EPSG:7405", "EPSG:4326+5773", 400000, 456000),
    ("EPSG:7405", "EPSG:4326+3855", 400000, 456000),
    ("EPSG:4979", "EPSG:5698", 3, 47),
    ("EPSG:4979", "EPSG:7400", 3, 47),
]


def cases():
    """List the source, target and point of every case.

    Returns:
        list: Tuples of source CRS, target CRS, x and y.
    """
    found = [(*pair, *point) for point in UNITED_STATES for pair in NAVD88] + OTHERS
    for info in query_crs_info("EPSG", PJType.COMPOUND_CRS):
        if info.area_of_use is None:
            continue
        west, south, east, north = info.area_of_use.bounds
        if west > east:
            east += 360
        x = (west + east) / 2
        x = x - 360 if x > 180 else x
        point = (round(x, 2), round((south + north) / 2, 2))
        found.append(("EPSG:4979", f"EPSG:{info.code}", *point))
    return found


def grids(pipeline):
    """Name the grids of a PROJ pipeline.

    Args:
        pipeline: The definition of an operation.

    Returns:
        list: Each grid once, in the pipeline's order.
    """
    names = [
        g for m in re.findall(r"grids=(\S+)", pipeline or "") for g in m.split(",")
    ]
    return list(dict.fromkeys(names))


def main():
    """Write the cases."""
    warnings.filterwarnings("ignore")
    if pyproj.proj_version_str != "9.9.1":
        sys.exit(f"needs PROJ 9.9.1, not {pyproj.proj_version_str}")
    pyproj.network.set_network_enabled(True)
    lines, ballpark, failed = [], 0, []
    for source, target, x, y in cases():
        t = Transformer.from_crs(source, target, always_xy=True)
        try:
            placed = t.transform(x, y, HEIGHT, errcheck=True)
            used = t.get_last_used_operation()
        except ProjError:
            failed.append((source, target))
            continue
        if "ballpark" in used.description.lower():
            ballpark += 1
            continue
        names = ",".join(grids(used.definition)) or "-"
        lines.append("\t".join([source, target, *map(repr, (x, y, *placed)), names]))
    OUT.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
    print(f"{len(lines)} cases -> {OUT.name}; {ballpark} by a ballpark left out")
    print(f"not placed: {failed}")


if __name__ == "__main__":
    main()
