"""GeoParquet files written to an object store."""

import json

import pytest
from test_xarray_zarr_blocks import _bucket

import terrio

URL = "s3://bucket/dir/out.parquet"
KEY = "/bucket/dir/out.parquet"
FEATURES = {
    "type": "FeatureCollection",
    "features": [
        {
            "type": "Feature",
            "properties": {"name": f"zone {i}", "value": i},
            "geometry": {"type": "Point", "coordinates": [i, 40.0 - i]},
        }
        for i in range(30)
    ],
}


def test_a_geoparquet_object_holds_the_bytes_of_the_local_file(tmp_path, monkeypatch):
    spool = tmp_path / "spool"
    spool.mkdir()
    monkeypatch.setenv("TERRIO_TMPDIR", str(spool))
    source = tmp_path / "zones.geojson"
    source.write_text(json.dumps(FEATURES))
    layer = terrio.Layer.from_geojson(FEATURES, name="zones")
    local = tmp_path / "local.parquet"
    terrio.write_vector(layer, str(local))
    converted = tmp_path / "converted.parquet"
    terrio.convert(str(source), str(converted))
    with _bucket() as (objects, puts, refused):
        # An object that is there is replaced, once the new one is complete.
        objects[KEY] = b"old"
        terrio.write_vector(layer, URL)
        assert objects[KEY] == local.read_bytes()
        objects.clear()
        terrio.convert(str(source), URL)
        assert objects[KEY] == converted.read_bytes()
        assert puts == [KEY, KEY]
        # A refused upload leaves the object, and no temporary file.
        objects[KEY] = b"old"
        refused.add(KEY)
        with pytest.raises(terrio.TerrioError, match="403"):
            terrio.convert(str(source), URL)
        assert objects[KEY] == b"old"
        refused.clear()
        with pytest.raises(terrio.UnsupportedError, match="replaced whole"):
            terrio.write_vector(layer, URL, append=True)
        with pytest.raises(terrio.UnsupportedError, match="only local outputs"):
            terrio.write_vector(layer, "s3://bucket/dir/out.fgb")
        assert objects[KEY] == b"old"
        # Operations that refuse to replace an output look for the object as for a file.
        with pytest.raises(terrio.InvalidArgumentError, match="already exists"):
            terrio.concat([str(source)], URL)
        assert objects[KEY] == b"old"
    assert not list(spool.iterdir())
