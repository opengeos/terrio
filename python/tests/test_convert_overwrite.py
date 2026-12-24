"""An overwrite by `terrio.convert` of a file of one layer writes what a new file would hold."""

import pytest

import terrio


@pytest.mark.parametrize("existing", ["the same layer", "another file", "a damaged file", "none"])
def test_overwriting_geoparquet_keeps_the_column_types(tmp_path, existing):
    pa = pytest.importorskip("pyarrow")
    parquet = pytest.importorskip("pyarrow.parquet")
    points = tmp_path / "points.parquet"
    source = tmp_path / "source.parquet"
    geojson = tmp_path / "points.geojson"
    geojson.write_text(
        '{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},"properties":{"n":1}}'
    )
    terrio.convert(str(geojson), str(points))
    vector = pa.array([[0.5, 1.5]], pa.list_(pa.float32(), 2))
    table = parquet.read_table(points).append_column("v", vector)
    geo = parquet.read_metadata(points).metadata[b"geo"]
    parquet.write_table(table.replace_schema_metadata({"geo": geo}), source)

    out = tmp_path / "out.parquet"
    if existing == "the same layer":
        terrio.convert(str(source), str(out))
    elif existing == "another file":
        out.write_bytes(points.read_bytes())
    elif existing == "a damaged file":
        out.write_bytes(source.read_bytes()[:-20])
    terrio.convert(str(source), str(out), overwrite=True)
    assert parquet.read_table(out).column("v").type == vector.type
    assert parquet.read_table(out).column("v").to_pylist() == [[0.5, 1.5]]
