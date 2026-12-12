"""The first Arrow read of a layer in a stored EPSG code does not import `terrio._crs`.

`terrio._crs` validates the CRS for consumers (pyproj's test); an `EPSG:<code>` terrio knows is
accepted as it is, so the module, with `json`, need not be imported by the first read of a process
(about 1.4 ms of its 7).
"""

import json
import subprocess
import sys

import pytest

pytest.importorskip("pyarrow")

SCRIPT = """
import sys
import pyarrow as pa
import terrio

pa.table(terrio.open_stream(sys.argv[1]))
print("terrio._crs" in sys.modules)
"""


def _geojson(path, crs):
    members = {"crs": {"type": "name", "properties": {"name": crs}}} if crs else {}
    doc = {
        "type": "FeatureCollection",
        **members,
        "features": [
            {
                "type": "Feature",
                "properties": {"i": 1},
                "geometry": {"type": "Point", "coordinates": [3.0, 43.0]},
            }
        ],
    }
    path.write_text(json.dumps(doc))
    return str(path)


@pytest.mark.parametrize("crs", ["urn:ogc:def:crs:EPSG::32631", "EPSG:4326"])
def test_epsg_code_read_without_the_crs_module(tmp_path, crs):
    path = _geojson(tmp_path / "p.geojson", crs)
    out = subprocess.run(
        [sys.executable, "-c", SCRIPT, path], capture_output=True, text=True, check=True
    )
    assert out.stdout.split() == ["False"], out.stderr


def test_epsg_code_read_keeps_its_crs(tmp_path):
    import pyarrow as pa

    import terrio

    path = _geojson(tmp_path / "p.geojson", "urn:ogc:def:crs:EPSG::32631")
    table = pa.table(terrio.open_stream(path))
    meta = json.loads(table.schema.field("geometry").metadata[b"ARROW:extension:metadata"])
    assert meta["crs"]["id"] == {"authority": "EPSG", "code": 32631}
