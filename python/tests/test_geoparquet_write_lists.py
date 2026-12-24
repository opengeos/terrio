"""List fields are written to GeoParquet as list columns, of the types GDAL 3.13.3 writes."""

import json
import shutil
import subprocess
import sys

import pytest

import terrio

pa = pytest.importorskip("pyarrow")
pq = pytest.importorskip("pyarrow.parquet")

PROPERTIES = [
    {
        "ints": [1, 2],
        "big": [5000000000],
        "reals": [0.5, 1],
        "texts": ["a", "é"],
        "flags": [True, False],
        "mixed": [1, "a"],
    },
    {"ints": [], "big": [1], "texts": []},
]
TYPES = {
    "ints": pa.int32(),
    "big": pa.int64(),
    "reals": pa.float64(),
    "texts": pa.string(),
    "flags": pa.bool_(),
}


@pytest.fixture
def source(tmp_path):
    point = {"type": "Point", "coordinates": [0, 0]}
    features = [{"type": "Feature", "properties": p, "geometry": point} for p in PROPERTIES]
    path = tmp_path / "in.geojson"
    path.write_text(json.dumps({"type": "FeatureCollection", "features": features}))
    return str(path)


def written(how, source, out):
    if how == "convert":
        terrio.convert(source, out)
    elif how == "dataset":
        terrio.open_vector(source).write(out)
    elif how == "layer":
        terrio.open_vector(source).layers[0].write(out)
    elif how == "bytes":
        with open(out, "wb") as file:
            file.write(terrio.open_vector(source).layers[0].to_bytes(out))
    return out


def converted(how, source, tmp_path):
    """`source` converted by the routes that read it whole."""
    out = str(tmp_path / "o.parquet")
    if how == "json name":
        source = shutil.copy(source, tmp_path / "in.json")
    if how == "command":
        command = [sys.executable, "-m", "terrio", "convert", str(source), out]
        subprocess.run(command, check=True)
        subprocess.run([*command, "--append"], check=True)
    else:
        terrio.convert(str(source), out)
        if how == "append":
            terrio.convert(str(source), out, append=True)
    return pq.read_table(out)


@pytest.mark.parametrize("how", ["json name", "append", "command"])
def test_a_conversion_that_reads_the_file_whole_writes_them(source, tmp_path, how):
    table = converted(how, source, tmp_path)
    for name, element in TYPES.items():
        assert table.schema.field(name).type == pa.list_(pa.field("element", element))
        values = [p.get(name) for p in PROPERTIES]
        assert table[name].to_pylist() == (values if how == "json name" else values * 2)


def test_the_result_of_a_statement_is_text(source, tmp_path):
    """It can give the name of a list field to other values."""
    out = str(tmp_path / "o.parquet")
    layer = terrio.list_layers(source)[0]
    terrio.convert(source, out, sql=f'SELECT ints AS reals, mixed AS ints FROM "{layer}"')
    assert pq.read_table(out)["reals"].to_pylist() == ["[1,2]", "[]"]


@pytest.mark.parametrize("how", ["convert", "dataset", "layer", "bytes"])
def test_the_lists_are_list_columns(source, tmp_path, how):
    table = pq.read_table(written(how, source, str(tmp_path / "o.parquet")))
    for name, element in TYPES.items():
        assert table.schema.field(name).type == pa.list_(pa.field("element", element))
        assert table[name].to_pylist() == [p.get(name) for p in PROPERTIES]
    # An array of values of several types is JSON.
    assert table["mixed"].to_pylist() == ['[1,"a"]', None]


@pytest.mark.parametrize("how", ["convert", "dataset", "layer", "bytes"])
@pytest.mark.parametrize("extension", ["geojson", "csv", "gpkg", "fgb"])
def test_other_formats_are_written(source, tmp_path, how, extension):
    out = written(how, source, str(tmp_path / f"o.{extension}"))
    assert len(terrio.open_vector(out).layers[0]) == len(PROPERTIES)
