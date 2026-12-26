# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""`crs_info` keeps its keys and values (read from the core CRS summary) and adds `projjson`."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from terrio import _terrio

# `crs_info` output before it read from the core summary; compared exactly.
BEFORE = {
    "EPSG:4326": {
        "epsg": 4326,
        "esri": None,
        "authority": ("EPSG", 4326),
        "wkt": 'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS '
        '84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST],AUTHORITY["EPSG","4326"]]',
        "proj4": None,
        "name": "WGS 84",
        "is_geographic": True,
        "axes": [
            ("Geodetic latitude", "Lat", "north", "degree", 0.017453292519943295),
            ("Geodetic longitude", "Lon", "east", "degree", 0.017453292519943295),
        ],
    },
    "EPSG:32633": {
        "epsg": 32633,
        "esri": None,
        "authority": ("EPSG", 32633),
        "wkt": 'PROJCS["WGS 84 / UTM zone 33N",GEOGCS["WGS '
        '84",DATUM["WGS_1984",SPHEROID["WGS '
        '84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",15],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],AUTHORITY["EPSG","32633"]]',
        "proj4": None,
        "name": "WGS 84 / UTM zone 33N",
        "is_geographic": False,
        "axes": [("Easting", "E", "east", "metre", 1.0), ("Northing", "N", "north", "metre", 1.0)],
    },
    "ESRI:54009": {
        "epsg": None,
        "esri": 54009,
        "authority": ("ESRI", 54009),
        "wkt": 'PROJCS["World_Mollweide",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS '
        '84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0],UNIT["Degree",0.0174532925199433]],PROJECTION["Mollweide"],PARAMETER["central_meridian",0],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],AUTHORITY["ESRI","54009"]]',
        "proj4": None,
        "name": "World_Mollweide",
        "is_geographic": False,
        "axes": [("Easting", "E", "east", "metre", 1.0), ("Northing", "N", "north", "metre", 1.0)],
    },
    "+proj=utm +zone=33 +datum=WGS84 +units=m +no_defs": {
        "epsg": None,
        "esri": None,
        "authority": None,
        "wkt": 'PROJCS["unknown",GEOGCS["WGS '
        '84",DATUM["WGS_1984",SPHEROID["WGS '
        '84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",15],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH]]',
        "proj4": "+proj=utm +zone=33 +datum=WGS84 +units=m +no_defs",
        "name": "unknown",
        "is_geographic": False,
        "axes": [("Easting", "E", "east", "metre", 1.0), ("Northing", "N", "north", "metre", 1.0)],
    },
    'PROJCS["x",GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["Degree",0.017453292519943295]],PROJECTION["Mercator_1SP"],PARAMETER["central_meridian",0],PARAMETER["scale_factor",1],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["Meter",1],EXTENSION["PROJ4","+proj=merc +a=6378137 +b=6378137 +lat_ts=0 +lon_0=0 +x_0=0 +y_0=0 +k=1 +units=m +nadgrids=@null +wktext +no_defs"]]': {  # noqa: E501
        "epsg": 3857,
        "esri": None,
        "authority": ("EPSG", 3857),
        "wkt": 'PROJCS["x",GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["Degree",0.017453292519943295]],PROJECTION["Mercator_1SP"],PARAMETER["central_meridian",0],PARAMETER["scale_factor",1],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["Meter",1],EXTENSION["PROJ4","+proj=merc '  # noqa: E501
        "+a=6378137 "
        "+b=6378137 "
        "+lat_ts=0 "
        "+lon_0=0 "
        "+x_0=0 "
        "+y_0=0 "
        "+k=1 "
        "+units=m "
        "+nadgrids=@null "
        "+wktext "
        '+no_defs"]]',
        "proj4": "+proj=merc "
        "+a=6378137 "
        "+b=6378137 "
        "+lat_ts=0 "
        "+lon_0=0 "
        "+x_0=0 "
        "+y_0=0 "
        "+k=1 "
        "+units=m "
        "+nadgrids=@null "
        "+wktext "
        "+no_defs",
        "name": "WGS 84 / Pseudo-Mercator",
        "is_geographic": False,
        "axes": [("Easting", "E", "east", "metre", 1.0), ("Northing", "N", "north", "metre", 1.0)],
    },
}


@pytest.mark.parametrize("crs", list(BEFORE))
def test_crs_info_keeps_existing_keys_and_values(crs: str) -> None:
    info = _terrio.crs_info(crs)
    for key, value in BEFORE[crs].items():
        assert info[key] == value, key
    assert "projjson" in info


def test_crs_info_projjson_for_known_crs() -> None:
    assert json.loads(_terrio.crs_info("EPSG:4326")["projjson"])["type"] == "GeographicCRS"


def test_crs_info_reads_input_up_to_a_trailing_nul() -> None:
    assert _terrio.crs_info("EPSG:4326\0")["name"] == "WGS 84"


def test_crs_info_name_and_wkt_end_at_a_nul_in_the_crs_name() -> None:
    data = Path(__file__).parents[2] / "crates/terrio-crs/tests/data/wkt1_proj_reads.json"
    projjson = json.loads(data.read_text())["mollweide_projjson"]["projjson"]
    assert "Moll\\u0000weide" in projjson
    info = _terrio.crs_info(projjson)
    assert info["name"] == "Moll"
    assert "\0" not in info["wkt"]
    assert info["wkt"].startswith('PROJCRS["Moll",')


def test_crs_helpers_are_exported_at_top_level() -> None:
    import terrio

    expected = [
        "crs_info",
        "crs_equals",
        "crs_to_proj4",
        "crs_to_proj4_gdal",
        "crs_to_projjson",
        "crs_to_wkt1_strict",
    ]
    for name in expected:
        assert name in terrio.__all__
        assert getattr(terrio, name) is getattr(_terrio, name)

    assert terrio.crs_info("EPSG:4326")["epsg"] == 4326
    assert terrio.crs_equals("EPSG:4326", "OGC:CRS84", ignore_axis_order=True) is True
    assert terrio.crs_equals("EPSG:4326", "OGC:CRS84") is False
    assert terrio.crs_to_proj4("EPSG:32632") is not None
    assert terrio.crs_to_proj4_gdal("EPSG:32632") is not None
    assert json.loads(terrio.crs_to_projjson("EPSG:4326"))["type"] == "GeographicCRS"
    assert terrio.crs_to_wkt1_strict("EPSG:4326") is not None
