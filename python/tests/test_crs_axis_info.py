# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Tests for CRS.axis_info and PROJJSON axis order/count (issue #1923)."""

from __future__ import annotations

import json
import pickle

import terrio
from terrio.rio.crs import CRS, Axis


def _projjson_axes(projjson: dict) -> list[dict]:
    if projjson["type"] == "CompoundCRS":
        return [a for c in projjson["components"] for a in _projjson_axes(c)]
    return projjson["coordinate_system"]["axis"]


def test_crs_axis_info_and_projjson_for_reference_epsg_codes() -> None:
    expected = {
        25832: [("Easting", "E", "east"), ("Northing", "N", "north")],
        4326: [("Geodetic latitude", "Lat", "north"), ("Geodetic longitude", "Lon", "east")],
        31467: [("Northing", "N", "north"), ("Easting", "E", "east")],
        5482: [("Northing", "N", "north"), ("Easting", "E", "north")],
        9895: [
            ("Northing", "X", "north"),
            ("Easting", "Y", "east"),
            ("Ellipsoidal height", "h", "up"),
        ],
        32661: [("Northing", "N", "south"), ("Easting", "E", "south")],
        32761: [("Northing", "N", "north"), ("Easting", "E", "north")],
        # Dynamic CRS that has no PROJJSON still exposes axis_info.
        4322: [("Geodetic latitude", "Lat", "north"), ("Geodetic longitude", "Lon", "east")],
        4978: [
            ("Geocentric X", "X", "geocentricX"),
            ("Geocentric Y", "Y", "geocentricY"),
            ("Geocentric Z", "Z", "geocentricZ"),
        ],
        4979: [
            ("Geodetic latitude", "Lat", "north"),
            ("Geodetic longitude", "Lon", "east"),
            ("Ellipsoidal height", "h", "up"),
        ],
        5703: [("Gravity-related height", "H", "up")],
        7405: [
            ("Easting", "E", "east"),
            ("Northing", "N", "north"),
            ("Gravity-related height", "H", "up"),
        ],
    }
    for code, want in expected.items():
        crs = CRS.from_epsg(code)
        axes = crs.axis_info
        assert all(isinstance(a, Axis) for a in axes)
        assert [(a.name, a.abbrev, a.direction) for a in axes] == want, f"EPSG:{code}"

    # Verify to_projjson agrees on axis order and 3D height for the four fixed CRSs.
    for code, want_abbrs in [
        (5482, ["N", "E"]),
        (32661, ["N", "E"]),
        (32761, ["N", "E"]),
        (9895, ["N", "E", "h"]),
    ]:
        pj = json.loads(CRS.from_epsg(code).to_projjson())
        assert [a["abbreviation"] for a in _projjson_axes(pj)] == want_abbrs, f"EPSG:{code}"


def test_crs_axis_info_non_epsg_definitions_and_empty() -> None:
    assert CRS().axis_info == []

    crs84 = CRS.from_user_input("OGC:CRS84")
    assert [(a.abbrev, a.direction) for a in crs84.axis_info] == [
        ("Lon", "east"),
        ("Lat", "north"),
    ]
    crs84_urn = CRS.from_user_input("urn:ogc:def:crs:OGC:1.3:CRS84")
    assert crs84_urn.axis_info == crs84.axis_info

    proj_lonlat = CRS.from_proj4("+proj=longlat +datum=WGS84")
    assert [(a.abbrev, a.direction) for a in proj_lonlat.axis_info] == [
        ("Lon", "east"),
        ("Lat", "north"),
    ]
    proj_neu = CRS.from_proj4("+proj=longlat +datum=WGS84 +axis=neu")
    assert [(a.abbrev, a.direction) for a in proj_neu.axis_info] == [
        ("Lat", "north"),
        ("Lon", "east"),
    ]


def test_every_epsg_crs_has_axis_info_and_matches_osr_when_available() -> None:
    entries = terrio.list_crs(authority="EPSG")
    assert len(entries) > 7000

    osr = None
    try:
        from osgeo import osr as _osr

        _osr.UseExceptions()
        probe = _osr.SpatialReference()
        probe.ImportFromEPSG(4326)
        if probe.GetAxesCount() == 2:
            osr = _osr
    except Exception:
        osr = None

    # Sample dynamic and non-PROJJSON CRSs as well as checking every EPSG entry has axes.
    for e in entries:
        code = int(e["code"])
        crs = CRS.from_epsg(code)
        axes = crs.axis_info
        assert len(axes) in (1, 2, 3), f"EPSG:{code}: {axes}"
        for a in axes:
            assert a.name and a.direction and a.unit_name and a.unit_conversion_factor > 0

    if osr is not None:
        for code in (25832, 4326, 31467, 5482, 9895, 32661, 32761, 4322, 4978, 4979, 5703, 7405):
            srs = osr.SpatialReference()
            srs.ImportFromEPSG(code)
            crs = CRS.from_epsg(code)
            assert len(crs.axis_info) == srs.GetAxesCount(), f"EPSG:{code}"
            if crs.is_geographic and len(crs.axis_info) >= 2:
                assert (crs.axis_info[0].direction == "north") == bool(srs.EPSGTreatsAsLatLong())
            if crs.is_projected and len(crs.axis_info) >= 2:
                is_ne = crs.axis_info[0].name.lower().startswith("north") and crs.axis_info[
                    1
                ].name.lower().startswith("east")
                assert is_ne == bool(srs.EPSGTreatsAsNorthingEasting()), f"EPSG:{code}"


def test_axis_info_of_crs_unpickled_from_state_without_axes() -> None:
    """A CRS pickled before `axes` joined its state recomputes them."""
    for code in (4326, 32661, 7405):
        crs = CRS.from_epsg(code)
        state = crs.__getstate__()
        old = {**state, "info": {k: v for k, v in state["info"].items() if k != "axes"}}
        restored = CRS.__new__(CRS)
        restored.__setstate__(old)
        assert restored.axis_info == crs.axis_info, code
        assert restored.axis_info, code
        again = pickle.loads(pickle.dumps(restored))
        assert again.axis_info == crs.axis_info, code


def test_axis_info_does_not_cache_a_failed_recomputation() -> None:
    """An unreadable state without `axes` gives no axes now but is not cached as empty."""
    restored = CRS.__new__(CRS)
    restored.__setstate__({"info": {"wkt": "NOT A CRS"}, "input": "NOT A CRS"})
    assert restored.axis_info == []
    assert "axes" not in restored._info
    # Once the state can be read, the axes come back.
    restored._input = "EPSG:4326"
    assert [a.abbrev for a in restored.axis_info] == ["Lat", "Lon"]
    assert "axes" in restored._info
