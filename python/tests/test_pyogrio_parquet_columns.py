"""`columns=` and `read_geometry=False` of `terrio.pyogrio` on a GeoParquet file: only the columns
needed are read, and the result is that of a whole read of which the fields asked for are kept."""

import functools
import http.server
import itertools
import json
import threading
from pathlib import Path

import numpy as np
import pytest

import terrio
from terrio import pyogrio as tpg

pa = pytest.importorskip("pyarrow")
pq = pytest.importorskip("pyarrow.parquet")
pytest.importorskip("geopandas")
testing = pytest.importorskip("geopandas.testing")

N = 40


@pytest.fixture(scope="module")
def path(tmp_path_factory):
    """Fields of every kind, a `fid` column that is not the row number, and names that differ by
    their case or share a prefix, in four row groups."""
    folder = tmp_path_factory.mktemp("columns")
    points = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"i": i},
                "geometry": None if i == 7 else {"type": "Point", "coordinates": [i, -i]},
            }
            for i in range(N)
        ],
    }
    (folder / "points.geojson").write_text(json.dumps(points))
    terrio.convert(str(folder / "points.geojson"), str(folder / "points.parquet"))
    geo = pq.read_metadata(folder / "points.parquet").metadata[b"geo"]
    table = pq.read_table(folder / "points.parquet").replace_schema_metadata({b"geo": geo})
    lists = [None if i % 9 == 0 else [i, i + 0.5] for i in range(N)]
    columns = {
        "fid": pa.array([1000 - i for i in range(N)]),
        "name": pa.array([None if i % 5 == 0 else f"n{i}" for i in range(N)]),
        "Name": pa.array([f"N{i}" for i in range(N)]),
        "names": pa.array([i % 3 == 0 for i in range(N)]),
        "vector": pa.array(lists, pa.list_(pa.float32())),
        "box": pa.array([{"a": i, "b": f"b{i}"} for i in range(N)]),
        "box.a": pa.array([i * 10 for i in range(N)]),
        "day": pa.array([i for i in range(N)], pa.date32()),
    }
    for name, values in columns.items():
        table = table.append_column(name, values)
    out = folder / "all.parquet"
    pq.write_table(table, out, row_group_size=10)
    return str(out)


COLUMNS = [
    None,
    ["i"],
    ["name"],
    ["Name"],
    ["vector", "i"],
    ["day", "missing"],
    ["box.b"],
    ["box.a"],
    ["box"],
    [],
]
WHERE = [
    None,
    "i > 12",
    "NAME IS NOT NULL AND names = 1",
    "fid > 980",
    "\"box.b\" = 'b11'",
    "i > 1000",
]
RANGES = [{}, {"skip_features": 3, "max_features": 15}]


@pytest.mark.parametrize("where", WHERE)
@pytest.mark.parametrize("columns", COLUMNS)
def test_columns_are_those_of_a_whole_read(path, columns, where):
    for limits, layer, geometry in itertools.product(RANGES, (None, "all"), (True, False)):
        kwargs = {**limits, "layer": layer, "where": where, "fid_as_index": True}
        whole = tpg.read_dataframe(path, **kwargs)
        wanted = whole.columns if columns is None else columns
        kept = [c for c in whole.columns if (geometry if c == "geometry" else c in wanted)]
        some = tpg.read_dataframe(path, columns=columns, read_geometry=geometry, **kwargs)
        assert list(some.columns) == kept
        assert list(some.index) == list(whole.index)
        for name in kept:
            a, b = some[name], whole[name]
            assert a.dtype == b.dtype, name
            if name == "vector":
                for x, y in zip(a, b, strict=True):
                    assert x is y is None or (x.dtype == y.dtype and np.array_equal(x, y))
            elif name == "geometry":
                testing.assert_geoseries_equal(a, b)
            else:
                assert a.equals(b), name


def test_a_filter_on_a_field_the_file_lacks_is_refused(path):
    for where in ("nothing = 1", "i >"):
        with pytest.raises(ValueError, match="Invalid SQL query"):
            tpg.read_dataframe(path, columns=["i"], where=where)


def damaged(path, needed):
    """The bytes of the file at `path` with those of the columns not `needed` overwritten."""
    data = bytearray(Path(path).read_bytes())
    meta = pq.ParquetFile(path).metadata
    for g in range(meta.num_row_groups):
        for c in range(meta.num_columns):
            chunk = meta.row_group(g).column(c)
            if chunk.path_in_schema.split(".")[0] not in needed:
                start = chunk.dictionary_page_offset or chunk.data_page_offset
                size = chunk.total_compressed_size
                data[start : start + size] = b"\xff" * size
    return data


def test_the_other_columns_are_not_read(path, tmp_path):
    """A read that decoded the columns not needed would fail."""
    broken = tmp_path / "broken.parquet"
    broken.write_bytes(damaged(path, {"geometry", "i", "names"}))
    geoparquet = tmp_path / "broken.geoparquet"
    geoparquet.write_bytes(broken.read_bytes())
    for suffix in (".parquet", ".geoparquet"):
        (tmp_path / f"attributes{suffix}").write_bytes(damaged(path, {"i"}))

    class Handler(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(
        ("127.0.0.1", 0), functools.partial(Handler, directory=str(tmp_path))
    )
    threading.Thread(target=server.serve_forever, daemon=True).start()
    signed = f"http://127.0.0.1:{server.server_port}/broken.parquet?sig=a%2Fb.c&e=1"
    try:
        for source in (str(broken), str(geoparquet), signed):
            with pytest.raises(tpg.errors.DataSourceError):
                tpg.read_dataframe(source)
            read = tpg.read_dataframe(source, columns=["i"], where="names = 1")
            assert list(read["i"]) == [i for i in range(N) if i % 3 == 0]
            assert len(tpg.read_dataframe(source, columns=[])) == N
            # Without geometry, the read of a file whose geometries are damaged too.
            source = source.replace("broken.", "attributes.")
            with pytest.raises(tpg.errors.DataSourceError):
                tpg.read_dataframe(source, columns=["i"])
            read = tpg.read_dataframe(source, columns=["i"], read_geometry=False)
            assert list(read["i"]) == list(range(N))
    finally:
        server.shutdown()
        server.server_close()
