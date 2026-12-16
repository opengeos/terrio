"""Writes `crates/terrio/tests/data/parquet_lists`: Parquet list columns of each element type
GDAL's Parquet driver types as an OGR list, and the types and values GDAL reads of them.

Usage:
    python scripts/make_parquet_lists_fixtures.py

`lists.parquet` (no geometry, four rows) has a column per case: `List`, `LargeList` and
`FixedSizeList` columns of booleans, 8 to 64-bit signed and unsigned integers, half, single and
double-precision reals, decimals and strings, with a list in the first row, a null list in the
second, an empty list in the third (a list of two for the fixed-size lists), and a null element in
the fourth; then the issue #614 case (`ints`, `reals`, `texts`, `empty`, and 64-bit integers beyond
2^53); and lists of lists and of structs, and a map, which GDAL makes JSON. Boolean lists have no
null element: GDAL reads the value bit of a null element, which Parquet does not define.

`expected.json` holds, for each column, the OGR type and subtype GDAL gives it, and its value in
each row as GDAL reads it: a list (a real that is not finite as null, which JSON cannot hold), the
JSON text of a JSON field, or null for a null field. Needs pyarrow, numpy and GDAL's Python
bindings (3.13).
"""

from __future__ import annotations

import json
import math
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
from osgeo import gdal, ogr

gdal.UseExceptions()
ogr.UseExceptions()

OUT = Path(__file__).resolve().parent.parent / "crates" / "terrio" / "tests" / "data" / "parquet_lists"

BIG = 2**53 + 1


def lists(t: pa.DataType, first, last, large=False) -> pa.Array:
    """A list column of `t`: `first`, a null list, an empty list, then `last`."""
    return pa.array([first, None, [], last], pa.large_list(t) if large else pa.list_(t))


def half(values):
    return None if values is None else np.array(values, dtype=np.float16)


COLUMNS = {
    "booleans": lists(pa.bool_(), [True, False], [True]),
    "int8s": lists(pa.int8(), [1, -128], [None, 127]),
    "uint8s": lists(pa.uint8(), [1, 255], [None, 3]),
    "int16s": lists(pa.int16(), [1, -32768], [None, 32767]),
    "uint16s": lists(pa.uint16(), [1, 65535], [None, 3]),
    "int32s": lists(pa.int32(), [1, -(2**31)], [None, 2**31 - 1]),
    "uint32s": lists(pa.uint32(), [1, 2**32 - 1], [None, 3]),
    "int64s": lists(pa.int64(), [BIG, -(2**63)], [None, 2**63 - 1]),
    "uint64s": lists(pa.uint64(), [1, 2**64 - 1], [None, 3]),
    "halves": pa.array([half([1.5, -2.25]), None, half([]), half([3.0])], pa.list_(pa.float16())),
    "floats": lists(pa.float32(), [1.25, -0.1], [None, 3.0]),
    "doubles": lists(pa.float64(), [1.25, float("nan")], [None, float("inf")]),
    "decimals": lists(pa.decimal128(5, 2), [1, 2], [None, 3]),
    "strings": lists(pa.string(), ["a", "é"], [None, "c"]),
    "large_strings": lists(pa.large_string(), ["a", "b"], [None, "c"]),
    "large_ints": lists(pa.int32(), [1, 2], [None, 3], large=True),
    "fixed_doubles": pa.array([[1.0, 2.0], None, [5.0, 6.0], [None, 3.0]], pa.list_(pa.float64(), 2)),
    "fixed_strings": pa.array([["a", "b"], None, ["x", "y"], [None, "c"]], pa.list_(pa.string(), 2)),
    # Issue #614's GeoJSON `{"ints":[1,2],"reals":[1.25],"texts":["a"],"empty":[]}`.
    "ints": lists(pa.int32(), [1, 2], [3]),
    "reals": lists(pa.float64(), [1.25], [2.5]),
    "texts": lists(pa.string(), ["a"], ["b"]),
    "empty": lists(pa.int32(), [], []),
    "beyond_2_53": lists(pa.int64(), [BIG, -BIG], [2**53]),
    "nested": pa.array([[[1], [2, 3]], None, [], [None]], pa.list_(pa.list_(pa.int32()))),
    "structs": pa.array([[{"a": 1}], None, [], [None]], pa.list_(pa.struct([("a", pa.int32())]))),
    "map": pa.array([[("k", 1)], None, [], []], pa.map_(pa.string(), pa.int32())),
}


def finite(x: float):
    return x if math.isfinite(x) else None


def field_value(f: ogr.Feature, i: int, defn: ogr.FieldDefn):
    if not f.IsFieldSetAndNotNull(i):
        return None
    t = defn.GetType()
    if t == ogr.OFTIntegerList:
        return f.GetFieldAsIntegerList(i)
    if t == ogr.OFTInteger64List:
        return f.GetFieldAsInteger64List(i)
    if t == ogr.OFTRealList:
        return [finite(x) for x in f.GetFieldAsDoubleList(i)]
    if t == ogr.OFTStringList:
        # The bindings return None for an empty list, which GDAL holds as set and not null.
        return f.GetFieldAsStringList(i) or []
    return f.GetFieldAsString(i)


def read(path: Path):
    ds = ogr.Open(str(path))
    layer = ds.GetLayer(0)
    defn = layer.GetLayerDefn()
    fields = {}
    for i in range(defn.GetFieldCount()):
        fd = defn.GetFieldDefn(i)
        fields[fd.GetName()] = {
            "type": ogr.GetFieldTypeName(fd.GetType()),
            "subtype": ogr.GetFieldSubTypeName(fd.GetSubType()),
            "values": [],
        }
    for f in layer:
        for i in range(defn.GetFieldCount()):
            fd = defn.GetFieldDefn(i)
            fields[fd.GetName()]["values"].append(field_value(f, i, fd))
    return fields


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    path = OUT / "lists.parquet"
    pq.write_table(pa.table(COLUMNS), path, compression="snappy")
    fields = read(path)
    assert list(fields) == list(COLUMNS), list(fields)
    expected = {"gdal_version": gdal.__version__, "fields": fields}
    (OUT / "expected.json").write_text(json.dumps(expected, indent=1, allow_nan=False) + "\n")


if __name__ == "__main__":
    main()
