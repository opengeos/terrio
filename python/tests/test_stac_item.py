"""STAC items of rasters and point clouds."""

import http.server
import json
import threading
from collections import UserList

import numpy as np
import pytest

import terrio


def _has_validation():
    """Return whether terrio was built with the `stac-validate` feature."""
    try:
        terrio.validate_stac({"type": "FeatureCollection", "features": []})
    except terrio.UnsupportedError:
        return False
    return True


HAS_VALIDATION = _has_validation()


@pytest.fixture
def raster():
    return terrio.Raster.from_array(
        np.arange(32, dtype="uint8").reshape(4, 8),
        (500000, 10, 0, 4000000, 0, -10),
        crs="EPSG:32611",
    )


def test_item_of_a_path_is_returned_and_written(raster, tmp_path):
    raster.write(str(tmp_path / "a.tif"))
    out = tmp_path / "a.json"
    item = terrio.create_stac_raster(
        tmp_path / "a.tif", out, datetime="2024-06-01", properties={"gsd": 10}, with_proj=True
    )
    assert json.loads(out.read_text()) == item
    assert item["id"] == "a"
    assert item["properties"]["proj:shape"] == [4, 8]
    assert item["properties"]["gsd"] == 10
    asset = item["assets"]["data"]
    assert asset["href"] == "./a.tif"
    assert asset["bands"][0]["statistics"]["maximum"] == 31


def test_statistics_are_exact_sampled_or_none(raster, tmp_path):
    raster.write(str(tmp_path / "a.tif"))
    for stats, found in [("exact", True), ("sample", True), ("none", False)]:
        item = terrio.create_stac_raster(tmp_path / "a.tif", datetime="2024-06-01", stats=stats)
        assert ("statistics" in item["assets"]["data"]["bands"][0]) == found
    with pytest.raises(terrio.InvalidArgumentError, match="exact, sample or none"):
        terrio.create_stac_raster(tmp_path / "a.tif", datetime="2024-06-01", stats="all")


def test_extensions_are_added_on_request(raster, tmp_path):
    raster.write(str(tmp_path / "a.tif"))
    plain = terrio.create_stac_raster(tmp_path / "a.tif", datetime="2024-06-01")
    assert plain["stac_extensions"] == []
    assert list(plain["properties"]) == ["datetime"]
    full = terrio.create_stac_raster(
        tmp_path / "a.tif", datetime="2024-06-01", with_proj=True, with_raster=True, with_eo=True
    )
    assert "/projection/" in full["stac_extensions"][0]
    assert full["properties"]["proj:code"] == "EPSG:32611"


def test_item_of_an_open_raster_needs_its_location(raster):
    with pytest.raises(terrio.InvalidArgumentError, match="id is empty"):
        terrio.create_stac_raster(raster, datetime="2024-06-01")
    item = terrio.create_stac_raster(
        raster, id="x", asset_href="https://example.com/x.tif", datetime="2024-06-01"
    )
    assert item["assets"]["data"]["href"] == "https://example.com/x.tif"


def test_a_raster_without_a_time_needs_one(raster, tmp_path):
    raster.write(str(tmp_path / "a.tif"))
    with pytest.raises(terrio.InvalidArgumentError, match="give a datetime"):
        terrio.create_stac_raster(tmp_path / "a.tif")


def test_a_datetime_can_stand_for_an_interval(raster, tmp_path):
    raster.write(str(tmp_path / "a.tif"))
    interval = {"start_datetime": "2024-01-01", "end_datetime": "2024-03-01"}
    item = terrio.create_stac_raster(tmp_path / "a.tif", datetime="2024-02-01", **interval)
    assert item["properties"] == {
        "datetime": "2024-02-01T00:00:00Z",
        "start_datetime": "2024-01-01T00:00:00Z",
        "end_datetime": "2024-03-01T00:00:00Z",
    }
    item = terrio.create_stac_raster(tmp_path / "a.tif", **interval)
    assert item["properties"]["datetime"] is None
    with pytest.raises(terrio.InvalidArgumentError, match="both the start and the end"):
        terrio.create_stac_raster(tmp_path / "a.tif", start_datetime="2024-01-01")


@pytest.mark.skipif(HAS_VALIDATION, reason="built with the stac-validate feature")
def test_validation_needs_its_feature():
    with pytest.raises(terrio.UnsupportedError, match="built without the `stac-validate` feature"):
        terrio.validate_stac("a.json")


@pytest.mark.skipif(not HAS_VALIDATION, reason="built without the stac-validate feature")
def test_schemas_are_downloaded_only_on_request():
    asked = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            asked.append(self.path)
            body = b'{"required": ["x:field"]}'
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        url = f"http://127.0.0.1:{server.server_port}/schema.json"
        catalog = {
            "type": "Catalog",
            "stac_version": "1.1.0",
            "id": "c",
            "description": "d",
            "links": [],
            "stac_extensions": [url],
        }
        report = terrio.validate_stac(catalog)
        assert not report["valid"] and asked == []
        assert [e["schema"] for e in report["errors"]] == [url]
        assert "download_schemas" in report["errors"][0]["message"]
        report = terrio.validate_stac(catalog, download_schemas=True)
        assert asked and "x:field" in report["errors"][0]["message"]
    finally:
        server.shutdown()
        server.server_close()


@pytest.mark.skipif(not HAS_VALIDATION, reason="built without the stac-validate feature")
def test_items_are_validated(raster, tmp_path):
    raster.write(str(tmp_path / "a.tif"))
    out = tmp_path / "a.json"
    item = terrio.create_stac_raster(
        tmp_path / "a.tif", out, datetime="2024-06-01", with_proj=True, with_raster=True
    )
    for src in (item, out, str(out)):
        report = terrio.validate_stac(src)
        assert report["valid"], report["errors"]
        assert report["type"] == "Item"
        assert report["links_checked"] is None
    assert terrio.validate_stac(out, check_links=True)["links_checked"] == 1
    del item["properties"]["datetime"]
    report = terrio.validate_stac(item)
    assert not report["valid"]
    assert ("properties", '"datetime" is required') in [
        (e["path"], e["message"]) for e in report["errors"]
    ]
    with pytest.raises(terrio.TerrioError, match="is not an item, collection or catalog"):
        terrio.validate_stac({"type": "Topology"})


def test_item_of_a_point_cloud(tmp_path):
    path = tmp_path / "a.las"
    axis = np.arange(10, dtype="float64")
    cloud = terrio.PointCloud.from_dict(
        {"x": 500000 + axis, "y": 4000000 + axis, "z": axis}, crs="EPSG:32617"
    )
    cloud.write(str(path))
    item = terrio.create_stac_pointcloud(
        path, datetime="2024-06-01/2024-06-02", with_pointcloud=True
    )
    assert item["properties"]["pc:count"] == 10
    assert item["properties"]["pc:statistics"][2]["maximum"] == 9
    assert item["properties"]["end_datetime"] == "2024-06-02T00:00:00Z"
    header = terrio.create_stac_pointcloud(
        path, datetime="2024-06-01", with_pointcloud=True, stats="none"
    )
    assert header["properties"]["pc:count"] == 10
    assert "pc:statistics" not in header["properties"]
    classified = terrio.create_stac_pointcloud(
        path, datetime="2024-06-01", with_classification=True
    )
    classes = classified["properties"]["classification:classes"]
    assert sum(c["count"] for c in classes) == item["properties"]["pc:count"]
    if HAS_VALIDATION:
        assert terrio.validate_stac(classified)["valid"]
    plain = terrio.create_stac_pointcloud(path, datetime="2024-06-01")
    assert list(plain["properties"]) == ["datetime"]


def test_items_of_a_list(raster, tmp_path):
    paths = [tmp_path / "a.tif", tmp_path / "b.tif"]
    for path in paths:
        raster.write(str(path))
    items = terrio.create_stac_raster(paths, datetime="2024-06-01")
    assert items["type"] == "FeatureCollection"
    assert [item["id"] for item in items["features"]] == ["a", "b"]
    for name in ("x.geojson", "x.ndjson", "x.parquet"):
        written = terrio.create_stac_raster(paths, tmp_path / name, datetime="2024-06-01")
        assert written["features"][1]["assets"]["data"]["href"] == "./b.tif"
    assert json.loads((tmp_path / "x.geojson").read_text()) == written
    lines = (tmp_path / "x.ndjson").read_text().splitlines()
    assert [json.loads(line) for line in lines] == written["features"]
    assert len(terrio.open_vector(str(tmp_path / "x.parquet"))[0]) == 2
    terrio.create_stac_raster(
        paths, tmp_path / "items", format="folder", jobs=1, datetime="2024-06-01"
    )
    assert sorted(p.name for p in (tmp_path / "items").iterdir()) == ["a.json", "b.json"]

    web = terrio.create_stac_raster(
        paths, tmp_path / "web.ndjson", datetime="2024-06-01", asset_base_url="https://a.com/dems/"
    )
    assert web["features"][1]["assets"]["data"]["href"] == "https://a.com/dems/b.tif"

    # What is returned is what is written, of one path too.
    one = terrio.create_stac_raster(
        paths[0], tmp_path / "one.json", format="geojson", datetime="2024-06-01"
    )
    assert one["type"] == "FeatureCollection"
    assert json.loads((tmp_path / "one.json").read_text()) == one

    # Any sequence is a list of paths, and text is one path.
    same = terrio.create_stac_raster(UserList(paths), datetime="2024-06-01")
    assert same == items
    assert terrio.create_stac_raster(str(paths[0]), datetime="2024-06-01")["type"] == "Feature"

    with pytest.warns(UserWarning, match=r"no item was created of .*missing\.tif"):
        some = terrio.create_stac_raster([*paths, tmp_path / "missing.tif"], datetime="2024-06-01")
    assert len(some["features"]) == 2
    with pytest.raises(terrio.TerrioError):
        terrio.create_stac_raster([tmp_path / "missing.tif"], datetime="2024-06-01")
    with pytest.raises(ValueError, match="give dst"):
        terrio.create_stac_raster(paths, format="ndjson", datetime="2024-06-01")
    with pytest.raises(ValueError, match="are for paths"):
        terrio.create_stac_raster(raster, format="ndjson", id="a", datetime="2024-06-01")


def test_items_do_not_replace_the_files_of_a_store(raster, tmp_path):
    store = tmp_path / "zarr.zarr"
    terrio.write_raster(raster, str(store), driver="Zarr", options={"format": "ZARR_V3"})
    before = {p: p.read_bytes() for p in store.rglob("*") if p.is_file()}
    assert store / "zarr.json" in before
    for src in (store, [store]):
        for dst in (store, store / "zarr.json"):
            with pytest.raises(ValueError, match="overwrite the input"):
                terrio.create_stac_raster(src, dst, datetime="2024-01-01")
    assert {p: p.read_bytes() for p in store.rglob("*") if p.is_file()} == before
    item = terrio.create_stac_raster(
        store, tmp_path / "items", format="folder", datetime="2024-01-01"
    )
    assert item["assets"]["data"]["href"] == "./../zarr.zarr"
