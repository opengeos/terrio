# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Generate crates/terrio-crs/tests/data/geoid_model_routes.tsv: heights PROJ 9.9.1 converts through
the geoid model of another datum's CRS, both ways.

The only grids are made here, one constant for the whole world under the name of each PROJ grid the
cases need, so that a height tells which model converted it, and how the datum shifts to and from
the model's CRS moved it. The test registers the same ones.

Each line: source CRS, target CRS, the point, where PROJ places it, and whether the CRSs are
promoted to 3D.

Usage: python scripts/gen_geoid_model_routes.py (pyproj with PROJ 9.9.1)
"""

import shutil
import struct
import sys
import tempfile
from pathlib import Path

import pyproj
import pyproj.datadir
import pyproj.network
from pyproj import CRS, Transformer

OUT = (
    Path(__file__).resolve().parents[1]
    / "crates/terrio-crs/tests/data/geoid_model_routes.tsv"
)
# As in crates/terrio-crs/tests/geoid_model_routes.rs.
GRIDS = {
    "us_nga_egm08_25.tif": 10.0,
    "us_nga_egm96_15.tif": 11.0,
    "us_noaa_g2018u0.tif": 12.0,
    "ca_nrc_CGG2013an83.tif": 13.0,
    "ca_nrc_CGG2013ai08.tif": 14.0,
    "fr_ign_RAF18.tif": 15.0,
    "fr_ign_RAF20.tif": 16.0,
    "pl_gugik_geoid2021-PL-EVRF2007-NH.tif": 17.0,
    "uk_os_OSGM15_Malin.tif": 18.0,
    "cz_cuzk_CR-2005.tif": 19.0,
    "co_igac_QGeoidCOL2023.tif": 20.0,
    "us_noaa_g2012ba0.tif": 21.0,
    "us_noaa_geoid06_ak.tif": 22.0,
    "ca_nrc_CGG2013i08.tif": 23.0,
    "ca_nrc_CGG2013n83.tif": 24.0,
    "fr_ign_ggm00v2.tif": 25.0,
    "fr_ign_RAMART2016.tif": 26.0,
    "es_ign_egm08-rednap.tif": 27.0,
    # A horizontal grid, which PROJ only looks for in the cases here: they are out of its area.
    "es_cat_icgc_100800401.tif": 28.0,
    "us_noaa_g2018p0.tif": 29.0,
    "ch_swisstopo_chgeo2004_ETRS89_LN02.tif": 30.0,
    "no_kv_href2008a.tif": 31.0,
    "at_bev_GEOID_GRS80_Oesterreich.tif": 32.0,
    "si_gurs_SLO-VRP2016-Koper.tif": 33.0,
    "uk_os_OSGM15_GB.tif": 34.0,
    "at_bev_GEOID_BESSEL_Oesterreich.tif": 35.0,
    "mx_inegi_ggm10.tif": 36.0,
    "us_noaa_geoid09_conus.tif": 37.0,
}
CASES = [
    # Through a time-dependent transformation to a WGS 84 realization and back.
    ("EPSG:6319", "EPSG:6318+3855", -100, 40),
    ("EPSG:4939", "EPSG:4283+3855", 145, -35),
    ("EPSG:6318+3855", "EPSG:6318+5703", -83.133264, 39.377755),
    # By the model registered on the CRS of both, not a more accurate one on another.
    ("EPSG:4557", "EPSG:4558+5756", -60.76389, 14.71158),
    # One way only.
    ("EPSG:4939", "EPSG:4326+3855", 145, -35),
    # Through a transformation between geographic 2D CRSs, which keeps heights.
    ("EPSG:10570", "EPSG:4150+3855", 9.35704, 46.72994),
    # Between two geoid models, by both geographic CRSs.
    ("EPSG:10414+3855", "EPSG:8252+9245", -87.84383, 67.50947),
    ("EPSG:8888+3855", "EPSG:9782+5720", 4.79527, 42.38447),
    # From a CRS without a 3D version straight to the other one.
    ("EPSG:5228+3855", "EPSG:9066+9651", 14.64098, 50.25857),
    # Between two models on WGS 84, in WGS 84.
    ("EPSG:4133+3855", "EPSG:9067+5773", 21.91373, 59.10575),
    # Through equally accurate realizations of WGS 84, of which PROJ takes the last by name.
    ("EPSG:7907", "EPSG:8993+3855", 75.96001, 49.56687),
    # Through equally accurate transformations of different areas.
    ("EPSG:9990+6647", "EPSG:8244", -127.40435, 68.97652),
    ("EPSG:4979", "EPSG:4326+5703", -150, 64),
    # Through a transformation and back, which PROJ takes out.
    ("EPSG:4247+3855", "EPSG:4218+11513", -71.17284, 3.48985),
    # Through transformations that share a step, which PROJ takes out.
    ("EPSG:5681+5773", "EPSG:9784+3855", 9.46447, 49.08),
    # The model of a national realization of ETRS89, not in ETRS89's name.
    ("EPSG:8991+5731", "EPSG:7911", -9.12464, 53.32988),
    # Between national realizations of ETRS89, whose accuracy counts once.
    ("EPSG:8403", "EPSG:11199+8357", 13.48688, 49.25626),
    ("EPSG:9060+5720", "EPSG:11198", 4.74152, 50.21167),
    # Through other datums, as the heights' area is out of that of the only transformation straight
    # to the model's CRS, Catalonia's.
    ("EPSG:4230+9394", "EPSG:4979", 1.2435, 38.8213),
    ("EPSG:4230+10354", "EPSG:4979", -2.94435, 35.34906),
    # By the transformations of the area of the heights, in the order of their parts there.
    ("EPSG:4230+9392", "EPSG:4979", 2.8504, 39.5735),
    ("EPSG:4139+6641", "EPSG:4979", -66.6634, 18.241),
    ("EPSG:4322+5728", "EPSG:4979", 8.0885, 46.87),
    ("EPSG:4230+5776", "EPSG:4979", 10, 60),
    # Through WGS 84 beside ETRS89, which PROJ takes for the datum of the geoid model's CRS, but
    # through ETRS89 to the one of Slovenia's.
    ("EPSG:4230+9394", "EPSG:4937", 1.2435, 38.8213),
    ("EPSG:4237+8690", "EPSG:4937", 16.345, 46.3442),
    # Into heights, by the transformations PROJ finds from them: not through ETRF2000, which it only
    # finds the other way round.
    ("EPSG:4173+5701", "EPSG:4937", -6.2516, 53.5312),
]
# Those PROJ refuses without ballparks, one way each.
BALLPARKS = [
    # Through a longitude rotation between CRSs on one ellipsoid, which it gives an accuracy of 0 m.
    # Longitudes count from Bern in EPSG:4801.
    ("EPSG:4801+9274", "EPSG:4979", 2.5465, 47.1473),
    ("EPSG:4979", "EPSG:4801+9274", 9.9859, 47.1473),
    # By a later geoid model (Mexico's), where the first ones do not hold the point.
    ("EPSG:9475+5703", "EPSG:4979", -113.7015, 18.152),
    ("EPSG:4979", "EPSG:9475+5703", -113.7015, 18.152),
]
# To the geoid model and back to the same CRS, in 3D, by the same transformations.
RETURNS = [
    ("EPSG:4230+9392", "EPSG:4230", 2.8504, 39.5735),
    ("EPSG:4139+6641", "EPSG:4139", -66.6634, 18.241),
    ("EPSG:4322+5728", "EPSG:4322", 8.0885, 46.87),
    ("EPSG:8989+8690", "EPSG:8989", 14.8981, 46.1938),
    ("EPSG:4151+9274", "EPSG:4151", 9.9859, 47.1473),
]


def constant_grid(value):
    """Build a GeoTIFF grid of 2 by 2 nodes over the whole world.

    Args:
        value: The value of every node, in metres.

    Returns:
        bytes: The file.
    """
    pixels = struct.pack("<4f", *[value] * 4)
    scale = struct.pack("<3d", 360.0, 180.0, 0.0)
    tiepoint = struct.pack("<6d", 0.0, 0.0, 0.0, -180.0, 90.0, 0.0)
    keys = struct.pack("<16H", 1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326)
    tags = [
        (256, 3, 1, 2),
        (257, 3, 1, 2),
        (258, 3, 1, 32),
        (259, 3, 1, 1),
        (262, 3, 1, 1),
        (273, 4, 1, pixels),
        (277, 3, 1, 1),
        (278, 3, 1, 2),
        (279, 4, 1, len(pixels)),
        (339, 3, 1, 3),
        (33550, 12, 3, scale),
        (33922, 12, 6, tiepoint),
        (34735, 3, 16, keys),
    ]
    offset = 8 + 2 + 12 * len(tags) + 4
    directory, data = struct.pack("<H", len(tags)), b""
    for tag, kind, count, content in tags:
        if isinstance(content, bytes):
            directory += struct.pack("<HHII", tag, kind, count, offset + len(data))
            data += content
        else:
            directory += struct.pack("<HHII", tag, kind, count, content)
    return b"II*\0" + struct.pack("<I", 8) + directory + struct.pack("<I", 0) + data


def main():
    """Write the cases."""
    if pyproj.proj_version_str != "9.9.1":
        sys.exit(f"needs PROJ 9.9.1, not {pyproj.proj_version_str}")
    database = Path(pyproj.datadir.get_data_dir()) / "proj.db"
    with tempfile.TemporaryDirectory() as folder:
        shutil.copy(database, folder)
        for name, value in GRIDS.items():
            (Path(folder) / name).write_bytes(constant_grid(value))
        pyproj.datadir.set_data_dir(folder)
        pyproj.network.set_network_enabled(False)
        lines = []
        cases = [(False, *case) for case in CASES] + [(True, *case) for case in RETURNS]
        cases += [(False, *case) for case in BALLPARKS]
        for promoted, source, target, x, y in cases:
            one_way = (source, target, x, y) in BALLPARKS
            for a, b in ((source, target), (target, source))[: 1 if one_way else 2]:
                ends = (CRS(c).to_3d() if promoted else CRS(c) for c in (a, b))
                t = Transformer.from_crs(*ends, always_xy=True, allow_ballpark=one_way)
                placed = t.transform(x, y, 200.0, errcheck=True)
                numbers = map(repr, (x, y, 200.0, *placed))
                lines.append("\t".join([a, b, *numbers, "3D" if promoted else "2D"]))
                print(*lines[-1].split("\t"), t.get_last_used_operation().description)
    OUT.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
