"""Vector writers take layer creation options as `terrio convert --lco` takes them."""

import json
import subprocess
import sys

import pytest

import terrio

# CSV stores no CRS, which the writers report; the tests are about the options.
pytestmark = pytest.mark.filterwarnings("ignore:CSV does not store")

POINTS = {
    "type": "FeatureCollection",
    "features": [
        {
            "type": "Feature",
            "properties": {"name": "a", "value": 1},
            "geometry": {"type": "Point", "coordinates": [1.5, 2.5]},
        },
        {
            "type": "Feature",
            "properties": {"name": "b", "value": 2},
            "geometry": {"type": "Point", "coordinates": [3.0, 4.0]},
        },
    ],
}
CSV_OPTIONS = {"GEOMETRY": "AS_XY", "SEPARATOR": "SEMICOLON"}


@pytest.fixture
def source(tmp_path):
    """Write the points as a GeoJSON file.

    Args:
        tmp_path: Temporary dataset directory.

    Returns:
        pathlib.Path: The GeoJSON file.
    """
    path = tmp_path / "points.geojson"
    path.write_text(json.dumps(POINTS))
    return path


def cli_csv(source, target):
    """Convert to CSV with the CLI and the CSV layer creation options.

    Args:
        source: Input dataset path.
        target: Output CSV path.

    Returns:
        bytes: The CSV the CLI wrote.
    """
    lco = [arg for k, v in CSV_OPTIONS.items() for arg in ("--lco", f"{k}={v}")]
    subprocess.run(
        [sys.executable, "-m", "terrio", "convert", str(source), str(target), *lco],
        check=True,
        capture_output=True,
        timeout=60,
    )
    return target.read_bytes()


def test_csv_separator_and_xy_geometry_match_the_cli(source, tmp_path):
    """Every Python vector writer writes the CSV the CLI writes with the same --lco options.

    Args:
        source: The GeoJSON points.
        tmp_path: Temporary dataset directory.
    """
    expected = cli_csv(source, tmp_path / "cli.csv")
    header = expected.decode().splitlines()[0]
    assert header.split(";")[:2] == ["X", "Y"], header
    assert "WKT" not in header

    layer = terrio.open_vector(str(source))[0]
    layer.write(str(tmp_path / "layer.csv"), options=CSV_OPTIONS)
    assert (tmp_path / "layer.csv").read_bytes() == expected
    assert layer.to_bytes("layer.csv", options=CSV_OPTIONS) == expected

    terrio.open_vector(str(source)).write(str(tmp_path / "dataset.csv"), options=CSV_OPTIONS)
    assert (tmp_path / "dataset.csv").read_bytes() == expected

    terrio.write_vector(layer, str(tmp_path / "write_vector.csv"), options=CSV_OPTIONS)
    assert (tmp_path / "write_vector.csv").read_bytes() == expected

    terrio.convert(str(source), str(tmp_path / "convert.csv"), options=CSV_OPTIONS)
    assert (tmp_path / "convert.csv").read_bytes() == expected
    terrio.convert(str(source), str(tmp_path / "pairs.csv"), options=list(CSV_OPTIONS.items()))
    assert (tmp_path / "pairs.csv").read_bytes() == expected

    back = terrio.open_vector(str(tmp_path / "layer.csv"), options={"SEPARATOR": "SEMICOLON"})[0]
    assert [f["geometry"]["coordinates"] for f in back.to_geojson()["features"]] == [
        [1.5, 2.5],
        [3.0, 4.0],
    ]


def test_csv_without_geometry(source):
    """GEOMETRY=NONE leaves the geometry out of a CSV.

    Args:
        source: The GeoJSON points.
    """
    layer = terrio.open_vector(str(source))[0]
    text = layer.to_bytes("points.csv", options={"GEOMETRY": "NONE"}).decode()
    assert text.splitlines()[0] == "name,value"


def test_geojson_options(source):
    """GeoJSON's ID_FIELD writes the feature ids from a field, as --lco does.

    Args:
        source: The GeoJSON points.
    """
    layer = terrio.open_vector(str(source))[0]
    out = json.loads(layer.to_bytes("points.geojson", options={"ID_FIELD": "name"}))
    assert [f["id"] for f in out["features"]] == ["a", "b"]


def test_unknown_and_duplicate_options_are_refused(source, tmp_path):
    """A name the output's format does not take, or a repeated name, raises an error.

    Args:
        source: The GeoJSON points.
        tmp_path: Temporary dataset directory.
    """
    layer = terrio.open_vector(str(source))[0]
    with pytest.raises(terrio.InvalidArgumentError, match="NO_SUCH_OPTION"):
        layer.to_bytes("points.csv", options={"NO_SUCH_OPTION": "1"})
    # CSV's open options are not layer creation options: a write would ignore them.
    with pytest.raises(terrio.InvalidArgumentError, match="AUTODETECT_TYPE"):
        layer.to_bytes("points.csv", options={"AUTODETECT_TYPE": "YES"})
    with pytest.raises(terrio.InvalidArgumentError, match="duplicate layer creation option"):
        layer.to_bytes("points.csv", options={"GEOMETRY": "AS_XY", "geometry": "AS_WKT"})
    with pytest.raises(terrio.InvalidArgumentError, match="NO_SUCH_OPTION"):
        terrio.convert(str(source), str(tmp_path / "bad.csv"), options={"NO_SUCH_OPTION": "1"})
    with pytest.raises(terrio.InvalidArgumentError, match="NO_SUCH_OPTION"):
        terrio.write_vector(layer, str(tmp_path / "bad.csv"), options={"NO_SUCH_OPTION": "1"})
    with pytest.raises(terrio.InvalidArgumentError, match="duplicate layer creation option"):
        terrio.convert(
            str(source),
            str(tmp_path / "repeated.csv"),
            options=[("GEOMETRY", "AS_XY"), ("geometry", "AS_WKT")],
        )
    assert not (tmp_path / "repeated.csv").exists()


def test_convert_refuses_options_before_reading_the_input(tmp_path):
    """An output only vector data is written to checks its options before the input is read.

    Args:
        tmp_path: Temporary dataset directory.
    """
    missing = tmp_path / "missing.geojson"
    with pytest.raises(terrio.InvalidArgumentError, match="NO_SUCH_OPTION"):
        terrio.convert(str(missing), str(tmp_path / "out.csv"), options={"NO_SUCH_OPTION": "1"})


def test_unknown_output_format_is_reported_before_layer_options(tmp_path):
    """A raster input to an output of no known format reports the format, not its options.

    Args:
        tmp_path: Temporary dataset directory.
    """
    import numpy as np

    dem = tmp_path / "dem.tif"
    terrio.Raster.from_array(np.zeros((4, 4), "uint8"), (0, 1, 0, 4, 0, -1)).write(str(dem))
    with pytest.raises(terrio.InvalidArgumentError, match="cannot tell the output format"):
        terrio.convert(str(dem), str(tmp_path / "out.nosuchformat"), options={"COMPRESS": "LZW"})
