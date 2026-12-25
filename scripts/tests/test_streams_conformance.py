"""Regression tests for stream-vs-whole GeoParquet list comparison and empty GeoArrow polygon."""

from __future__ import annotations

import json
import sys
from pathlib import Path

import pytest

SCRIPTS = Path(__file__).resolve().parents[1]
if str(SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SCRIPTS))


def _write_parquet_with_list(
    path: Path, coords: list[list[float | int] | None] | None, as_json_text: bool
) -> None:
    import pyarrow as pa
    import pyarrow.parquet as pq
    import shapely

    pt = shapely.to_wkb(shapely.Point(1.0, 2.0), byte_order=1, flavor="iso")
    if coords is None:
        geom_col = pa.array([pt], type=pa.binary())
        tbl = pa.table({"geometry": geom_col})
    else:
        geom_col = pa.array([pt] * len(coords), type=pa.binary())
        if as_json_text:
            coord_col = pa.array(
                [None if v is None else json.dumps(v) for v in coords], type=pa.string()
            )
        else:
            coord_col = pa.array(coords, type=pa.list_(pa.float64()))
        tbl = pa.table({"geometry": geom_col, "coordinates": coord_col})
    geo = json.dumps(
        {
            "version": "1.1.0",
            "primary_column": "geometry",
            "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Point"]}},
        }
    )
    pq.write_table(tbl.replace_schema_metadata({"geo": geo}), path)


def test_same_files_matches_streamed_parquet_list_against_sql_json_text(tmp_path):
    pytest.importorskip("osgeo.gdal")
    pytest.importorskip("pyarrow")
    pytest.importorskip("shapely")
    import compare_streams_with_gdal as mod

    streamed = tmp_path / "streamed.parquet"
    whole_sql = tmp_path / "whole.parquet"
    streamed_values = [[119.2592715114454, 23.622044844621627], [1.0, 2.0], None]
    sql_values = [[119.2592715114454, 23.622044844621627], [1, 2], None]
    _write_parquet_with_list(streamed, streamed_values, as_json_text=False)
    _write_parquet_with_list(whole_sql, sql_values, as_json_text=True)

    assert (
        mod.same_files(
            streamed, whole_sql, "parquet", list_fields=frozenset({"coordinates"})
        )
        == []
    )


def test_same_files_flags_list_value_mismatch_and_lost_list_type(tmp_path):
    pytest.importorskip("osgeo.gdal")
    pytest.importorskip("pyarrow")
    pytest.importorskip("shapely")
    import compare_streams_with_gdal as mod

    streamed = tmp_path / "streamed.parquet"
    whole_sql = tmp_path / "whole.parquet"
    _write_parquet_with_list(streamed, [[1.0, 2.0]], as_json_text=False)
    _write_parquet_with_list(whole_sql, [[1.0, 3.0]], as_json_text=True)

    assert mod.same_files(
        streamed, whole_sql, "parquet", list_fields=frozenset({"coordinates"})
    ) == ["content differs"]

    streamed_text = tmp_path / "streamed_text.parquet"
    _write_parquet_with_list(streamed_text, [[1.0, 2.0]], as_json_text=True)
    assert mod.same_files(
        streamed_text, whole_sql, "parquet", list_fields=frozenset({"coordinates"})
    ) == ["streamed parquet lost list type for 'coordinates'"]

    dropped_streamed = tmp_path / "dropped_streamed.parquet"
    dropped_whole = tmp_path / "dropped_whole.parquet"
    _write_parquet_with_list(dropped_streamed, None, as_json_text=False)
    _write_parquet_with_list(dropped_whole, None, as_json_text=True)
    assert mod.same_files(
        dropped_streamed, dropped_whole, "parquet", list_fields=frozenset({"coordinates"})
    ) == ["streamed parquet lost field 'coordinates'"]


def test_decode_sql_list_handles_invalid_json_and_types():
    ogr = pytest.importorskip("osgeo.ogr")
    import compare_streams_with_gdal as mod

    assert repr(mod._decode_sql_list("[1, 2]", ogr.OFTRealList)) == "[1.0, 2.0]"
    assert repr(mod._decode_sql_list("[true, false]", ogr.OFTIntegerList)) == "[1, 0]"
    assert mod._decode_sql_list("not-json", ogr.OFTRealList) == "not-json"
    assert mod._decode_sql_list('{"a": 1}', ogr.OFTRealList) == '{"a": 1}'
