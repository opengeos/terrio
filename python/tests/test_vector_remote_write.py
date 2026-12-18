"""GeoParquet files written to an object store."""

import http.server
import json
import threading
from contextlib import contextmanager

import pytest
from test_xarray_zarr_blocks import _bucket

import terrio
import terrio.rio
from terrio.rio.env import getenv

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


@contextmanager
def _write_only_store(requests=None):
    """A store that counts what is put and answers reads of objects 403 (its listing is empty)."""
    puts = []

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def reply(self, status):
            self.send_response(status)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def handle_one_request(self):
            super().handle_one_request()
            if requests is not None and self.raw_requestline:
                requests.append(self.requestline)

        def do_PUT(self):
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            puts.append(self.path)
            self.reply(200)

        def do_GET(self):
            if self.path.startswith("/bucket/dir/seen."):
                # An object that is there: its first byte, as a one-byte range asks.
                self.send_response(206)
                self.send_header("Content-Range", "bytes 0-0/1")
                self.send_header("Content-Length", "1")
                self.end_headers()
                return self.wfile.write(b"x") if self.command == "GET" else None
            if "list-type=2" in self.path:
                body = b"<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>"
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                return self.wfile.write(body) if self.command == "GET" else None
            self.reply(403)

        do_HEAD = do_GET

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with terrio.rio.Env(
            AWS_S3_ENDPOINT=f"127.0.0.1:{server.server_port}",
            AWS_HTTPS="NO",
            AWS_VIRTUAL_HOSTING="FALSE",
            AWS_ACCESS_KEY_ID="key",
            AWS_SECRET_ACCESS_KEY="secret",
            AWS_REGION="us-east-1",
        ):
            yield puts
    finally:
        server.shutdown()


def test_an_object_that_cannot_be_read_is_not_replaced_by_concat(tmp_path):
    source = tmp_path / "zones.geojson"
    source.write_text(json.dumps(FEATURES))
    with _write_only_store() as puts:
        with pytest.raises(terrio.TerrioError, match="cannot tell whether the file exists"):
            terrio.concat([str(source)], URL)
        assert puts == []


def test_the_refusal_to_replace_an_object_does_not_name_its_credentials(tmp_path):
    source = tmp_path / "zones.geojson"
    source.write_text(json.dumps(FEATURES))
    with _write_only_store() as puts:
        with pytest.raises(terrio.UnsupportedError, match="only local outputs") as refused:
            terrio.concat([str(source)], "s3://bucket/dir/seen.parquet?sv=1&sig=SECRET")
        assert "SECRET" not in str(refused.value)
        assert puts == []


def test_only_the_names_of_writers_are_looked_for(tmp_path):
    source = tmp_path / "zones.geojson"
    source.write_text(json.dumps(FEATURES))
    requests = []
    with _write_only_store(requests) as puts:
        endpoint = getenv()["AWS_S3_ENDPOINT"]
        with pytest.raises(terrio.UnsupportedError, match="only local outputs") as refused:
            terrio.concat([str(source)], f"http://{endpoint}/x.parquet?sv=1&sig=SECRET")
        assert "SECRET" not in str(refused.value)
        assert requests == []
        # An object named as a Zarr store is one file for a vector output.
        with pytest.raises(terrio.InvalidArgumentError, match="already exists"):
            terrio.concat([str(source)], "s3://bucket/dir/seen.zarr", format="Parquet")
        assert puts == []
