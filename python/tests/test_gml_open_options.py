# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""GML open options SWAP_COORDINATES, INVERT_AXIS_ORDER_IF_LAT_LONG, GML_FIELDTYPES and XSD.

Northing-first EPSG:2180 parcels (issues #1510 and #1511) are read by terrio and, when the
GDAL Python bindings are installed, by GDAL's GML driver with the same options. Coordinates,
CRS, field names, field types and values are compared exactly. Known differences are asserted
explicitly: GDAL drops an attribute's leading spaces (terrio keeps them under ALWAYS_STRING and
for schema strings, and trims both ends of inferred text), and GDAL keeps the types an
application schema declares under GML_FIELDTYPES=ALWAYS_STRING.
"""

import shutil
from pathlib import Path

import pytest

import terrio

FIXTURES = Path(__file__).resolve().parents[2] / "crates/terrio/tests/data/gml_options"
EAST_NORTH = [(640000.25, 520000.5), (640020.25, 520020.5)]
NORTH_EAST = [(520000.5, 640000.25), (520020.5, 640020.25)]
# terrio's field type names for GDAL's.
TYPES = {"String": "Text", "Integer": "Integer", "Integer64": "Integer", "Real": "Float"}


@pytest.fixture
def fixtures(tmp_path):
    """Copies the fixtures to a temporary directory, where GDAL may write `.gfs` files.

    Args:
        tmp_path: Temporary directory supplied by pytest.

    Returns:
        Path: The directory holding the copies.
    """
    for path in FIXTURES.iterdir():
        shutil.copy(path, tmp_path / path.name)
    return tmp_path


def first_vertices(layer):
    """Returns the first vertex of each feature's exterior ring.

    Args:
        layer: A terrio layer of polygons.

    Returns:
        list[tuple[float, float]]: The vertices, in feature order.
    """
    return [tuple(f["geometry"]["coordinates"][0][0][:2]) for f in layer.to_geojson()["features"]]


def terrio_read(path, options):
    """Reads a GML file with terrio.

    Args:
        path: The GML file.
        options: Open options by their GDAL names.

    Returns:
        dict: Field types, rows of values, first vertices and CRS.
    """
    layer = terrio.open_vector(str(path), options=options)[0]
    rows = [f["properties"] for f in layer.to_geojson()["features"]]
    return {
        "fields": dict(layer.fields),
        "rows": rows,
        "vertices": first_vertices(layer),
        "crs": layer.crs,
    }


def gdal_read(path, options):
    """Reads a GML file with GDAL's GML driver.

    Args:
        path: The GML file.
        options: Open options by their GDAL names; GML_FIELDTYPES is a configuration option.

    Returns:
        dict: Field types, rows of values, first vertices and CRS, as for `terrio_read`.
    """
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    config = {k: v for k, v in options.items() if k == "GML_FIELDTYPES"}
    open_options = [f"{k}={v}" for k, v in options.items() if k != "GML_FIELDTYPES"]
    open_options += ["WRITE_GFS=NO", "FORCE_SRS_DETECTION=YES"]
    with gdal.config_options(config):
        ds = gdal.OpenEx(str(path), gdal.OF_VECTOR, open_options=open_options)
        layer = ds.GetLayer(0)
        definition = layer.GetLayerDefn()
        names = [definition.GetFieldDefn(i).GetName() for i in range(definition.GetFieldCount())]
        fields = {n: TYPES[definition.GetFieldDefn(i).GetTypeName()] for i, n in enumerate(names)}
        rows, vertices = [], []
        for feature in layer:
            rows.append({n: feature.GetField(n) for n in names})
            ring = feature.GetGeometryRef().GetGeometryRef(0)
            vertices.append((ring.GetX(0), ring.GetY(0)))
        srs = layer.GetSpatialRef()
        crs = f"EPSG:{srs.GetAuthorityCode(None)}" if srs is not None else None
    return {"fields": fields, "rows": rows, "vertices": vertices, "crs": crs}


@pytest.mark.parametrize(
    "name,options,expected",
    [
        ("parcels_urn.gml", {}, EAST_NORTH),
        ("parcels_urn.gml", {"SWAP_COORDINATES": "YES"}, EAST_NORTH),
        ("parcels_urn.gml", {"SWAP_COORDINATES": "NO"}, NORTH_EAST),
        ("parcels_urn.gml", {"INVERT_AXIS_ORDER_IF_LAT_LONG": "NO"}, NORTH_EAST),
        ("parcels_short.gml", {}, NORTH_EAST),
        ("parcels_short.gml", {"SWAP_COORDINATES": "YES"}, EAST_NORTH),
        ("parcels_short.gml", {"SWAP_COORDINATES": "NO"}, NORTH_EAST),
    ],
)
def test_swap_coordinates(fixtures, name, options, expected):
    """Swaps northing-first coordinates as asked.

    Args:
        fixtures: Directory of fixture copies.
        name: The GML file.
        options: Open options.
        expected: Expected first vertices.
    """
    read = terrio_read(fixtures / name, options)
    assert read["vertices"] == expected
    assert read["crs"] == "EPSG:2180"


def test_always_string_and_xsd(fixtures):
    """Keeps source text with ALWAYS_STRING, with and without an explicit schema."""
    path = fixtures / "parcels_urn.gml"
    xsd = str(fixtures / "dzialka_schema.xsd")
    default = terrio_read(path, {})
    assert default["rows"][0]["numer_obrebu"] == "0025"
    assert default["rows"][0]["powierzchnia"] == 0.15
    typed = terrio_read(path, {"XSD": xsd})
    assert typed["rows"][0]["numer_obrebu"] == 25
    for options in [
        {"GML_FIELDTYPES": "ALWAYS_STRING"},
        {"GML_FIELDTYPES": "ALWAYS_STRING", "XSD": xsd},
    ]:
        read = terrio_read(path, options)
        assert set(read["fields"].values()) == {"Text"}
        assert read["rows"][0] == {
            "gml_id": "dzialka.1",
            "numer_obrebu": "0025",
            "powierzchnia": "0.1500",
            "opis": " padded ",
        }
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.open_vector(str(path), options={"GML_FIELDTYPES": "SOMETIMES"})
    with pytest.raises(Exception, match="XSD schema"):
        terrio.open_vector(str(path), options={"XSD": str(fixtures / "absent.xsd")})


@pytest.mark.parametrize(
    "name,options",
    [
        ("parcels_urn.gml", {}),
        ("parcels_urn.gml", {"SWAP_COORDINATES": "YES"}),
        ("parcels_urn.gml", {"SWAP_COORDINATES": "NO"}),
        ("parcels_urn.gml", {"INVERT_AXIS_ORDER_IF_LAT_LONG": "NO"}),
        ("parcels_urn.gml", {"INVERT_AXIS_ORDER_IF_LAT_LONG": "NO", "SWAP_COORDINATES": "YES"}),
        ("parcels_short.gml", {}),
        ("parcels_short.gml", {"SWAP_COORDINATES": "YES"}),
        ("parcels_short.gml", {"SWAP_COORDINATES": "NO"}),
        ("parcels_urn.gml", {"GML_FIELDTYPES": "ALWAYS_STRING"}),
        ("parcels_short.gml", {"GML_FIELDTYPES": "ALWAYS_STRING", "SWAP_COORDINATES": "YES"}),
        ("parcels_urn.gml", {"XSD": "dzialka_schema.xsd"}),
        ("parcels_short.gml", {"XSD": "dzialka_schema.xsd", "SWAP_COORDINATES": "YES"}),
    ],
)
def test_gml_open_options_agree_with_gdal(fixtures, name, options):
    """Matches GDAL's GML driver with the same options; `opis` is checked apart.

    Args:
        fixtures: Directory of fixture copies.
        name: The GML file.
        options: Open options; an XSD names a fixture.
    """
    pytest.importorskip("osgeo.gdal")
    options = {k: str(fixtures / v) if k == "XSD" else v for k, v in options.items()}
    ours = terrio_read(fixtures / name, options)
    gdal = gdal_read(fixtures / name, options)
    assert ours["vertices"] == gdal["vertices"]
    assert ours["crs"] == gdal["crs"] == "EPSG:2180"
    assert ours["fields"] == gdal["fields"]
    for mine, theirs in zip(ours["rows"], gdal["rows"], strict=True):
        assert mine.keys() == theirs.keys()
        for key, value in mine.items():
            # `opis` holds surrounding spaces, which test_leading_spaces_differ_from_gdal checks.
            if key != "opis":
                assert value == theirs[key], key


@pytest.mark.parametrize(
    "options,expected",
    [
        # terrio trims both ends of inferred text; GDAL drops only the leading spaces.
        ({}, "padded"),
        # Schema strings and ALWAYS_STRING keep the source text; GDAL drops leading spaces.
        ({"GML_FIELDTYPES": "ALWAYS_STRING"}, " padded "),
        ({"XSD": "dzialka_schema.xsd"}, " padded "),
    ],
)
def test_leading_spaces_differ_from_gdal(fixtures, options, expected):
    """Documents the whitespace difference on the text field `opis` (`" padded "` in the file).

    Args:
        fixtures: Directory of fixture copies.
        options: Open options; an XSD names a fixture.
        expected: terrio's value of the first feature's `opis`.
    """
    pytest.importorskip("osgeo.gdal")
    options = {k: str(fixtures / v) if k == "XSD" else v for k, v in options.items()}
    path = fixtures / "parcels_urn.gml"
    ours = terrio_read(path, options)
    gdal = gdal_read(path, options)
    assert ours["rows"][0]["opis"] == expected
    assert gdal["rows"][0]["opis"] == "padded "
    assert ours["rows"][1]["opis"] == gdal["rows"][1]["opis"] == "x"


def test_always_string_with_a_schema_differs_from_gdal(fixtures):
    """GDAL keeps a schema's types under ALWAYS_STRING; terrio reads strings (documented).

    Args:
        fixtures: Directory of fixture copies.
    """
    pytest.importorskip("osgeo.gdal")
    path = fixtures / "parcels_urn.gml"
    options = {"GML_FIELDTYPES": "ALWAYS_STRING", "XSD": str(fixtures / "dzialka_schema.xsd")}
    gdal = gdal_read(path, options)
    ours = terrio_read(path, options)
    assert gdal["fields"]["numer_obrebu"] == "Integer" and gdal["rows"][0]["numer_obrebu"] == 25
    assert ours["fields"]["numer_obrebu"] == "Text" and ours["rows"][0]["numer_obrebu"] == "0025"
    assert ours["vertices"] == gdal["vertices"]
