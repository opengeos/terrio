"""The performance matrix counts rounds, windows and needed bytes, and ranks only valid cases."""

import json
import math
import os
import re
import shlex
import struct
import subprocess
import sys
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import perf_matrix
from perf_matrix import WIN, Zarr, report, rounds, single_blas_threads, summarize, windows


@pytest.fixture(autouse=True)
def _no_user_remote_cache_budget(monkeypatch):
    """Run every test without the user's remote cache budgets, which `run` reads and validates.

    Args:
        monkeypatch: Scoped environment replacements.
    """
    monkeypatch.delenv("CPL_VSIL_CURL_CACHE_SIZE", raising=False)
    monkeypatch.delenv("TERRIO_HTTP_CACHE_SIZE", raising=False)


def test_rounds_counts_requests_that_waited_for_the_previous_ones():
    # Two overlapping requests, then one after both ended, then two more in parallel.
    log = [(0.0, 1.0, 0, ""), (0.5, 1.2, 0, ""), (1.3, 2.0, 0, ""), (2.1, 3.0, 0, ""), (2.2, 2.5, 0, "")]
    assert rounds(log) == 3
    assert rounds([]) == 0
    # A request that starts while a long one runs belongs to its round, even after a short one ended.
    assert rounds([(0.0, 5.0, 0, ""), (0.1, 0.2, 0, ""), (1.0, 2.0, 0, "")]) == 1


def test_windows_stay_inside_the_raster_off_the_chunk_grid():
    for size in (2048, 4096):
        for n in (1, 16):
            ws = windows(size, n)
            assert len(ws) == n
            assert all(0 <= x and 0 <= y and x + w <= size and y + h <= size and w == h == WIN for x, y, w, h in ws)
            assert all(x % 256 and y % 256 for x, y, _, _ in ws)
        assert len(set(windows(size, 16))) == 16


def _sample(t, s=10.0, n=4):
    return {"init_s": 0.0, "open_s": 0.0, "read_s": t, "open_bytes": 0, "read_bytes": 100, "rss_mb": 1.0, "sum": s, "n": n}


def _row(**tools):
    return {"format": "geotiff", "fixture": "u8_none", "access": "window", "source": "local", "need_bytes": 100,
            "codec": "NONE", "dtype": "uint8", "layout": "cog", **tools}


def test_summarize_ranks_only_complete_matching_samples():
    same = summarize(_row(terrio=[_sample(2), _sample(2)], gdal=[_sample(1), _sample(1)]))
    assert same["time_ratio"] == 2 and same["values"] == "checksum_match"
    # A later sample that differs is caught, not only the first.
    later = summarize(_row(terrio=[_sample(2), _sample(2, s=11)], gdal=[_sample(1), _sample(1)]))
    assert later["values"].startswith("DIFFER: terrio n 4 sum 11")
    # A tool that failed after one sample gets no ratio: its partial samples stay for diagnosis.
    partial = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1), _sample(1)], terrio_error="timeout: over 120 s"))
    assert "time_ratio" not in partial and partial["terrio"]["read_s"] == 2


def test_equal_sums_with_different_bytes_are_not_exact():
    """Rank a case as `exact` only when every sample's bytes hash as GDAL's."""
    exact = summarize(_row(terrio=[{**_sample(2), "digest": "a"}], gdal=[{**_sample(1), "digest": "a"}]))
    nan = summarize(_row(terrio=[{**_sample(2, s=float("nan")), "digest": "a"}], gdal=[{**_sample(1, s=float("nan")), "digest": "a"}]))
    assert nan["values"] == "exact"  # equal bytes holding a NaN sum to NaN, which no sum check accepts
    assert exact["values"] == "exact" and "digest" not in exact["terrio"]
    # Two compensating errors keep the sum and count: the bytes still differ.
    swapped = summarize(_row(terrio=[{**_sample(2), "digest": "b"}], gdal=[{**_sample(1), "digest": "a"}]))
    assert swapped["values"] == "checksum_match"
    text = report([exact, swapped])
    assert "values not byte-identical to GDAL's (sum within 1e-6 and count equal; ranked): 1\n  u8_none" in text
    # A later sample whose bytes differ is caught too.
    later = _row(terrio=[{**_sample(2), "digest": "a"}, {**_sample(2), "digest": "b"}], gdal=[{**_sample(1), "digest": "a"}])
    assert summarize(later)["values"] == "checksum_match"


def test_digest_compares_values_not_their_layout():
    """Hash the values read and their shape: not a band's leading 1, a table's chunks, column order or integer width."""
    import numpy as np

    a = np.arange(12, dtype="float32").reshape(3, 4)
    assert perf_matrix.digest([a]) == perf_matrix.digest([a[None]]) == perf_matrix.digest([np.asfortranarray(a)])
    assert perf_matrix.digest([a]) != perf_matrix.digest([a.astype("float64")])
    assert perf_matrix.digest([a]) != perf_matrix.digest([a[::-1]])
    assert perf_matrix.digest([a]) != perf_matrix.digest([a.reshape(a.shape[::-1])])  # same bytes, other shape
    pa = pytest.importorskip("pyarrow")
    xy = pa.struct([pa.field("x", pa.float64(), False), pa.field("y", pa.float64(), False)])
    rings = pa.array([[[{"x": 1.0, "y": 2.0}]], [[{"x": 3.0, "y": 4.0}, {"x": 5.0, "y": 6.0}]]], pa.list_(pa.list_(xy)))
    t = pa.table({"id": pa.array([1, 2], pa.int32()), "class": ["a", "bb"], "geometry": rings, "wkb": [b"x", b"yy"]})
    padded = pa.concat_tables([t.slice(0, 1), t]).slice(1)  # sliced, in two chunks
    wide = t.set_column(0, "id", t.column("id").cast(pa.int64())).select(["wkb", "geometry", "class", "id"])
    assert perf_matrix.digest([t]) == perf_matrix.digest([padded]) == perf_matrix.digest([(None, wide)])
    assert perf_matrix.digest([t]) != perf_matrix.digest([t.set_column(0, "id", pa.array([2, 1], pa.int32()))])
    assert perf_matrix.digest([t]) != perf_matrix.digest([t.rename_columns(["ie", "class", "geometry", "wkb"])])
    big = pa.table({"id": pa.array([2**63, 1], pa.uint64())})  # past int64: hashed, not a failed sample
    assert perf_matrix.digest([big]) != perf_matrix.digest([pa.table({"id": pa.array([1, 1], pa.uint64())})])


_MACHINE = {"cpu": "A", "cpus": 4, "cpu_quota": "max", "mem_gb": 16, "os": "Linux", "on_ac": True, "load": 0.1, "versions": {}}


def test_report_lists_mismatches_and_failures_apart_and_warns_on_mixed_machines():
    ok = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)]))
    differ = summarize({**_row(terrio=[_sample(9, s=0)], gdal=[_sample(1)]), "fixture": "f32_none"})
    failed = summarize({**_row(terrio=[_sample(5)], gdal=[_sample(1)], terrio_error="exit 1"), "fixture": "f64_deflate_p3"})
    m = {"cpu": "A", "cpus": 4, "cpu_quota": "max", "mem_gb": 16, "os": "Linux", "on_ac": True, "load": 0.1, "versions": {}}
    text = report([{"machine": m}, {"machine": {**m, "cpu": "B"}}, ok, differ, failed])
    worst = text.split("## Worst cases")[1].split("## Geometric")[0]
    assert "u8_none" in worst and "f32_none" not in worst and "f64_deflate_p3" not in worst
    assert "values differ from GDAL (not ranked): 1\n  f32_none" in text
    assert "errors: 1\n  f64_deflate_p3" in text and "terrio exit 1" in text
    assert "different machines" in text


def test_counts_flag_a_case_whose_bytes_requests_or_values_differ_from_the_base():
    web = {**_sample(2), "requests": 3, "rounds": 2}
    same = summarize({**_row(terrio=[web], base=[web]), "source": "http"})
    # The base read 100 more bytes: flagged. Rounds alone may differ (they depend on timing).
    more = summarize({**_row(terrio=[web], base=[{**web, "read_bytes": 200, "rounds": 1}]), "fixture": "f32_none", "source": "http"})
    failed = summarize({**_row(terrio_error="exit 1"), "fixture": "f64_deflate_p3"})
    # One request more, the same bytes: also a difference.
    extra = summarize({**_row(terrio=[web], base=[{**web, "requests": 4}]), "fixture": "u8_rgb_jpeg", "source": "http"})
    # The same I/O but other values read.
    other = summarize({**_row(terrio=[web], base=[{**web, "sum": 11.0}]), "fixture": "u8_rgb_webp", "source": "http"})
    # NaN sums (NaN values read) are the same values.
    nan = summarize({**_row(terrio=[{**web, "sum": math.nan}], base=[{**web, "sum": math.nan}]), "fixture": "u8_classes", "source": "http"})
    # terrio read, the base failed: not compared, its error listed.
    no_base = summarize({**_row(terrio=[web], base_error="exit 2"), "fixture": "f32_lzw_p3", "source": "http"})
    # The same count and sum, but other values (another order): the digests differ.
    order = summarize({**_row(terrio=[{**web, "digest": "a"}], base=[{**web, "digest": "b"}]), "fixture": "u8_none", "access": "full", "source": "http"})
    text = perf_matrix.counts_report([same, more, failed, extra, other, nan, no_base, order])
    assert text.startswith("4 of 6 cases differ from the base (bytes, requests or values); 2 failed, not compared")
    line = {x.split()[1] + " " + x.split()[2]: x for x in text.splitlines() if x.startswith("geotiff ")}
    assert line["u8_none window"].split()[4:] == ["100", "3", "100", "3"]
    assert line["f32_none window"].split()[4:] == ["100", "3", "200", "3", "DIFFERS"]
    assert line["u8_rgb_jpeg window"].split()[4:] == ["100", "3", "100", "4", "DIFFERS"]
    assert line["u8_rgb_webp window"].endswith("  VALUES DIFFER")
    assert line["u8_classes window"].split()[4:] == ["100", "3", "100", "3"]
    assert line["u8_none full"].endswith("  VALUES DIFFER")
    assert line["f32_lzw_p3 window"].split()[4:] == ["100", "3", "not", "compared"]
    # Columns line up: every compared row is as long before its mark.
    compared = [x for x in text.splitlines() if x.startswith("geotiff ") and "not compared" not in x]
    assert len({len(x.split("  DIFFERS")[0].split("  VALUES DIFFER")[0]) for x in compared}) == 1
    assert "|" not in text and "**" not in text
    assert "error: geotiff f64_deflate_p3 window local: terrio exit 1" in text
    assert "error: geotiff f32_lzw_p3 window http: base exit 2" in text
    # A terrio-only run prints its counts as `run` goes, and the base's, or its error.
    assert "base KiB" in perf_matrix.fmt_row(same) and "error" not in perf_matrix.fmt_row(same)
    assert perf_matrix.fmt_row(no_base).endswith("| base exit 2")


def test_count_cases_name_one_fixture_and_valid_reads_each():
    for fmt, fixture, access in perf_matrix.COUNT_CASES:
        f = perf_matrix.FORMATS[fmt]
        # `run --only` matches substrings: each case must select its fixture alone.
        assert [n for n in f.FIXTURES if fixture in n] == [fixture], (fmt, fixture)
        # Threaded reads' bytes vary with which thread fetches a shared block first.
        assert set(access) <= set(perf_matrix.accesses(f)) and not any(a.startswith("threads") for a in access)
    assert 15 <= sum(len(a) for _, _, a in perf_matrix.COUNT_CASES) <= 25


def test_report_warns_when_files_mix_remote_cache_budgets():
    """Warn when merged files with remote rows ran under different remote cache budgets."""
    web = {**_sample(2), "requests": 1, "rounds": 1}
    http = summarize({**_row(terrio=[web], gdal=[web]), "source": "http"})
    local = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)]))
    small = {"machine": {**_MACHINE, "remote_cache_bytes": {"gdal": 1 << 20, "terrio": 1 << 20}}}
    large = {"machine": {**_MACHINE, "remote_cache_bytes": {"gdal": 64 << 20, "terrio": 64 << 20}}}
    assert "mix remote cache budgets" in report([small, http, large, dict(http)])
    assert "mix remote cache budgets" not in report([small, http, dict(small), dict(http)])
    # A file without remote rows has no budget in use.
    assert "mix remote cache budgets" not in report([small, http, large, local])
    # Public S3 rows use the budget too.
    public = summarize({**_row(terrio=[web], gdal=[web]), "source": "s3-public"})
    assert "mix remote cache budgets" in report([dict(small), public, dict(large), dict(public)])


def test_report_prints_the_http_link_and_warns_when_files_mix_links():
    web = {**_sample(2), "requests": 1, "rounds": 1}
    http = summarize({**_row(terrio=[web], gdal=[web]), "source": "http"})
    local = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)]))
    limited = {"machine": {**_MACHINE, "bandwidth_mbps": 100.0}}
    text = report([limited, http, {"machine": _MACHINE}, dict(http)])  # rows are told apart by identity
    assert ", HTTP link 100 Mbit/s" in text and "mix HTTP links" in text
    # A file without HTTP rows has no link to mix.
    assert "mix HTTP links" not in report([limited, http, {"machine": _MACHINE}, local])


def test_a_limited_link_carries_a_responses_pieces_back_to_back_and_credits_one_piece(monkeypatch):
    clock, slept = [100.0], []

    def sleep(seconds):
        slept.append(seconds)
        clock[0] += seconds

    monkeypatch.setattr(perf_matrix, "time", SimpleNamespace(perf_counter=lambda: clock[0], sleep=sleep))
    monkeypatch.setattr(perf_matrix, "_link_free", 0.0)
    perf_matrix._transmit(1000, 1e6, False)  # a first piece starts now: 1 ms
    assert slept[-1] == pytest.approx(1e-3)
    clock[0] += 5e-4  # the sender's own write: the next piece does not wait for it
    perf_matrix._transmit(1000, 1e6, True)
    assert perf_matrix._link_free == pytest.approx(100.002) and slept[-1] == pytest.approx(5e-4)
    clock[0] = 101.0  # a stalled sender regains one piece, not the whole second
    perf_matrix._transmit(1000, 1e6, True)
    perf_matrix._transmit(1000, 1e6, True)
    assert slept[-2:] == [pytest.approx(0), pytest.approx(1e-3)]


@pytest.mark.parametrize("source,recorded", [(["http"], 8.0), (["s3"], 8.0), (["local"], None)])
def test_run_records_the_link_only_when_it_reads_over_http(tmp_path, monkeypatch, source, recorded):
    def broken_meta(_path, _access):
        raise ValueError("no fixture")

    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".parquet",
                           meta=broken_meta, axes=lambda _: {"codec": "none", "dtype": "point", "layout": "arrow"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    out = tmp_path / "results.jsonl"
    perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True,
                                    samples=1, base=None, out=out, source=source, allow_battery=False,
                                    access=None, bandwidth_mbps=8.0))
    assert json.loads(out.read_text().splitlines()[0])["machine"].get("bandwidth_mbps") == recorded
    assert perf_matrix._Handler.rate == 0  # restored for later servers in the process


def test_report_counts_no_bytes_for_mcp_rows():
    big = {**_sample(2), "read_bytes": 10 << 20}  # far over GDAL's and the need: listed for a format that counts bytes
    unread = {k: v for k, v in _sample(2).items() if not k.endswith("_bytes")}  # as the worker saves an `mcp` sample
    rows = [summarize(_row(terrio=[big], gdal=[_sample(1)])), summarize({**_row(terrio=[unread], gdal=[_sample(1)]), "format": "mcp"})]
    text = report(rows)
    assert "more bytes than GDAL (>1.25x + 64 KiB): 1/1" in text and "more than 1.5x the bytes needed (+ 256 KiB): 1/1" in text
    assert "KiB       - vs" in text


@pytest.mark.parametrize("tail,error", [("", None), ("\nterrio: warning: no CRS\n", None),
                                        ("\n… (output cut at 100000 of 200000 bytes)", "more than the JSON document"),
                                        ("x", "more than the JSON document")])
def test_mcp_info_is_the_replys_json_followed_only_by_warnings(tmp_path, monkeypatch, tail, error):
    doc = {"size": [8, 4], "geo_transform": [100, 10, 0, 200, 0, -10], "bands": [{"data_type": "UInt16", "nodata": None}]}
    ref = tmp_path / "ref.json"
    ref.write_text(json.dumps({"size": [8, 4], "geoTransform": [100, 10, 0, 200, 0, -10], "bands": [{"band": 1, "type": "UInt16"}]}))
    monkeypatch.setattr(perf_matrix.Mcp, "session", staticmethod(lambda: (lambda name, args: json.dumps(doc) + tail, lambda: 1.0)))
    _, items, check, (warm_open, warm_read) = perf_matrix.Mcp.reader("terrio", "info", {"out": str(tmp_path), "ref": str(ref), "n": 1})
    warm_read(warm_open("w.tif"))
    done = items[0]("src.tif")
    if error:
        with pytest.raises(RuntimeError, match=error):
            check(done)
    else:
        assert check(done)[:2] == (0, 1) and not done[0].exists()


def test_zarr_needed_bytes_come_from_the_shard_index(tmp_path, monkeypatch):
    # One 4x4 shard of four 2x2 inner chunks, the last one empty; read whole.
    monkeypatch.setitem(Zarr.FIXTURES, "tiny", (3, "uint8", 1, 4, 2, 4, "zstd"))
    shard = tmp_path / "tiny.zarr" / "c" / "0" / "0"
    shard.parent.mkdir(parents=True)
    index = [0, 10, 10, 20, 30, 30, 2**64 - 1, 2**64 - 1]
    shard.write_bytes(b"\0" * 60 + struct.pack("<8Q", *index) + b"crc!")
    # The three chunks' bytes, and the index (with its checksum) once.
    assert Zarr.meta(tmp_path / "tiny.zarr", "full")["need_bytes"] == 10 + 20 + 30 + 16 * 4 + 4


def test_checksum_sums_without_overflow():
    import numpy as np

    a = np.full((3, 1000), 60000, dtype="uint16")
    assert perf_matrix.checksum(a) == (180_000_000.0, 3000)


def test_geoparquet_without_statistics_counts_all_row_groups(tmp_path):
    """Count required columns conservatively when statistics are absent.

    Args:
        tmp_path: Isolated fixture directory.
    """
    pa = pytest.importorskip("pyarrow")
    pq = pytest.importorskip("pyarrow.parquet")
    table = pa.table({"id": [5000, 5001], "geometry": [b"x", b"y"],
                      "bounds": [{"xmin": 0., "ymin": 0., "xmax": 1., "ymax": 1.}] * 2})
    geo = {"primary_column": "geometry", "columns": {"geometry": {"covering": {"bbox": {
        key: ["bounds", key] for key in ("xmin", "ymin", "xmax", "ymax")}}}}}
    table = table.replace_schema_metadata({b"geo": json.dumps(geo).encode()})
    path = tmp_path / "no-stats.parquet"
    pq.write_table(table, path, write_statistics=False, row_group_size=1)
    md = pq.ParquetFile(path).metadata
    expected = md.serialized_size + 8 + sum(md.row_group(g).column(c).total_compressed_size
                                          for g in range(md.num_row_groups) for c in range(md.num_columns))
    assert perf_matrix.GeoParquet.meta(path, "where")["need_bytes"] == expected
    assert perf_matrix.GeoParquet.meta(path, "bbox")["need_bytes"] == expected
    # WKB keeps GDAL's optimized filter
    assert not perf_matrix.GeoParquet.meta(path, "where")["separated_xy"]


def test_gdal_where_returns_the_rows_of_separated_geoarrow_coordinates(tmp_path):
    """GDAL's `where` read of x/y struct coordinates returns the matching rows, not none.

    Args:
        tmp_path: Isolated fixture directory.
    """
    pa = pytest.importorskip("pyarrow")
    pq = pytest.importorskip("pyarrow.parquet")
    pyogrio = pytest.importorskip("pyogrio")
    if "Parquet" not in pyogrio.list_drivers():
        pytest.skip("pyogrio's GDAL has no Parquet driver")
    xy = pa.StructArray.from_arrays([pa.array([0.0, 1.0, 2.0]), pa.array([0.0, 1.0, 2.0])], names=["x", "y"])
    geo = {"version": "1.1.0", "primary_column": "geometry", "columns": {"geometry": {"encoding": "point", "geometry_types": ["Point"]}}}
    table = pa.table({"id": pa.array([0, 3999, 4000], pa.int64()), "geometry": xy})
    path = tmp_path / "separated.parquet"
    pq.write_table(table.replace_schema_metadata({"geo": json.dumps(geo)}), path)
    meta = perf_matrix.GeoParquet.meta(path, "where")
    open_, items, check, _ = perf_matrix.GeoParquet.reader("gdal", "where", meta)
    assert meta["separated_xy"]
    before = pyogrio.get_gdal_config_option("OGR_PARQUET_OPTIMIZED_ATTRIBUTE_FILTER")
    assert check(items[0](open_(str(path)))) == (3999.0, 2)
    # The option that gives the rows is GDAL's for this read only: its value before is restored.
    assert pyogrio.get_gdal_config_option("OGR_PARQUET_OPTIMIZED_ATTRIBUTE_FILTER") == before


def test_a_geoparquet_where_warms_up_with_its_own_read(monkeypatch):
    """terrio's `where` (its SQL, made a table by pyarrow) warms up on the warm-up file, not through `read_arrow`.

    Args:
        monkeypatch: Replaces terrio with a recorder of its calls.
    """
    pa = pytest.importorskip("pyarrow")
    calls = []
    pyogrio = SimpleNamespace(read_arrow=lambda p, **kw: calls.append(("read_arrow", p)) or ({}, pa.table({"id": [0]})))

    def sql(p, query):
        calls.append(("sql", p, query))
        return pa.table({"id": [0]})

    monkeypatch.setitem(sys.modules, "terrio", SimpleNamespace(sql=sql, pyogrio=pyogrio))
    monkeypatch.setitem(sys.modules, "terrio.pyogrio", pyogrio)
    gp = perf_matrix.GeoParquet
    _, _, _, (warm_open, warm_read) = gp.reader("terrio", "where", {})
    warm_read(warm_open("/d/_warmup.parquet"))
    assert calls == [("sql", "/d/_warmup.parquet", f"SELECT * FROM _warmup WHERE {gp.WHERE}")]
    # Other reads warm up through `read_arrow`, as their items read.
    calls.clear()
    _, _, _, (warm_open, warm_read) = gp.reader("terrio", "columns", {})
    warm_read(warm_open("/d/_warmup.parquet"))
    assert calls == [("read_arrow", "/d/_warmup.parquet")]


def test_geopackage_pages_come_from_the_table_b_tree_and_the_r_tree(tmp_path):
    """Find every table page from the interior pages, and an R-tree's rows as SQLite does.

    Args:
        tmp_path: Isolated fixture directory.
    """
    import sqlite3

    path = tmp_path / "t.gpkg"
    con = sqlite3.connect(path)
    con.execute("PRAGMA page_size = 1024")
    con.execute("CREATE TABLE data (fid INTEGER PRIMARY KEY, geom BLOB)")
    con.executemany("INSERT INTO data VALUES (?, ?)", [(i, b"x" * 200) for i in range(1, 3001)])
    con.commit()
    pages = con.execute("PRAGMA page_count").fetchone()[0]
    with open(path, "rb") as f:
        leaves = perf_matrix.GeoPackage.leaves(f, 1024, 2)
    interior = {p for _, _, up in leaves for p in up}
    # Two levels of interior pages; every page but the schema's belongs to the table.
    assert max(len(up) for _, _, up in leaves) == 2
    assert len(leaves) + len(interior) == pages - 1
    assert [hi for hi, _, _ in leaves] == sorted(hi for hi, _, _ in leaves) and leaves[-1][0] == float("inf")
    try:
        con.execute("CREATE VIRTUAL TABLE rtree_data_geom USING rtree(id, minx, maxx, miny, maxy)")
    except sqlite3.OperationalError:
        pytest.skip("SQLite without the R-tree module")
    con.executemany("INSERT INTO rtree_data_geom VALUES (?, ?, ?, ?, ?)",
                    [(i, i % 100, i % 100 + 1.5, i // 100, i // 100 + 1.5) for i in range(1, 3001)])
    con.commit()
    boxes = [(10, 3, 20, 7), (95, 25, 99, 28)]
    ids, nodes = perf_matrix.GeoPackage.rtree(con, "rtree_data_geom", boxes)
    expected = {i for b in boxes for (i,) in con.execute(
        "SELECT id FROM rtree_data_geom WHERE minx <= ? AND maxx >= ? AND miny <= ? AND maxy >= ?", (b[2], b[0], b[3], b[1]))}
    assert ids == expected and len(ids) > 50
    total = con.execute("SELECT sum(length(data)) FROM rtree_data_geom_node").fetchone()[0]
    assert 0 < nodes < total


def test_geopackage_needed_bytes_read_a_fixture_under_a_directory_with_a_hash(tmp_path):
    """Open a fixture by its path, even when a directory's name holds a URI fragment's `#`.

    Args:
        tmp_path: Isolated fixture directory.
    """
    ogr = pytest.importorskip("osgeo.ogr")
    path = tmp_path / "matrix#1" / "t.gpkg"
    path.parent.mkdir()
    ds = ogr.GetDriverByName("GPKG").CreateDataSource(str(path))
    lyr = ds.CreateLayer(perf_matrix.GeoPackage.LAYER, None, ogr.wkbPoint)
    for i in range(3):
        f = ogr.Feature(lyr.GetLayerDefn())
        f.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({i} {i})"))
        lyr.CreateFeature(f)
    lyr = ds = None
    need = perf_matrix.GeoPackage.meta(path, "full")["need_bytes"]
    assert 0 < need <= path.stat().st_size


def test_http_ranges_larger_than_a_piece_are_served_whole_and_counted(tmp_path, monkeypatch):
    """Serve a range across several 1 MiB pieces, and count its bytes once.

    Args:
        tmp_path: Isolated served directory.
        monkeypatch: Scoped handler latency.
    """
    import threading
    import urllib.request
    from http.server import ThreadingHTTPServer

    data = bytes(range(256)) * (3 * 4096 + 7)
    (tmp_path / "f.bin").write_bytes(data)
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: perf_matrix._Handler(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with perf_matrix._lock:
            perf_matrix._log.clear()
        request = urllib.request.Request(f"http://127.0.0.1:{server.server_address[1]}/f.bin", headers={"Range": "bytes=100-"})
        with urllib.request.urlopen(request) as answer:
            assert answer.read() == data[100:]
        assert [x[2] for x in perf_matrix._settled_log()] == [len(data) - 100]
    finally:
        server.shutdown()
        server.server_close()


def test_range_server_sends_without_nagle_delays():
    """The headers and the body are written separately: without TCP_NODELAY a small body waits
    for the client's delayed ACK (~40 ms), inflating every remote time."""
    assert perf_matrix._Handler.disable_nagle_algorithm


def test_s3_source_reads_the_served_files_as_a_bucket_through_gdal(tmp_path, monkeypatch):
    """GDAL's `/vsis3/` reads `s3://BUCKET/<file>` from the HTTP source, path-style and signed.

    Args:
        tmp_path: Isolated served directory.
        monkeypatch: Scoped handler latency.
    """
    import threading
    from http.server import ThreadingHTTPServer

    assert perf_matrix._vsi("/data/f.tif") == "/data/f.tif"
    assert perf_matrix._vsi("http://h/f.tif") == "/vsicurl/http://h/f.tif"
    assert perf_matrix._vsi(f"s3://{perf_matrix.BUCKET}/f.tif") == f"/vsis3/{perf_matrix.BUCKET}/f.tif"
    gdal = pytest.importorskip("osgeo.gdal")
    for name in perf_matrix._AWS_USER:  # as `run`: none of the user's AWS settings
        monkeypatch.delenv(name, raising=False)
    data = bytes(range(256)) * 64
    (tmp_path / "f.bin").write_bytes(data)
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    signatures = []

    class Signed(perf_matrix._Handler):
        def _serve(self, head):
            signatures.append(self.headers.get("Authorization", ""))
            super()._serve(head)

    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: Signed(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    # As `run`: no directory listing on open, so the file's own requests only.
    options = {**perf_matrix.S3_ENV, "AWS_S3_ENDPOINT": f"127.0.0.1:{server.server_address[1]}", "GDAL_DISABLE_READDIR_ON_OPEN": "EMPTY_DIR"}
    try:
        with perf_matrix._lock:
            perf_matrix._log.clear()
        with gdal.config_options(options):
            f = gdal.VSIFOpenL(perf_matrix._vsi(f"s3://{perf_matrix.BUCKET}/f.bin"), "rb")
            gdal.VSIFSeekL(f, 100, 0)
            assert gdal.VSIFReadL(1, 50, f) == data[100:150]
            gdal.VSIFCloseL(f)
        assert {x[3] for x in perf_matrix._settled_log()} == {f"/{perf_matrix.BUCKET}/f.bin"}
        assert signatures and all(s.startswith("AWS4-HMAC-SHA256") for s in signatures)
    finally:
        server.shutdown()
        server.server_close()


def test_s3_source_reads_the_served_files_as_a_bucket_through_terrio(tmp_path, monkeypatch):
    """terrio's `s3://` reader reads `s3://BUCKET/<file>` from the HTTP source, path-style and signed.

    Args:
        tmp_path: Isolated served directory.
        monkeypatch: Scoped handler latency and environment.
    """
    import threading
    from http.server import ThreadingHTTPServer

    np = pytest.importorskip("numpy")
    rio = pytest.importorskip("terrio.rio")
    from affine import Affine

    values = np.arange(64 * 64, dtype="uint16").reshape(64, 64)
    with rio.open(tmp_path / "f.tif", "w", driver="GTiff", width=64, height=64, count=1, dtype="uint16",
                  transform=Affine(1, 0, 0, 0, -1, 64), crs="EPSG:3857") as ds:
        ds.write(values, 1)
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    signatures = []

    class Signed(perf_matrix._Handler):
        def _serve(self, head):
            signatures.append(self.headers.get("Authorization", ""))
            super()._serve(head)

    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: Signed(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    for name in perf_matrix._AWS_USER:  # as an S3 sample: none of the user's AWS settings
        monkeypatch.delenv(name, raising=False)
    for name, value in {**perf_matrix.S3_ENV, "AWS_S3_ENDPOINT": f"127.0.0.1:{server.server_address[1]}"}.items():
        monkeypatch.setenv(name, value)
    try:
        with perf_matrix._lock:
            perf_matrix._log.clear()
        with rio.open(f"s3://{perf_matrix.BUCKET}/f.tif") as ds:
            assert (ds.read(1, window=((8, 16), (4, 12))) == values[8:16, 4:12]).all()
        assert {x[3] for x in perf_matrix._settled_log()} == {f"/{perf_matrix.BUCKET}/f.tif"}
        assert signatures and all(s.startswith("AWS4-HMAC-SHA256") for s in signatures)
    finally:
        server.shutdown()
        server.server_close()


def test_s3_listings_answer_the_bucket_keys_in_pages(tmp_path):
    import xml.etree.ElementTree as ET

    (tmp_path / "a.zarr" / "c" / "0").mkdir(parents=True)
    (tmp_path / "a.zarr" / "zarr.json").write_bytes(b"{}")
    (tmp_path / "a.zarr" / "c" / "0" / "0").write_bytes(b"xyz")
    (tmp_path / "b.tif").write_bytes(b"12")
    ns = {"s3": "http://s3.amazonaws.com/doc/2006-03-01/"}

    def page(**query):
        return ET.fromstring(perf_matrix._listing(str(tmp_path), {k.replace("_", "-"): [v] for k, v in query.items()}))

    def listed(**query):
        xml = page(**query)
        return ([(c.find("s3:Key", ns).text, int(c.find("s3:Size", ns).text)) for c in xml.findall("s3:Contents", ns)],
                [c.find("s3:Prefix", ns).text for c in xml.findall("s3:CommonPrefixes", ns)])

    assert listed(prefix="a.zarr/", delimiter="/") == ([("a.zarr/zarr.json", 2)], ["a.zarr/c/"])
    assert listed(prefix="a.zarr/") == ([("a.zarr/c/0/0", 3), ("a.zarr/zarr.json", 2)], [])
    assert listed(delimiter="/") == ([("b.tif", 2)], ["a.zarr/"])
    assert listed(prefix="a.zarr") == ([("a.zarr/c/0/0", 3), ("a.zarr/zarr.json", 2)], [])  # a prefix without "/"
    assert listed(prefix="../", delimiter="/") == ([], [])  # nothing outside the served directory
    assert listed(prefix="/etc/") == ([], []) and listed(prefix="/") == ([], [])
    # Pages of max-keys entries, continued after the last one.
    first = page(list_type="2", max_keys="1", delimiter="/")
    assert first.find("s3:IsTruncated", ns).text == "true"
    token = first.find("s3:NextContinuationToken", ns).text
    assert listed(delimiter="/", max_keys="1") == ([], ["a.zarr/"]) and token == "a.zarr/"
    assert listed(delimiter="/", continuation_token=token) == ([("b.tif", 2)], [])
    assert page(max_keys="1", marker="a.zarr/zarr.json").find("s3:IsTruncated", ns).text == "false"
    empty = page(max_keys="0")  # as S3: an empty, final page
    assert (empty.find("s3:KeyCount", ns).text, empty.find("s3:IsTruncated", ns).text) == ("0", "false")
    assert page(max_keys="5000").find("s3:MaxKeys", ns).text == "1000"
    for bad in ({"max-keys": ["ten"]}, {"max-keys": ["-1"]}, {"delimiter": [","]}, {"encoding-type": ["url"]}, {"location": [""]}):  # 400
        with pytest.raises(ValueError):
            perf_matrix._listing(str(tmp_path), bad)


def test_s3_listings_list_a_symlinked_store_as_its_reads_serve_it(tmp_path):
    elsewhere = tmp_path / "elsewhere" / "s.zarr"
    elsewhere.mkdir(parents=True)
    (elsewhere / "zarr.json").write_bytes(b"{}")
    served = tmp_path / "served"
    served.mkdir()
    (served / "s.zarr").symlink_to(elsewhere)
    listed = perf_matrix._listing(str(served), {"prefix": ["s.zarr/"], "delimiter": ["/"]})
    assert b"<Key>s.zarr/zarr.json</Key>" in listed
    assert b"<Key>s.zarr/zarr.json</Key>" in perf_matrix._listing(str(served), {"prefix": ["s"]})


def test_s3_listings_leave_the_harness_outputs_out(tmp_path):
    for name in ("f.tif", "results-20261201-120000.jsonl", ".writes-123"):
        (tmp_path / name).write_bytes(b"x")
    listed = perf_matrix._listing(str(tmp_path), {})
    assert listed.count(b"<Key>") == 1 and b"<Key>f.tif</Key>" in listed


def test_s3_listing_pages_come_from_one_walk(tmp_path, monkeypatch):
    for i in range(5):
        (tmp_path / f"k{i}").write_bytes(b"x")
    scans = []
    scandir = os.scandir
    monkeypatch.setattr(perf_matrix.os, "scandir", lambda d: scans.append(d) or scandir(d))
    token, keys = "", []
    while True:  # pages of two entries, continued by their tokens
        page = perf_matrix._listing(str(tmp_path), {"list-type": ["2"], "max-keys": ["2"], "continuation-token": [token]})
        keys += [k.split(b"<")[0].decode() for k in page.split(b"<Key>")[1:]]
        if b"<NextContinuationToken>" not in page:
            break
        token = page.split(b"<NextContinuationToken>")[1].split(b"<")[0].decode()
    assert keys == [f"k{i}" for i in range(5)] and len(scans) == 1


def test_s3_listings_list_every_name_of_a_store_and_no_empty_prefix(tmp_path):
    (tmp_path / "real" / "x.zarr").mkdir(parents=True)
    (tmp_path / "real" / "x.zarr" / "zarr.json").write_bytes(b"{}")
    (tmp_path / "empty" / "sub").mkdir(parents=True)  # no file below: S3 has no such prefix
    for alias in ("a.zarr", "b.zarr"):
        (tmp_path / alias).symlink_to(tmp_path / "real" / "x.zarr")
    listed = perf_matrix._listing(str(tmp_path), {"delimiter": ["/"]})
    assert all(f"<Prefix>{p}/</Prefix>".encode() in listed for p in ("a.zarr", "b.zarr", "real"))
    assert b"empty/" not in listed
    recursive = perf_matrix._listing(str(tmp_path), {})
    assert b"<Key>a.zarr/zarr.json</Key>" in recursive and b"<Key>b.zarr/zarr.json</Key>" in recursive


def test_report_counts_request_rounds_per_remote_source():
    def remote(source, rounds):
        sample = {**_sample(1), "requests": rounds, "rounds": rounds}
        return summarize({**_row(terrio=[sample], gdal=[{**sample, "rounds": 2}]), "source": source})

    text = report([remote("http", 3), remote("s3", 1), remote("s3", 1)])
    assert "more request rounds than GDAL (http): 1/1" in text and "more request rounds than GDAL (s3): 0/2" in text
    assert "(s3)" not in report([remote("http", 3)]) and "(http)" not in report([remote("s3", 3)])
    # Files counting requests by different rules are flagged.
    assert "different rules" in report([{"machine": {**_MACHINE, "requests": "from_open"}}, remote("http", 3),
                                        {"machine": _MACHINE}, remote("http", 3)])
    local = summarize(_row(terrio=[_sample(1)], gdal=[_sample(1)]))
    assert "different rules" not in report([{"machine": {**_MACHINE, "requests": "from_open"}}, remote("http", 3),
                                            {"machine": _MACHINE}, local])  # no request counted there


def test_s3_bucket_head_finds_it_without_a_listing(tmp_path, monkeypatch):
    import threading
    import urllib.request
    from http.server import ThreadingHTTPServer

    monkeypatch.setattr(perf_matrix, "_listing", lambda *a: pytest.fail("a HEAD lists the bucket"))
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: perf_matrix._Handler(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        request = urllib.request.Request(f"http://127.0.0.1:{server.server_address[1]}/{perf_matrix.BUCKET}/", method="HEAD")
        with urllib.request.urlopen(request) as answer:
            assert answer.status == 200
    finally:
        server.shutdown()
        server.server_close()


def test_s3_uploads_are_stored_as_files_and_counted_by_the_bytes_of_their_bodies(tmp_path, monkeypatch):
    """A PUT, a multipart upload (start, two parts, end) and a delete reach the writes bucket as one object each, whole.

    Args:
        tmp_path: The served directory and, in it, the writes bucket.
        monkeypatch: Scoped handler latency and write root.
    """
    import threading
    import urllib.request
    from http.server import ThreadingHTTPServer

    (tmp_path / "w").mkdir()
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    monkeypatch.setattr(perf_matrix._Handler, "write_root", str(tmp_path / "w"))
    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: perf_matrix._Handler(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_address[1]}/{perf_matrix.WRITE_BUCKET}"

    def call(method, path, body=None):
        with urllib.request.urlopen(urllib.request.Request(base + path, data=body, method=method)) as answer:
            return answer.read()

    try:
        perf_matrix._log.clear()
        call("PUT", "/dir/one.bin", b"abc")
        call("PUT", "/dir/zarr/", b"")  # an empty "directory" object
        upload = re.search(rb"<UploadId>(\w+)</UploadId>", call("POST", "/two.bin?uploads", b"")).group(1).decode()
        call("PUT", f"/two.bin?partNumber=2&uploadId={upload}", b"world")
        call("PUT", f"/two.bin?partNumber=1&uploadId={upload}", b"hello ")
        assert not (tmp_path / "w" / "two.bin").exists()  # not before the end
        ending = b"<Part><PartNumber>1</PartNumber></Part><Part><PartNumber>2</PartNumber></Part>"
        call("POST", f"/two.bin?uploadId={upload}", ending)
        assert (tmp_path / "w" / "dir" / "one.bin").read_bytes() == b"abc"
        assert (tmp_path / "w" / "two.bin").read_bytes() == b"hello world"
        assert call("GET", "/two.bin") == b"hello world"  # read back through the same bucket
        assert b"<Key>dir/one.bin</Key>" in call("GET", "/?list-type=2&prefix=dir/") and b"two.bin" in call("GET", "/")  # listed as they appear
        call("DELETE", "/two.bin")
        assert not (tmp_path / "w" / "two.bin").exists()
        assert sorted(p.name for p in (tmp_path / "w").iterdir()) == ["dir"]  # no upload left behind
        log = perf_matrix._settled_log()
        assert [x[2] for x in log[:6]] == [3, 0, 0, 5, 6, len(ending)]  # the bodies: PUT, marker, start, two parts, end
        with pytest.raises(urllib.error.HTTPError) as err:  # a key outside the bucket's directory
            call("PUT", "/../escape.bin", b"x")
        assert err.value.code == 403 and not (tmp_path / "escape.bin").exists()
        (tmp_path / "keep").mkdir()
        for bad in ("/x.bin?partNumber=../../escape&uploadId=" + "a" * 32, "/x.bin?partNumber=1", "/x.bin?partNumber=1&uploadId=../keep"):
            with pytest.raises(urllib.error.HTTPError) as err:  # an id or a part number that leaves the bucket, or a part without an upload
                call("PUT", bad, b"x")
            assert err.value.code == 400
        with pytest.raises(urllib.error.HTTPError) as err:
            call("DELETE", "/x.bin?uploadId=../keep")
        assert err.value.code == 400 and (tmp_path / "keep").is_dir()
        assert not [p for p in tmp_path.rglob("*") if p.name.startswith(".put-") or p.name == "escape"]
    finally:
        server.shutdown()
        server.server_close()


def test_s3_uploads_refuse_the_other_bucket_a_missing_root_a_short_body_and_unknown_uploads(tmp_path, monkeypatch):
    """The server stores only uploads to the writes bucket, whole, of known uploads and parts, and lists nothing without a root.

    Args:
        tmp_path: The served directory and, in it, the writes bucket.
        monkeypatch: Scoped handler latency and write root.
    """
    import socket
    import threading
    import urllib.error
    import urllib.request
    from http.server import ThreadingHTTPServer

    root = tmp_path / "w"
    root.mkdir()
    (tmp_path / "secret.txt").write_bytes(b"x")  # in the served directory, outside the writes bucket
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    monkeypatch.setattr(perf_matrix._Handler, "write_root", None)
    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: perf_matrix._Handler(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]

    def code(method, path, body=None):
        try:
            with urllib.request.urlopen(urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=body, method=method)) as answer:
                return answer.status, answer.read()
        except urllib.error.HTTPError as err:
            return err.code, b""

    out = f"/{perf_matrix.WRITE_BUCKET}"
    try:
        # no writes directory: no listing (it would walk the server's working directory), no upload
        assert code("GET", out + "/")[0] == 404 and code("GET", out + "/?list-type=2")[0] == 404
        assert code("PUT", out + "/a.bin", b"x")[0] == 403
        monkeypatch.setattr(perf_matrix._Handler, "write_root", str(root))
        assert code("PUT", f"/{perf_matrix.BUCKET}/a.bin", b"x")[0] == 403  # the read bucket takes no upload
        assert code("PUT", "/a.bin", b"x")[0] == 403 and code("DELETE", "/secret.txt")[0] == 403 and (tmp_path / "secret.txt").exists()
        assert not any(root.iterdir())
        # a body shorter than its Content-Length: no object, no file, and an answer that says so
        with socket.create_connection(("127.0.0.1", port)) as sock:
            sock.sendall(f"PUT {out}/short.bin HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc".encode())
            sock.shutdown(socket.SHUT_WR)
            assert b" 400 " in sock.recv(64)
        deadline = time.time() + 5
        while any(root.iterdir()) and time.time() < deadline:
            time.sleep(0.05)
        assert not any(root.iterdir())
        # unknown uploads and parts
        unknown = "0" * 32
        assert code("PUT", f"{out}/p.bin?partNumber=1&uploadId={unknown}", b"x")[0] == 404
        assert code("POST", f"{out}/p.bin?uploadId={unknown}", b"<PartNumber>1</PartNumber>")[0] == 404
        started = code("POST", f"{out}/p.bin?uploads", b"")[1]
        upload = re.search(rb"<UploadId>(\w+)</UploadId>", started).group(1).decode()
        assert code("PUT", f"{out}/p.bin?partNumber=1&uploadId={upload}", b"x")[0] == 200
        assert code("POST", f"{out}/p.bin?uploadId={upload}", b"<PartNumber>1</PartNumber><PartNumber>2</PartNumber>")[0] == 400  # part 2 was never sent
        assert code("POST", f"{out}/p.bin?uploadId={upload}", b"")[0] == 400  # no part listed
        assert not (root / "p.bin").exists() and sorted(p.name for p in root.iterdir()) == [f".put-{upload}.d"]  # no debris but the upload itself
        assert code("POST", f"{out}/p.bin?uploadId={upload}", b"<PartNumber>1</PartNumber>")[0] == 200  # still open, as on S3
        assert (root / "p.bin").read_bytes() == b"x"
    finally:
        server.shutdown()
        server.server_close()


def test_s3_uploads_stay_whole_and_of_their_key_and_the_read_bucket_is_left_alone(tmp_path, monkeypatch):
    """Parts and objects are replaced only once whole, an upload is of one key, the writes bucket is its own.

    Args:
        tmp_path: The served directory and, in it, the writes bucket.
        monkeypatch: Scoped handler latency and write root, and the exported GDAL setting.
    """
    import socket
    import threading
    import urllib.error
    import urllib.request
    from http.server import ThreadingHTTPServer

    # an exported NO does not stay: a GeoTIFF or COG written there needs the temporary file
    monkeypatch.setenv("CPL_VSIL_USE_TEMP_FILE_FOR_RANDOM_WRITE", "NO")
    try:
        perf_matrix.GeoTiffWrite.reader("terrio", "cog", {"out": str(tmp_path), "driver": "COG", "options": {}, "remote": True})
    except Exception:  # the libraries are not needed to set it
        pass
    assert os.environ["CPL_VSIL_USE_TEMP_FILE_FOR_RANDOM_WRITE"] == "YES"

    root = tmp_path / "w"
    root.mkdir()
    (tmp_path / "read.bin").write_bytes(b"r")
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    monkeypatch.setattr(perf_matrix._Handler, "write_root", str(root))
    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: perf_matrix._Handler(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]

    def code(method, path, body=None):
        try:
            with urllib.request.urlopen(urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=body, method=method)) as answer:
                return answer.status, answer.read()
        except urllib.error.HTTPError as err:
            return err.code, b""

    out = f"/{perf_matrix.WRITE_BUCKET}"
    try:
        # each bucket lists under its own name, and listing the writes does not empty the read bucket's walk
        assert b"<Name>" + perf_matrix.BUCKET.encode() + b"</Name>" in code("GET", f"/{perf_matrix.BUCKET}/?list-type=2")[1]
        walked = perf_matrix._bucket_entries.cache_info().currsize
        assert walked
        assert code("PUT", out + "/a.bin", b"x")[0] == 200
        listed = code("GET", out + "/?list-type=2")[1]
        assert b"<Name>" + perf_matrix.WRITE_BUCKET.encode() + b"</Name>" in listed and b"a.bin" in listed
        assert perf_matrix._bucket_entries.cache_info().currsize == walked
        assert b"a.bin" not in code("GET", f"/{perf_matrix.BUCKET}/?list-type=2")[1]
        # an upload is of the key it started on: another key's parts and completion are refused
        upload = re.search(rb"<UploadId>(\w+)</UploadId>", code("POST", f"{out}/one.bin?uploads", b"")[1]).group(1).decode()
        assert code("PUT", f"{out}/two.bin?partNumber=1&uploadId={upload}", b"x")[0] == 404
        assert code("POST", f"{out}/two.bin?uploadId={upload}", b"<PartNumber>1</PartNumber>")[0] == 404
        assert code("PUT", f"{out}/one.bin?partNumber=1&uploadId={upload}", b"first")[0] == 200
        # a part sent again is replaced whole: a body that fails half way leaves the acknowledged part
        with socket.create_connection(("127.0.0.1", port)) as sock:
            sock.sendall(f"PUT {out}/one.bin?partNumber=1&uploadId={upload} HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc".encode())
            sock.shutdown(socket.SHUT_WR)
            sock.recv(64)
        assert (root / f".put-{upload}.d" / "1").read_bytes() == b"first"
        assert code("PUT", f"{out}/one.bin?partNumber=1&uploadId={upload}", b"second")[0] == 200
        assert code("POST", f"{out}/one.bin?uploadId={upload}", b"<PartNumber>1</PartNumber>")[0] == 200
        assert (root / "one.bin").read_bytes() == b"second"
        # no writes target: refused before the body is read, and the connection closed
        with socket.create_connection(("127.0.0.1", port)) as sock:
            sock.sendall(b"PUT /elsewhere HTTP/1.1\r\nHost: x\r\nContent-Length: 1000000\r\n\r\n")
            assert b" 403 " in sock.recv(64)
    finally:
        server.shutdown()
        server.server_close()


def test_s3_upload_whose_body_fails_leaves_the_object_and_no_staging_file(tmp_path, monkeypatch):
    """A connection reset while the body is read removes the staging file and keeps the existing object.

    Args:
        tmp_path: The writes bucket's directory.
        monkeypatch: Scoped handler latency and write root.
    """
    import io

    class Broken(io.BytesIO):
        def read(self, n=-1):
            raise ConnectionResetError

    (tmp_path / "a.bin").write_bytes(b"old")
    handler = perf_matrix._Handler.__new__(perf_matrix._Handler)
    handler.write_root = str(tmp_path)
    handler.path = f"/{perf_matrix.WRITE_BUCKET}/a.bin"
    handler.headers = {"Content-Length": "5"}
    handler.rfile = Broken()
    with pytest.raises(ConnectionResetError):
        handler._upload("PUT")
    assert (tmp_path / "a.bin").read_bytes() == b"old" and [p.name for p in tmp_path.iterdir()] == ["a.bin"]


def test_http_bandwidth_is_one_budget_shared_by_connections(tmp_path, monkeypatch):
    """Two concurrent reads on a limited link take as long as their bytes at its rate together.

    Args:
        tmp_path: Isolated served directory.
        monkeypatch: Scoped handler latency and rate.
    """
    import threading
    import urllib.request
    from concurrent.futures import ThreadPoolExecutor
    from http.server import ThreadingHTTPServer

    data = bytes(range(256)) * 1024  # 256 KiB
    (tmp_path / "f.bin").write_bytes(data)
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    monkeypatch.setattr(perf_matrix._Handler, "rate", 2 * len(data))  # each read alone: 0.5 s
    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: perf_matrix._Handler(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_address[1]}/f.bin"
    try:
        t0 = time.perf_counter()
        with ThreadPoolExecutor(2) as pool:
            assert list(pool.map(lambda _: urllib.request.urlopen(url).read(), range(2))) == [data, data]
        # A budget per connection would let both finish in 0.5 s.
        assert time.perf_counter() - t0 >= 0.95
    finally:
        server.shutdown()
        server.server_close()


def test_s3_listings_survive_a_link_loop_and_a_dangling_link(tmp_path):
    store = tmp_path / "s.zarr"
    (store / "c").mkdir(parents=True)
    (store / "c" / "0").write_bytes(b"x")
    (store / "c" / "loop").symlink_to("..")  # back to the store: listed once, not forever
    (store / "gone").symlink_to(tmp_path / "missing")
    listed = perf_matrix._listing(str(tmp_path), {"prefix": ["s.zarr/"]})
    assert listed.count(b"<Key>") == 1 and b"<Key>s.zarr/c/0</Key>" in listed


def test_a_samples_requests_are_those_from_its_timed_open_on():
    # The warm-up's requests end before the timed open; a probe outside the fixture still counts.
    # So does a request after the timed read.
    log = [(1.0, 1.1, 10, "/_warmup.zarr/zarr.json"), (2.0, 2.1, 20, "/f.zarr/zarr.json"), (2.2, 2.3, 0, "/y/zarr.json"),
           (3.5, 3.6, 0, "/f.zarr/zarr.json")]
    assert perf_matrix._sample_requests(log, 2.0) == log[1:]
    # Nor does a request for the warm-up's file that starts late, a listing of it included.
    late = [(2.5, 2.6, 0, "/_warmup.tif"), (2.5, 2.6, 0, "/perf-matrix/?list-type=2&prefix=_warmup.zarr%2F")]
    assert perf_matrix._sample_requests(log + late, 2.0) == log[1:]


def test_flatgeobuf_needed_bytes_come_from_the_spatial_index(tmp_path, monkeypatch):
    """Count the header, the index nodes visited and the features found by a bbox.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped dependency replacements.
    """
    ogr = pytest.importorskip("osgeo.ogr")
    if ogr.GetDriverByName("FlatGeobuf") is None:
        pytest.skip("FlatGeobuf driver is required")
    ogr.UseExceptions()
    # Three features of one size; only the first is in the single bbox (40500..50500 each way).
    points = [(45000, 45000), (1000, 1000), (99000, 99000)]
    for index in (True, False):
        name = "tiny_index" if index else "tiny_noindex"
        monkeypatch.setitem(perf_matrix.FlatGeobuf.FIXTURES, name, ("point", 3, index))
        ds = ogr.GetDriverByName("FlatGeobuf").CreateDataSource(str(tmp_path / f"{name}.fgb"))
        lyr = ds.CreateLayer("data", None, ogr.wkbPoint, [f"SPATIAL_INDEX={'YES' if index else 'NO'}"])
        lyr.CreateField(ogr.FieldDefn("id", ogr.OFTInteger64))
        for i, (x, y) in enumerate(points):
            f = ogr.Feature(lyr.GetLayerDefn())
            f["id"] = i
            f.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({x} {y})"))
            lyr.CreateFeature(f)
        lyr = ds = None
    size = (tmp_path / "tiny_index.fgb").stat().st_size
    header = 12 + int.from_bytes((tmp_path / "tiny_index.fgb").read_bytes()[8:12], "little")
    index_bytes = 4 * 40  # a root and three leaves, all visited
    feature = (size - header - index_bytes) // 3
    meta = perf_matrix.FlatGeobuf.meta
    assert meta(tmp_path / "tiny_index.fgb", "bbox")["need_bytes"] == header + index_bytes + feature
    assert meta(tmp_path / "tiny_index.fgb", "full")["need_bytes"] == size - index_bytes
    # Without an index, every feature is read to find the bbox's.
    unindexed = (tmp_path / "tiny_noindex.fgb").stat().st_size
    assert meta(tmp_path / "tiny_noindex.fgb", "bbox")["need_bytes"] == unindexed == size - index_bytes


def test_metadata_errors_are_recorded_for_each_case(tmp_path, monkeypatch):
    """Keep a metadata failure from aborting the remaining benchmark cases.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
    """
    def broken_meta(_path, _access):
        """Raise a fixture error.

        Args:
            _path: Fixture path.
            _access: Access pattern.

        Raises:
            ValueError: For the malformed fixture.
        """
        raise ValueError("missing geo metadata")

    fake = SimpleNamespace(FIXTURES={"a": None, "b": None}, ACCESS=["full"], EXT=".parquet",
                           meta=broken_meta, axes=lambda _: {"codec": "none", "dtype": "point", "layout": "arrow"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    out = tmp_path / "results.jsonl"
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None,
                           quick=True, samples=1, base=None, out=out, source=["http"], allow_battery=False, access=None)
    perf_matrix.run(args)
    rows = [json.loads(line) for line in out.read_text().splitlines()][1:]
    assert [row["fixture"] for row in rows] == ["a", "b"]
    assert all(row["meta_error"] == "ValueError: missing geo metadata" for row in rows)
    assert all("time_ratio" not in row for row in rows)


@pytest.mark.parametrize("cap", [512.0, 100.3])
def test_a_capped_worker_runs_in_its_own_cgroup_and_a_kill_is_reported_as_the_cap(tmp_path, monkeypatch, cap):
    """Each worker starts under `systemd-run --scope` with the cap in whole pages; SIGKILL is the cap's OOM kill.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
        cap: The --memory-max MiB, a whole number of pages or not.
    """
    import signal

    page = os.sysconf("SC_PAGE_SIZE")
    limit = int(cap * 2**20) // page * page
    cmds = []

    def fake_run(cmd, **kw):
        cmds.append(cmd)
        if "_worker" in cmd:
            assert kw["env"]["GDAL_CACHEMAX"] == kw["env"]["TERRIO_CACHEMAX"] == str(limit // 20)  # both tools: 5% of the cap
            return SimpleNamespace(returncode=-signal.SIGKILL, stdout="", stderr="")
        if cmd == ["systemd-run", "--help"]:  # systemd 254+ has the option: off for --scope today, planned on
            return SimpleNamespace(returncode=0, stdout="  --expand-environment=BOOL  Control expansion\n", stderr="")
        return SimpleNamespace(returncode=0, stdout=f"{limit} 0 max\n", stderr="")  # the probe: the scope's limits, none above

    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix.subprocess, "run", fake_run)
    out = tmp_path / "results.jsonl"
    perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                                    base=None, out=out, source=["http"], allow_battery=False, access=None, timeout=10, memory_max=cap,
                                    gdal_allcpus=True))  # its worker too: the capped budget, not GDAL's default
    head, row = [json.loads(line) for line in out.read_text().splitlines()]
    assert head["machine"]["memory_max_mb"] == limit / 2**20  # as enforced
    workers = [c for c in cmds if "_worker" in c]
    assert workers and all(c[:c.index("--") + 1] == ["systemd-run", "--user", "--scope", "--quiet", "--collect",
                                                     "-p", f"MemoryMax={limit}", "-p", "MemorySwapMax=0", "--expand-environment=no", "--"]
                               for c in workers)
    assert row["terrio_error"] == row["gdal_error"] == row["gdal_allcpus_error"] == f"SIGKILL under --memory-max {cap:g} MiB"


@pytest.mark.parametrize("probe,no_swap,refusal", [
    ("max max max", True, "memory.max and memory.swap.max"), ("{limit} max max", True, "memory.max and memory.swap.max"),
    ("{limit} none max", False, "memory.max and memory.swap.max"), ("{limit} none max", True, None), ("{limit} 0 max", False, None),
    ("{limit} 0 {limit}", False, None), ("{limit} 0 268435456", False, "a parent cgroup caps the workers at 256 MiB")])
def test_a_cap_the_workers_cgroup_does_not_enforce_stops_the_run(tmp_path, monkeypatch, probe, no_swap, refusal):
    """A scope without the limit, or that could swap, refuses to run before any results file is made.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
        probe: What the scope reports as its memory.max and memory.swap.max (`none`: no such file), then the
            lowest memory.max of its parent cgroups (`max`: none).
        no_swap: Whether the machine has no active swap.
        refusal: The run's refusal, or None when it goes on.
    """
    limit = 512 << 20

    def fake_run(cmd, **_):
        if "_worker" in cmd:
            raise ValueError("worker started")
        return SimpleNamespace(returncode=0, stdout=probe.format(limit=limit), stderr="")

    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix, "_no_active_swap", lambda: no_swap)
    monkeypatch.setattr(perf_matrix.subprocess, "run", fake_run)
    out = tmp_path / "r.jsonl"
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                           base=None, out=out, source=["http"], allow_battery=False, access=None, timeout=10, memory_max=512.0)
    if refusal is None:
        perf_matrix.run(args)
        assert json.loads(out.read_text().splitlines()[0])["machine"]["memory_max_mb"] == 512
    else:
        with pytest.raises(SystemExit, match=refusal):
            perf_matrix.run(args)
        assert not out.exists()  # a rerun with the same --out is not refused


def test_the_cgroup_probe_reads_the_lowest_memory_max_of_the_parent_cgroups(tmp_path):
    """A parent slice's lower `memory.max` caps the scope too; levels without one (the root) or at `max` do not.

    Args:
        tmp_path: A fake cgroup v2 tree and `/proc/self/cgroup`.
    """
    scope = tmp_path / "cg" / "user.slice" / "low.slice" / "mid.slice" / "run-1.scope"
    scope.mkdir(parents=True)
    for d, limit in ((scope, "536870912"), (scope.parent, "max"), (scope.parent.parent, "268435456"), (scope.parents[2], "1073741824")):
        (d / "memory.max").write_text(limit + "\n")
    (scope / "memory.swap.max").write_text("0\n")
    proc = tmp_path / "cgroup"
    proc.write_text("0::/user.slice/low.slice/mid.slice/run-1.scope\n")
    assert perf_matrix.cgroup_memory(tmp_path / "cg", proc) == ["536870912", "0", "268435456"]
    (scope / "memory.swap.max").unlink()
    (scope.parent.parent / "memory.max").write_text("max\n")
    assert perf_matrix.cgroup_memory(tmp_path / "cg", proc) == ["536870912", "none", "1073741824"]
    (scope.parents[2] / "memory.max").unlink()
    assert perf_matrix.cgroup_memory(tmp_path / "cg", proc) == ["536870912", "none", "max"]


@pytest.mark.skipif(not Path("/sys/fs/cgroup/cgroup.controllers").exists(), reason="cgroup v2")
def test_the_cgroup_probe_reads_this_process_s_cgroup():
    own, _swap, parents = perf_matrix.cgroup_memory()
    assert (own == "max" or own.isdigit()) and (parents == "max" or parents.isdigit())


def test_every_format_is_mapped_to_its_files_or_run_on_request_only():
    assert set(perf_matrix.FORMATS) == set(perf_matrix.PATHS) | perf_matrix.ON_REQUEST
    assert not set(perf_matrix.PATHS) & perf_matrix.ON_REQUEST


def test_report_warns_when_files_mix_memory_caps():
    row = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)]))
    assert "different --memory-max" in report([{"machine": {**_MACHINE, "memory_max_mb": 256}}, {"machine": _MACHINE}, row])
    assert "different --memory-max" not in report([{"machine": {**_MACHINE, "memory_max_mb": 256}}, row])


def test_large_geotiff_tiles_its_source_terrain_into_a_cog(tmp_path, monkeypatch):
    """The large fixture is its source's terrain repeated k x k, with the source's options and overviews.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped fixture tables.
    """
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    monkeypatch.setitem(perf_matrix.GeoTiff.FIXTURES, "u16_small", ("uint16", 1, 256, "DEFLATE", 2, "cog", "BAND", 128))
    monkeypatch.setattr(perf_matrix.GeoTiffLarge, "FIXTURES", {"tiny": ("u16_small", 2)})
    perf_matrix.GeoTiffLarge.make(tmp_path)
    assert sorted(p.name for p in tmp_path.iterdir()) == ["_warmup.tif", "tiny.tif"]  # the tile is gone
    ds = gdal.Open(str(tmp_path / "tiny.tif"))
    a = ds.ReadAsArray()
    assert a.shape == (512, 512) and a.any()
    assert (a[:256, :256] == a[256:, 256:]).all() and (a[:256, :256] == a[:256, 256:]).all()
    assert ds.GetMetadata("IMAGE_STRUCTURE")["COMPRESSION"] == "DEFLATE" and ds.GetRasterBand(1).GetOverviewCount() > 0
    assert perf_matrix.GeoTiffLarge.axes("tiny")["layout"] == "cog/band/1b/512"


def test_large_zarr_tiles_its_source_terrain_in_chunks_and_shards(tmp_path, monkeypatch):
    """The large arrays repeat their source's terrain k x k, in the fixture's chunks or shards.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped fixture tables.
    """
    import numpy as np

    zarr = pytest.importorskip("zarr")
    monkeypatch.setattr(perf_matrix.ZarrLarge, "FIXTURES", {"tiny": (3, "uint16", 1, 512, 128, None, "zstd"),
                                                            "tiny_shard": (3, "uint16", 1, 512, 128, 256, "zstd")})
    monkeypatch.setattr(perf_matrix.ZarrLarge, "TILE", 256)
    perf_matrix.ZarrLarge.make(tmp_path)
    tile = perf_matrix.terrain(np, 256, 1, "uint16")[0]
    for name, files in (("tiny", 16), ("tiny_shard", 4)):
        a = zarr.open_array(str(tmp_path / f"{name}.zarr"))[:]
        assert a.shape == (512, 512) and tile.any()
        for y in (0, 256):
            for x in (0, 256):
                assert (a[y:y + 256, x:x + 256] == tile).all()
        assert sum(1 for f in (tmp_path / f"{name}.zarr" / "c").rglob("*") if f.is_file()) == files
    assert perf_matrix.ZarrLarge.axes("tiny_shard")["layout"] == "shard 256/chunk 128/1b"
    monkeypatch.setattr(perf_matrix.ZarrLarge, "FIXTURES", {"odd": (3, "uint16", 1, 384, 128, None, "zstd")})
    with pytest.raises(ValueError, match="not a multiple"):
        perf_matrix.ZarrLarge.make(tmp_path)


def test_large_zarr_translate_copies_the_store_as_the_large_geotiff_does(tmp_path, monkeypatch):
    """`translate` copies a store to GDAL's reference options; its bytes are the store's files.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped fixture tables.
    """
    pytest.importorskip("zarr")
    pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio")
    monkeypatch.setattr(perf_matrix.ZarrLarge, "FIXTURES", {"tiny": (3, "uint16", 1, 1024, 256, None, "zstd")})
    monkeypatch.setattr(perf_matrix.ZarrLarge, "TILE", 512)
    perf_matrix.ZarrLarge.make(tmp_path)
    store = tmp_path / "tiny.zarr"
    meta = perf_matrix.ZarrLarge.meta(store, "translate")
    assert meta["need_bytes"] == sum(f.stat().st_size for f in store.rglob("*") if f.is_file())
    assert Path(meta["ref"]).name.startswith("_tiny.translate-") and meta["n"] == 1024 * 1024
    results = {}
    for tool in ("gdal", "terrio"):
        open_, items, check, _ = perf_matrix.ZarrLarge.reader(tool, "translate", meta)
        results[tool] = check(items[0](open_(str(store))))
    assert results["gdal"] == (0, 1024 * 1024)
    c = perf_matrix.ZarrLarge.compare_output(results["terrio"][2]["pending"], meta)
    # Pixels only: the store has no georeferencing, and terrio 0.13.1 writes it a geotransform
    assert (c["n"], c["differing"]) == (1024 * 1024, 0)
    assert perf_matrix.ZarrLarge.meta(store, "window")["need_bytes"] > 0  # the reads: planned from the store's chunks


def test_large_geoparquet_tiles_its_source_rows_translated(tmp_path, monkeypatch):
    """Each copy of the source fixture keeps its rows, order and ids, translated by whole extents.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped fixture tables.
    """
    gdal = pytest.importorskip("osgeo.gdal")
    pq = pytest.importorskip("pyarrow.parquet")
    if gdal.GetDriverByName("Parquet") is None:
        pytest.skip("GDAL's Parquet driver is required")
    fixtures = {name: (kind, 20, 8, "ZSTD", "WKB", True, kind == "polygon") for name, kind in
                [("poly", "polygon"), ("point", "point"), ("line", "line")]}
    monkeypatch.setattr(perf_matrix.GeoParquet, "FIXTURES", fixtures)
    monkeypatch.setattr(perf_matrix.GeoParquetLarge, "FIXTURES", {"tiny": ("poly", 2)})
    monkeypatch.setattr(perf_matrix.GeoParquetLarge, "K", 2)
    perf_matrix.GeoParquetLarge.make(tmp_path)
    assert sorted(p.name for p in tmp_path.iterdir() if not p.name.startswith("_src_")) == ["_warmup.parquet", "tiny.parquet"]
    t = pq.read_table(tmp_path / "tiny.parquet")
    md = pq.ParquetFile(tmp_path / "tiny.parquet").metadata
    assert (t.num_rows, md.num_row_groups) == (80, 10)  # groups of 8 rows across the copies
    ids, box = t.column("id").to_pylist(), t.column("geometry_bbox").to_pylist()
    assert ids == ids[:20] * 4 and sorted(ids[:20]) == list(range(20))
    w = perf_matrix.GeoParquet.EXTENT[2] - perf_matrix.GeoParquet.EXTENT[0]
    for copy, (dx, dy) in enumerate([(0, 0), (w, 0), (0, w), (w, w)]):
        for a, b in zip(box[:20], box[20 * copy:20 * copy + 20], strict=True):
            assert b["xmin"] == pytest.approx(a["xmin"] + dx) and b["ymax"] == pytest.approx(a["ymax"] + dy)
    geo = json.loads(md.metadata[b"geo"])["columns"]["geometry"]
    assert geo["geometry_types"] == ["Polygon"] and "covering" in geo
    assert perf_matrix.GeoParquetLarge.axes("tiny")["layout"] == "rg 8/bbox/sorted/2x2 tiles"
    monkeypatch.setattr(perf_matrix.GeoParquetLarge, "FIXTURES", {"other": ("poly", 3)})
    with pytest.raises(ValueError, match="EXTENT covers 2"):
        perf_matrix.GeoParquetLarge.make(tmp_path)


def test_large_geotiff_translate_copies_the_whole_file_and_compares_it_in_strips(tmp_path, monkeypatch):
    """GDAL's reference is written with the case, terrio's copy is compared with it tile row by tile row and deleted.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped fixture tables and sub-strip height.
    """
    gdal = pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio")
    gdal.UseExceptions()
    monkeypatch.setitem(perf_matrix.GeoTiff.FIXTURES, "u16_small", ("uint16", 1, 256, "DEFLATE", 2, "cog", "BAND", 128))
    monkeypatch.setattr(perf_matrix.GeoTiffLarge, "FIXTURES", {"tiny": ("u16_small", 2)})
    monkeypatch.setattr(perf_matrix.GeoTiffLarge, "SUB", 100)  # sub-strips that do not divide a tile row
    perf_matrix.GeoTiffLarge.make(tmp_path)
    src = str(tmp_path / "tiny.tif")
    meta = perf_matrix.GeoTiffLarge.meta(tmp_path / "tiny.tif", "translate")
    results = {}
    for tool in ("gdal", "terrio"):
        open_, items, check, _ = perf_matrix.GeoTiffLarge.reader(tool, "translate", meta)
        results[tool] = check(items[0](open_(src)))
    assert results["gdal"] == (0, 512 * 512) and Path(meta["ref"]).exists()
    _, n, pending = results["terrio"]  # compared by the runner, outside the worker's cap
    c = perf_matrix.GeoTiffLarge.compare_output(pending["pending"], meta)
    assert (n, c["n"], c["differing"], c["mismatch"]) == (512 * 512, 512 * 512, 0, None)
    assert list(Path(meta["out"]).iterdir()) == []  # terrio's copy is gone; the reference is beside the fixture
    written = []  # a later case (another source, another run) reuses the reference
    monkeypatch.setattr(perf_matrix, "_spawned", lambda *a: written.append(a))
    assert perf_matrix.GeoTiffLarge.meta(tmp_path / "tiny.tif", "translate")["ref"] == meta["ref"] and written == []
    edited = tmp_path / "edited.tif"
    gdal.Translate(str(edited), meta["ref"])
    ds = gdal.Open(str(edited), gdal.GA_Update)
    ds.GetRasterBand(1).WriteArray(ds.GetRasterBand(1).ReadAsArray(300, 450, 1, 1) + 7, 300, 450)
    ds = None
    c = perf_matrix.GeoTiffLarge.compare(edited, Path(meta["ref"]))
    assert (c["differing"], c["max_diff"]) == (1, 7.0)
    retyped = tmp_path / "retyped.tif"
    gdal.Translate(str(retyped), meta["ref"], outputType=gdal.GDT_Float32)
    c = perf_matrix.GeoTiffLarge.compare(retyped, Path(meta["ref"]))
    assert "type Float32" in c["mismatch"] and c["n"] == 0  # no pixel loop over another type
    # Another GDAL writes a new reference, published whole, beside the old one (another run may use it).
    monkeypatch.setattr(gdal, "__version__", "0.0.0")
    monkeypatch.setattr(perf_matrix, "_spawned", lambda fn, src, dst: Path(dst).write_bytes(b"new"))
    new = perf_matrix.GeoTiffLarge.meta(tmp_path / "tiny.tif", "translate")["ref"]
    assert new != meta["ref"] and Path(new).read_bytes() == b"new" and Path(meta["ref"]).exists()
    assert sorted(p.name for p in tmp_path.iterdir() if p.name.startswith((".tiny", "_tiny"))) == sorted([Path(new).name, Path(meta["ref"]).name])


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="local byte counts need /proc/self/io")
def test_an_access_without_remote_reads_is_not_run_over_http_or_s3(tmp_path, monkeypatch):
    def broken_meta(_path, _access):
        raise ValueError("measured")

    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full", "copy"], NO_REMOTE={"copy"}, EXT=".tif", meta=broken_meta,
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    out = tmp_path / "results.jsonl"
    perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                                    base=None, out=out, source=["local", "http", "s3"], allow_battery=False, access=None))
    rows = [json.loads(line) for line in out.read_text().splitlines()][1:]
    assert [(r["access"], r["source"]) for r in rows] == [("full", "local"), ("full", "http"), ("full", "s3"), ("copy", "local")]


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="local byte counts need /proc/self/io")
def test_the_runner_compares_a_pending_output_outside_the_worker(tmp_path, monkeypatch):
    """A worker's pending comparison is made by the runner after the sample and labels the case.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
    """
    sample = {"init_s": 0, "open_s": 0, "read_s": 1.0, "open_bytes": 0, "read_bytes": 0, "rss_mb": 1, "n": 4, "digest": None}
    blank = {"tol": 0, "n": 0, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "sum_diff": 0.0, "mismatch": None}

    def fake_run(cmd, **kw):
        assert kw["env"]["GDAL_CACHEMAX"] == "512" and kw["env"]["TERRIO_CACHEMAX"] == str(512 << 20)  # one budget
        spec = json.loads(cmd[-1])
        r = {**sample, "sum": 0, **({"compare": {**blank, "pending": "terrio-1.tif"}} if spec["tool"] == "terrio" and spec["access"] == "copy" else {})}
        return SimpleNamespace(returncode=0, stdout=json.dumps(r), stderr="")

    compared = []
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["copy", "full"], OUTPUT_ACCESS={"copy"}, EXT=".tif",
                           meta=lambda *_: {"need_bytes": 1, "ref": "ref.tif"},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"},
                           compare_output=lambda dst, meta: compared.append(dst) or {**blank, "n": 4, "differing": 1, "beyond_tol": 1})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix.subprocess, "run", fake_run)
    monkeypatch.setattr(perf_matrix, "_spawned", lambda fn, *a, **_: fn(*a))
    warmed = []  # each local sample of a copy, and a read after it, start with the fixture in the page cache
    monkeypatch.setattr(perf_matrix, "rewarm", warmed.append)
    out = tmp_path / "results.jsonl"
    perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                                    base=None, out=out, source=["local"], allow_battery=False, access=None, timeout=10))
    row = json.loads(out.read_text().splitlines()[1])
    assert compared == ["terrio-1.tif"] and warmed == [tmp_path / "a.tif"] * 3  # each copy sample, then the read case
    assert row["values"] == "DIFFER: 1 of 4 values beyond 0 (max 0)"


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="local byte counts need /proc/self/io")
@pytest.mark.parametrize("expired,error", [(True, "comparison: timeout: over 900 s"),
                                           (False, "comparison: TimeoutError: reference read failed")])
def test_a_comparison_s_own_timeout_error_is_not_taken_for_its_wait_s(tmp_path, monkeypatch, expired, error):
    """Only `_spawned`'s expired wait is reported as the comparison's timeout; the comparison's own error keeps its message.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
        expired: Whether the wait expires, or the comparison raises a `TimeoutError` of its own.
        error: The terrio sample's error.
    """
    sample = {"init_s": 0, "open_s": 0, "read_s": 1.0, "open_bytes": 0, "read_bytes": 0, "rss_mb": 1, "n": 4, "digest": None, "sum": 0}

    def compare_output(_dst, _meta):
        raise TimeoutError("reference read failed")

    def spawned(fn, *a, timeout):
        if expired:
            raise perf_matrix.SpawnTimeout(f"over {timeout:g} s")
        return fn(*a)

    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["copy"], OUTPUT_ACCESS={"copy"}, EXT=".tif",
                           meta=lambda *_: {"need_bytes": 1}, compare_output=compare_output,
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix, "rewarm", lambda _: None)
    monkeypatch.setattr(perf_matrix.subprocess, "run", lambda cmd, **_: SimpleNamespace(
        returncode=0, stdout=json.dumps({**sample, "compare": {"pending": "terrio-1.tif"}}), stderr=""))
    monkeypatch.setattr(perf_matrix, "_spawned", spawned)
    out = tmp_path / "results.jsonl"
    perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                                    base=None, out=out, source=["local"], allow_battery=False, access=None, timeout=10,
                                    tools=["terrio"]))
    assert json.loads(out.read_text().splitlines()[1])["terrio_error"] == error


def test_a_reference_compared_case_reports_the_tool_that_succeeded(monkeypatch):
    """With a reference written apart from GDAL's samples, terrio's time, peak and verdict stand without GDAL's.

    Args:
        monkeypatch: Scoped format table.
    """
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", SimpleNamespace(OUTPUT_ACCESS={"copy"}))
    blank = {"tol": 0, "n": 4, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "sum_diff": 0.0, "mismatch": None}
    terrio = {**_sample(2), "sum": 0, "n": 4, "compare": blank}
    row = summarize({**_row(terrio=[terrio], gdal_error="SIGKILL under --memory-max 256 MiB"), "format": "fake", "access": "copy"})
    assert row["values"] == "exact" and "time_ratio" not in row
    line = perf_matrix.fmt_row(row)
    assert "terrio 2000.0 ms rss 1 MB | exact |  error: gdal SIGKILL under --memory-max 256 MiB" in line
    gdal_only = summarize({**_row(gdal=[_sample(1)], terrio_error="ResourceLimitError"), "format": "fake", "access": "copy"})
    # A later terrio sample that failed keeps the verdict of the ones compared.
    late = summarize({**_row(terrio=[{**terrio, "compare": {**blank, "differing": 2, "beyond_tol": 2, "max_diff": 1.0}}],
                             terrio_error="SIGKILL under --memory-max 256 MiB", gdal=[_sample(1)]), "format": "fake", "access": "copy"})
    assert late["values"] == "DIFFER: 2 of 4 values beyond 0 (max 1)"
    assert "values" not in gdal_only and "gdal 1000.0 ms rss 1 MB |  error: terrio ResourceLimitError" in perf_matrix.fmt_row(gdal_only)
    differ = summarize({**_row(terrio=[{**terrio, "compare": {**blank, "differing": 1, "beyond_tol": 1, "max_diff": 3.0}}],
                                gdal_error="SIGKILL under --memory-max 256 MiB"), "format": "fake", "access": "copy"})
    assert "values differ from GDAL (not ranked): 1\n  u8_none/copy/local (no time ratio): DIFFER: 1 of 4" in report([differ, row])
    # Another format's failed case keeps its one-line error.
    other = summarize(_row(terrio=[_sample(2)], gdal_error="exit 1"))
    assert perf_matrix.fmt_row(other).endswith("error: gdal exit 1")


def test_a_spawned_function_past_its_timeout_is_killed():
    t0 = time.perf_counter()
    with pytest.raises(perf_matrix.SpawnTimeout, match="over 0.5 s") as exc:
        perf_matrix._spawned(time.sleep, 60, timeout=0.5)
    assert isinstance(exc.value, TimeoutError)  # the builtin, on Python 3.10 too
    assert time.perf_counter() - t0 < 30  # not the 60 s sleep


def test_memory_max_is_refused_for_formats_that_compare_outputs_in_the_worker(monkeypatch, tmp_path):
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--format", "geotiff-write", "--dir", str(tmp_path), "--memory-max", "256"])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 2


def test_a_failed_samples_outputs_are_cleared_and_the_reference_kept(tmp_path):
    (tmp_path / "gdal-reference.tif").write_bytes(b"ref")
    (tmp_path / "terrio-12.tif").write_bytes(b"partial")
    (tmp_path / "warm-3.tif").write_bytes(b"warm")
    (tmp_path / "gdal-9.zarr").mkdir()
    perf_matrix._clear_outputs({"out": str(tmp_path)})
    perf_matrix._clear_outputs({"need_bytes": 1})  # a read case: nothing to clear
    assert [p.name for p in tmp_path.iterdir()] == ["gdal-reference.tif"]


@pytest.mark.parametrize("failure", ["empty", "json", "accounting"])
def test_bad_worker_samples_do_not_abort_remaining_cases(tmp_path, monkeypatch, failure):
    """Record malformed output and unsettled accounting as unranked case errors.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
        failure: Worker failure to simulate.
    """
    fake = SimpleNamespace(FIXTURES={"a": None, "b": None}, ACCESS=["full"], EXT=".parquet",
                           meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "point", "layout": "arrow"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix.subprocess, "run", lambda *_a, **_k: SimpleNamespace(
        returncode=0, stdout="" if failure == "empty" else "not JSON", stderr=""))

    def settled():
        """Return completed accounting or simulate a timeout.

        Returns:
            Empty request accounting.

        Raises:
            TimeoutError: When handlers have not settled.
        """
        if failure == "accounting":
            raise TimeoutError("unsettled")
        return []

    monkeypatch.setattr(perf_matrix, "_settled_log", settled)
    out = tmp_path / "results.jsonl"
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None,
                           quick=True, samples=1, base=None, out=out, source=["http"], allow_battery=False,
                           access=None, timeout=1)
    perf_matrix.run(args)
    rows = [json.loads(line) for line in out.read_text().splitlines()][1:]
    assert [row["fixture"] for row in rows] == ["a", "b"]
    assert all("terrio_error" in row and "gdal_error" in row and "time_ratio" not in row for row in rows)


@pytest.mark.parametrize("platform", ["linux", "darwin", "proc"])
def test_worker_records_time_and_platform_rss_before_validation(monkeypatch, tmp_path, platform):
    """Keep validation outside measurements, prefer `VmHWM` and normalize both `ru_maxrss` units.

    Args:
        monkeypatch: Scoped dependency replacements.
        tmp_path: Where the /proc status file is, or is absent.
        platform: Platform whose `ru_maxrss` units are returned, or `proc`: Linux's `VmHWM`.
    """
    clock = [0]

    def open_(path):
        """Advance the simulated open time.

        Args:
            path: Dataset path.

        Returns:
            The opened path.
        """
        clock[0] += 1
        return path

    def read(_dataset):
        """Advance the simulated read time.

        Args:
            _dataset: Open dataset.

        Returns:
            A result for subsequent validation.
        """
        clock[0] += 2
        return 1

    def check(_result):
        """Simulate expensive validation.

        Args:
            _result: Read result.

        Returns:
            Its sum and count.
        """
        clock[0] += 100
        return 1.0, 1

    def reader(_tool, _access, _meta):
        """Include backend construction in initialization time.

        Args:
            _tool: Reader backend.
            _access: Read pattern.
            _meta: Fixture metadata.

        Returns:
            Reader operations and validation.
        """
        clock[0] += 4
        return open_, [read], check, (open_, read)

    fake = SimpleNamespace(EXT=".tif", reader=reader)
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix.time, "perf_counter", lambda: clock[0])
    monkeypatch.setattr(perf_matrix, "_rchar", lambda local: pytest.fail("HTTP must not use local counters") if local else 0)
    monkeypatch.setattr(perf_matrix.resource, "getrusage", lambda _: SimpleNamespace(ru_maxrss=clock[0] * (1024**2 if platform == "darwin" else 1024)))
    monkeypatch.setattr(perf_matrix.sys, "platform", platform)
    status = tmp_path / "status"  # absent: the `ru_maxrss` fallback
    if platform == "proc":
        status.write_text("VmRSS:\t    2048 kB\nVmHWM:\t   30720 kB\n")  # not `ru_maxrss`'s 10 MiB
    monkeypatch.setattr(perf_matrix, "PROC_STATUS", status)
    result = perf_matrix.worker({"format": "fake", "tool": "terrio", "src": "http://localhost/file.tif", "access": "full", "meta": {}})
    assert (result["init_s"], result["open_s"], result["read_s"], result["rss_mb"]) == (7, 1, 2, 30 if platform == "proc" else 10)
    assert (result["open_bytes"], result["read_bytes"]) == (0, 0)


@pytest.mark.skipif(not perf_matrix.PROC_STATUS.exists(), reason="VmHWM needs Linux's /proc")
def test_peak_rss_is_the_workers_own_not_the_runners():
    """A runner that allocated 400 MiB launches a worker as `run` does: the worker's `ru_maxrss`
    carries the runner's peak, its `peak_rss_mb` does not."""
    worker = "import resource, perf_matrix; print(perf_matrix.peak_rss_mb(), resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024)"
    runner = (
        "import subprocess, sys; held = b'x' * (400 << 20); "
        f"print(subprocess.run([sys.executable, '-c', {worker!r}], capture_output=True, text=True, check=True).stdout)"
    )
    env = {**os.environ, "PYTHONPATH": os.pathsep.join(filter(None, [str(Path(perf_matrix.__file__).parent), os.environ.get("PYTHONPATH")]))}
    out = subprocess.run([sys.executable, "-c", runner], env=env, capture_output=True, text=True, check=True).stdout
    peak, maxrss = map(float, out.split())
    assert maxrss >= 400  # the runner's peak, which `ru_maxrss` reported as the worker's
    assert peak < 100


def test_unsettled_http_accounting_fails_instead_of_returning_a_partial_log(monkeypatch):
    """Refuse a sample whose request accounting has not settled before timeout.

    Args:
        monkeypatch: Scoped dependency replacements.
    """
    monkeypatch.setattr(perf_matrix, "_busy", 1)
    monkeypatch.setattr(perf_matrix._lock, "wait_for", lambda *_args, **_kwargs: False)
    with pytest.raises(TimeoutError, match="HTTP handlers did not finish accounting"):
        perf_matrix._settled_log()


def test_interrupted_geoparquet_source_is_not_published_or_reused(tmp_path, monkeypatch):
    """Publish a FlatGeobuf source only after all its features are written.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped dependency replacements.
    """
    ogr = pytest.importorskip("osgeo.ogr")
    gdal = pytest.importorskip("osgeo.gdal")
    if ogr.GetDriverByName("FlatGeobuf") is None:
        pytest.skip("FlatGeobuf driver is required")
    fixtures = {name: (kind, 2, 2, "ZSTD", "WKB", False, False) for name, kind in
                [("poly", "polygon"), ("point", "point"), ("line", "line")]}
    monkeypatch.setattr(perf_matrix.GeoParquet, "FIXTURES", fixtures)
    original = ogr.Feature
    count = [0]

    def interrupted(definition):
        """Interrupt source generation after its first feature.

        Args:
            definition: Layer feature definition.

        Returns:
            A real feature before the simulated interruption.

        Raises:
            RuntimeError: On the second feature.
        """
        count[0] += 1
        if count[0] == 2:
            raise RuntimeError("interrupted source")
        return original(definition)

    monkeypatch.setattr(ogr, "Feature", interrupted)
    with pytest.raises(RuntimeError, match="interrupted source"):
        perf_matrix.GeoParquet.make(tmp_path)
    assert not (tmp_path / "_src_polygon.fgb").exists()
    monkeypatch.setattr(ogr, "Feature", original)

    def stop_after_sources(*_args, **_kwargs):
        """Stop before Parquet fixture creation to keep the regression focused.

        Args:
            *_args: Translation arguments.
            **_kwargs: Translation options.

        Raises:
            RuntimeError: After source generation has completed.
        """
        raise RuntimeError("sources complete")

    monkeypatch.setattr(gdal, "VectorTranslate", stop_after_sources)
    with pytest.raises(RuntimeError, match="sources complete"):
        perf_matrix.GeoParquet.make(tmp_path)
    for kind in ("polygon", "point", "line"):
        source = ogr.Open(str(tmp_path / f"_src_{kind}.fgb"))
        assert source.GetLayer(0).GetFeatureCount() == 2


def test_a_base_build_gets_its_own_ratio_and_values_check():
    """Validate base timings only when all samples have matching checksums."""
    row = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)], base=[_sample(4)]))
    assert (row["time_ratio"], row["base_ratio"], row["values"]) == (2, 0.5, "checksum_match")
    assert "faster by 10% or more: 1" in report([row])
    # The base's values are checked too.
    assert summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)], base=[_sample(4, n=5)]))["values"].startswith("DIFFER: base")


def test_a_case_the_base_failed_is_reported_as_fixed_and_the_reverse_as_broken():
    """Report successful comparisons separately from fixed and broken cases."""
    fixed = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)], base=[], base_error="timeout: over 120 s"))
    assert fixed["time_ratio"] == 2 and "base_ratio" not in fixed and fixed["values"] == "checksum_match"
    broken = summarize({**_row(terrio=[], gdal=[_sample(1)], base=[_sample(3)], terrio_error="exit 1"), "fixture": "f32_none"})
    assert "time_ratio" not in broken
    text = report([fixed, broken])
    assert "the base failed, this build succeeds: 1\n  u8_none" in text and "timeout: over 120 s" in text
    assert "this build fails, the base succeeded: 1\n  f32_none" in text


def test_run_rejects_abbreviated_workflow_reserved_options(tmp_path, monkeypatch):
    """Prevent abbreviated options from overriding the workflow's format.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped argument replacements.
    """
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--dir", str(tmp_path),
                                      "--format", "geotiff", "--for", "zarr"])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 2
    assert not (tmp_path / "zarr").exists()


def test_base_import_must_be_inside_the_requested_directory(tmp_path, monkeypatch):
    """Reject an installed package whose directory merely shares the base prefix.

    Args:
        tmp_path: Isolated build directory.
        monkeypatch: Scoped dependency replacements.
    """
    fake = SimpleNamespace(FIXTURES={"fixture": None}, ACCESS=[])
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    wrong_file = tmp_path / "build-other" / "terrio" / "__init__.py"
    monkeypatch.setattr(perf_matrix.subprocess, "run", lambda *_a, **_k: SimpleNamespace(
        stdout=json.dumps([str(wrong_file), "0.9.0"])))
    monkeypatch.setattr(perf_matrix, "report", lambda _: "empty")
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None,
                           quick=True, samples=1, base=tmp_path / "build", out=tmp_path / "results.jsonl",
                           source=["http"], allow_battery=False, access=None)
    with pytest.raises(SystemExit, match="terrio is imported from"):
        perf_matrix.run(args)


@pytest.mark.parametrize("directory", [False, True])
@pytest.mark.parametrize("interrupted", [False, True])
def test_fixture_publishers_preserve_a_concurrent_completed_winner(tmp_path, directory, interrupted):
    """Keep one writer's staging and completed fixture independent of another.

    Args:
        tmp_path: Isolated cache directory.
        directory: Whether the fixture is a populated directory.
        interrupted: Whether the first writer fails after the other publishes.
    """
    path = tmp_path / ("fixture.zarr" if directory else "fixture.tif")

    def write(staged, value):
        """Write a tiny file or directory fixture.

        Args:
            staged: Writer-specific staging path.
            value: Fixture contents.
        """
        assert staged.suffix == path.suffix
        if directory:
            staged.mkdir()
            staged = staged / "data"
        staged.write_text(value)

    def first(staged):
        """Overlap a completed publisher with this writer's staging.

        Args:
            staged: First writer's staging path.

        Raises:
            RuntimeError: When interruption is requested.
        """
        write(staged, "first")
        perf_matrix.publish(path, lambda other: write(other, "winner"))
        own = staged / "data" if directory else staged
        assert own.read_text() == "first"
        if interrupted:
            raise RuntimeError("interrupted publisher")

    if interrupted:
        with pytest.raises(RuntimeError, match="interrupted publisher"):
            perf_matrix.publish(path, first)
    else:
        perf_matrix.publish(path, first)
    assert (path / "data" if directory else path).read_text() == "winner"
    assert list(tmp_path.iterdir()) == [path]


def test_a_mismatched_or_unvalidated_base_is_not_reported_as_successful():
    """Require independent GDAL agreement before calling a base build successful."""
    for gdal, extra in [([_sample(1)], {}), ([], {"gdal_error": "failed"})]:
        row = summarize(_row(terrio=[], gdal=gdal, base=[_sample(3, n=5)],
                             terrio_error="failed", **extra))
        assert row.get("base_values_match") is not True
        assert "this build fails, the base succeeded: 0" in report([row])


def test_quick_runs_rotate_tools_between_cases_and_close_the_server(tmp_path, monkeypatch):
    """Avoid fixed first-tool bias and release the HTTP listener on return.

    Args:
        tmp_path: Isolated results and base directory.
        monkeypatch: Scoped dependency replacements.
    """
    fake = SimpleNamespace(FIXTURES={"a": None, "b": None}, ACCESS=["full"], EXT=".tif",
                           meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix, "_settled_log", lambda: [])
    calls, servers = [], []
    server_type = perf_matrix.ThreadingHTTPServer

    def server(*args, **kwargs):
        """Record the actual HTTP listener created for the run.

        Args:
            *args: Server arguments.
            **kwargs: Server options.

        Returns:
            The real server instance.
        """
        instance = server_type(*args, **kwargs)
        servers.append(instance)
        return instance

    def worker(cmd, **_kwargs):
        """Return deterministic validation and worker samples.

        Args:
            cmd: Base validation or worker command.
            **_kwargs: Process options.

        Returns:
            Successful process output.
        """
        if cmd[1] == "-c":
            data = [str(tmp_path / "base" / "terrio" / "__init__.py"), "0.9.0"]
        else:
            calls.append(json.loads(cmd[-1])["tool"])
            data = _sample(1)
        return SimpleNamespace(returncode=0, stdout=json.dumps(data), stderr="")

    monkeypatch.setattr(perf_matrix, "ThreadingHTTPServer", server)
    monkeypatch.setattr(perf_matrix.subprocess, "run", worker)
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None,
                           quick=True, samples=1, base=tmp_path / "base", out=tmp_path / "results.jsonl",
                           source=["http"], allow_battery=False, access=None, timeout=1)
    perf_matrix.run(args)
    assert calls == ["terrio", "gdal", "base", "gdal", "base", "terrio"]
    assert servers[0].socket.fileno() == -1
    assert servers[0].request_queue_size >= 64  # the threaded reads' connections are not dropped


def test_a_fixture_filter_matching_nothing_is_an_error(tmp_path, monkeypatch):
    """Reject a typo instead of publishing a successful empty benchmark.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped format replacement.
    """
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", SimpleNamespace(FIXTURES={"actual": None}))
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=["typo"])
    with pytest.raises(SystemExit, match="no fixtures match"):
        perf_matrix.run(args)


def test_every_path_pattern_names_files_of_the_repository():
    """Keep the path map in step with the sources: a renamed file must not silence a format."""
    import fnmatch
    import subprocess

    root = Path(__file__).resolve().parents[2]
    files = subprocess.run(["git", "ls-files"], cwd=root, capture_output=True, text=True, check=True).stdout.split()
    for pattern in [p for ps in perf_matrix.PATHS.values() for p in ps] + perf_matrix._SHARED:
        assert any(fnmatch.fnmatch(f, pattern) for f in files), pattern


def test_changed_files_choose_the_formats_to_measure():
    """A format's own file picks it; a shared one picks every format; others pick none."""
    # GeoPackage's `where` read goes through `terrio.sql` and the eager vector read.
    assert all("geopackage" in perf_matrix.touched([f]) for f in ("python/src/ops.rs", "crates/terrio/src/drivers/vector/mod.rs"))
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/geoparquet_arrow.rs"]) == ["geoparquet", "geoparquet-real"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/zarr/cube.rs", "README.md"]) == ["zarr"]
    assert perf_matrix.touched(["Cargo.lock"]) == ["geotiff", "zarr", "geoparquet", "flatgeobuf", "geopackage", "shapefile", "geojson",
                                                   "geojsonseq", "csv", "geotiff-write", "zarr-write", "zarr-convert",
                                                   "geoparquet-write", "flatgeobuf-write", "geopackage-write", "rasterize", "zonal", "warp", "terrain", "vectorize", "vector-ops",
                                                   "cli", "cli-vector", "mcp", "mcp-vector", "geotiff-real", "geoparquet-real", "osm", "geopackage-tiles", "warped-vrt", "xarray-reproject", "stac-cube", "grib",
                                                   "netcdf", "hdf5", "jpeg2000"]
    assert perf_matrix.touched(["crates/terrio/src/stream/sqlite.rs"]) == ["geoparquet", "flatgeobuf", "geopackage", "shapefile", "geojson",
                                                                         "geojsonseq", "csv", "cli-vector", "geoparquet-real"]
    assert perf_matrix.touched(["crates/terrio/src/stream/mod.rs"]) == ["geoparquet", "flatgeobuf", "geopackage", "shapefile", "geojson",
                                                                      "geojsonseq", "csv", "cli-vector", "geoparquet-real", "osm"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/osm_pbf.rs"]) == ["osm"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/csv.rs"]) == ["csv"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/wkt.rs"]) == ["csv"]
    assert "geojson" in perf_matrix.touched(["crates/terrio/src/dataset.rs"])
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/geojson_lists.rs"]) == ["geojson", "geojsonseq"]
    assert perf_matrix.touched(["crates/terrio/src/ops/sql/select.rs"]) == ["geopackage"]
    assert perf_matrix.touched(["python/src/raster.rs"]) == ["geotiff", "zarr", "geotiff-write", "zarr-write", "geotiff-real", "geopackage-tiles",
                                                         "warped-vrt", "stac-cube", "grib", "netcdf", "hdf5", "jpeg2000"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/grib/remote.rs"]) == ["grib"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/jp2.rs"]) == ["grib", "jpeg2000"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/jp2/tile_index.rs"]) == ["grib", "jpeg2000"]
    assert perf_matrix.touched(["crates/terrio/src/cog.rs"]) == ["geotiff", "geotiff-write", "zarr-convert", "cli", "geotiff-real", "warped-vrt", "stac-cube", "grib", "jpeg2000"]
    assert perf_matrix.touched(["crates/terrio/src/geotiff.rs"]) == ["geotiff", "cli", "geotiff-real", "warped-vrt", "grib", "jpeg2000"]
    assert perf_matrix.touched(["crates/terrio/src/formats.rs"]) == ["grib", "netcdf", "hdf5"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/netcdf.rs"]) == ["netcdf"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/hdf5.rs"]) == ["netcdf", "hdf5"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/hdfeos.rs"]) == ["hdf5"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/cf.rs"]) == ["netcdf"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/gpkg.rs"]) == ["geopackage-tiles"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/webp.rs"]) == ["geotiff", "cli", "geotiff-real", "geopackage-tiles"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/gtiff_write.rs"]) == ["geotiff-write", "zarr-write", "cli"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/zarr.rs"]) == ["zarr", "zarr-write", "zarr-convert"]
    assert perf_matrix.touched(["crates/terrio/src/ops/translate.rs"]) == ["zarr-convert"]
    assert "jpeg2000" in perf_matrix.touched(["crates/terrio/src/drivers/gdal_overview.rs"])
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/geoparquet.rs"]) == ["geoparquet", "geoparquet-write", "geoparquet-real"]
    assert perf_matrix.touched(["python/src/vector.rs"]) == ["flatgeobuf", "shapefile", "geojson", "geojsonseq", "csv", "geoparquet-write", "flatgeobuf-write",
                                                          "geopackage-write", "vectorize", "vector-ops", "osm"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/shapefile_codepages.rs"]) == ["shapefile"]
    assert perf_matrix.touched(["python/src/ops.rs"]) == ["geopackage", "shapefile", "geojson", "geojsonseq", "csv", "geotiff-write", "zarr-write", "zarr-convert",
                                                       "geoparquet-write", "flatgeobuf-write", "geopackage-write", "rasterize", "warp", "vectorize",
                                                       "vector-ops", "osm", "xarray-reproject"]
    assert perf_matrix.touched(["crates/terrio-crs/src/bodies.rs"]) == ["warp", "vector-ops", "warped-vrt", "xarray-reproject"]
    assert perf_matrix.touched(["crates/terrio/src/ops/warp/window.rs"]) == ["warp", "warped-vrt", "xarray-reproject"]
    assert perf_matrix.touched(["python/python/terrio/xarray/_accessor.py"]) == ["xarray-reproject", "stac-cube"]
    assert perf_matrix.touched(["crates/terrio/src/ops/dem.rs", "crates/terrio/src/ops/calc/eval.rs"]) == ["terrain"]
    assert perf_matrix.touched(["crates/terrio/src/ops/contour.rs", "python/src/analysis.rs"]) == ["zonal", "vectorize", "vector-ops"]
    assert perf_matrix.touched(["crates/terrio/src/ops/vector_clip.rs"]) == ["vector-ops"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/flatgeobuf.rs", "docs/benchmarks.md"]) == ["flatgeobuf", "flatgeobuf-write", "vector-ops", "cli-vector"]
    assert perf_matrix.touched(["crates/terrio/src/drivers/vector/geopackage/spilled.rs"]) == ["geopackage-write", "cli-vector"]
    assert perf_matrix.touched(["docs/benchmarks.md"]) == []
    assert perf_matrix.touched(["python/src/cli.rs"]) == ["cli", "cli-vector", "mcp", "mcp-vector"]
    assert perf_matrix.touched(["crates/terrio-cli/src/cmd/translate.rs"]) == ["cli"]
    assert perf_matrix.touched(["crates/terrio/src/info.rs"]) == ["cli"]
    assert perf_matrix.touched(["crates/terrio-cli/src/mcp.rs"]) == ["mcp", "mcp-vector"]


@pytest.mark.parametrize("option,value", [("samples", "0"), ("threads", "-1"),
                                         ("timeout", "0"), ("timeout", "nan"), ("timeout", "inf"),
                                         ("bandwidth-mbps", "0"), ("bandwidth-mbps", "-5"), ("bandwidth-mbps", "nan"),
                                         ("memory-max", "0"), ("memory-max", "nan")])
def test_run_rejects_invalid_measurement_limits(tmp_path, monkeypatch, option, value):
    """Reject invalid limits before creating fixtures or launching workers.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped argument replacement.
        option: Measurement limit to validate.
        value: Invalid command line value.
    """
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--dir", str(tmp_path),
                                      f"--{option}", value])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 2
    assert not (tmp_path / "geotiff").exists()


@pytest.mark.parametrize("value", ["0", "nan"])
def test_counts_rejects_an_invalid_timeout(tmp_path, monkeypatch, value):
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "counts", "--dir", str(tmp_path), "--out", str(tmp_path / "c"), "--timeout", value])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 2 and not (tmp_path / "c").exists()


def test_counts_refuses_an_existing_out_directory(tmp_path, monkeypatch, capsys):
    (tmp_path / "c").mkdir()
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "counts", "--dir", str(tmp_path), "--out", str(tmp_path / "c")])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 2 and "exists: choose another --out" in capsys.readouterr().err


def test_counts_exits_1_when_no_case_was_compared(tmp_path, monkeypatch):
    failed = summarize({**_row(terrio=[_sample(2)], base_error="exit 2"), "source": "http"})
    monkeypatch.setattr(perf_matrix, "counts", lambda _: [failed])
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "counts", "--dir", str(tmp_path), "--out", str(tmp_path / "c"), "--base", str(tmp_path)])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 1


def test_counts_lists_a_case_that_wrote_no_row_as_not_compared(tmp_path, monkeypatch):
    # `run` writes no row for a read the fixture lacks (an overview of a file without levels)
    monkeypatch.setattr(perf_matrix, "COUNT_CASES", [("geotiff", "u8_none", ["window", "overview"])])

    def fake_run(a):
        a.out.write_text(json.dumps({"machine": {}}) + "\n" + json.dumps(summarize({**_row(terrio=[_sample(2)]), "source": "http"})) + "\n")

    monkeypatch.setattr(perf_matrix, "run", fake_run)
    rows = perf_matrix.counts(SimpleNamespace(out=tmp_path, dir=tmp_path, timeout=60, base=None))
    assert [(r["access"], "meta_error" in r) for r in rows] == [("window", False), ("overview", True)]
    assert "geotiff u8_none overview http: meta not run" in perf_matrix.counts_report(rows)


def test_operations_refuse_an_http_source(tmp_path, monkeypatch):
    """Operations run from a local path only, so `--source http` is refused before any work."""
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--format", "warp", "--dir", str(tmp_path), "--source", "http"])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 2
    assert not (tmp_path / "geotiff").exists()


def test_writes_refuse_an_http_source(tmp_path, monkeypatch):
    """Writes read their source from a local path only, so `--source http` is refused before any work."""
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--format", "geotiff-write", "--dir", str(tmp_path), "--source", "http"])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 2


def _run_perf_matrix_comment_step(tmp_path, formats, args="--quick"):
    """Run the perf-matrix workflow's comment step against a stubbed `gh` CLI.

    Args:
        tmp_path: Isolated workflow workspace containing an `out/` directory.
        formats: Space-separated format names passed in `FORMATS`.
        args: Extra arguments passed in `ARGS`.

    Returns:
        Posted comment bodies in the order `gh pr comment` received them.
    """
    import textwrap

    root = Path(__file__).resolve().parents[2]
    workflow = (root / ".github/workflows/perf-matrix.yml").read_text()
    comment_job = workflow.split("\n  comment:\n", 1)[1]
    assert comment_job.count("        run: |\n") == 1
    script = textwrap.dedent(comment_job.split("        run: |\n", 1)[1])
    posted_dir = tmp_path / "posted"
    posted_dir.mkdir(exist_ok=True)
    cli = tmp_path / "gh"
    cli.write_text(
        "#!/bin/sh\n"
        "set -e\n"
        'while [ "$#" -gt 0 ] && [ "$1" != "--body-file" ]; do shift; done\n'
        'shift\n'
        'n=$(ls -1 posted 2>/dev/null | wc -l)\n'
        'cp "$1" "$(printf \'posted/%03d.md\' $((n + 1)))"\n'
    )
    cli.chmod(0o755)
    env = {
        **os.environ,
        "PATH": f"{tmp_path}:{os.environ['PATH']}",
        "PR": "1",
        "HEAD_SHA": "a" * 40,
        "BASE_SHA": "b" * 40,
        "FORMATS": formats,
        "ARGS": args,
        "RUN_URL": "https://example.com/run",
    }
    subprocess.run(["bash", "-e", "-c", script], cwd=tmp_path, env=env, check=True)
    return [p.read_text(encoding="utf-8") for p in sorted(posted_dir.glob("*.md"))]


def test_posted_artifact_markdown_cannot_close_its_text_fence(tmp_path):
    """Execute the posting step with a PR artifact containing Markdown delimiters.

    Args:
        tmp_path: Isolated workflow workspace with a local GitHub CLI stub.
    """
    (tmp_path / "out").mkdir()
    artifact = "```\n[untrusted](https://example.com)\n````````\n"
    (tmp_path / "out/geotiff.txt").write_text(artifact)
    posts = _run_perf_matrix_comment_step(tmp_path, "geotiff")
    assert len(posts) == 1
    assert "(1/1)" not in posts[0]
    fence = "`" * 9
    assert f"{fence}text\n{artifact}{fence}\n" in posts[0]


def test_comment_splits_large_multi_format_reports_without_dropping_formats(tmp_path):
    """Split multi-format output across comments under 60,000 chars so every format is posted.

    Args:
        tmp_path: Isolated workflow workspace with a local GitHub CLI stub.
    """
    (tmp_path / "out").mkdir()
    formats = ["geotiff", "zarr", "geoparquet", "flatgeobuf"]
    for f in formats:
        body = "".join(f"{f} line {i:04d} " + "x" * 80 + "\n" for i in range(260))
        (tmp_path / "out" / f"{f}.txt").write_text(body)
    posts = _run_perf_matrix_comment_step(tmp_path, " ".join(formats))
    assert len(posts) >= 2
    for i, post in enumerate(posts, 1):
        assert len(post) <= 60_000
        assert f"({i}/{len(posts)})" in post
    combined = "\n".join(posts)
    for f in formats:
        assert f"\n#### {f}\n\n```text\n{f} line 0000 " in combined
        assert f"{f} line 0259 " in combined


def test_comment_truncates_oversized_format_and_keeps_fence_closed(tmp_path):
    """Cap oversized or adversarial artifacts cleanly inside their fence without dropping others.

    Args:
        tmp_path: Isolated workflow workspace with a local GitHub CLI stub.
    """
    (tmp_path / "out").mkdir()
    huge = "````\n" + "".join(f"err {i:04d} " + "e" * 100 + "\n" for i in range(700))
    (tmp_path / "out/geotiff.txt").write_text(huge)
    (tmp_path / "out/zarr.txt").write_text("zarr ok\n")
    (tmp_path / "out/shapefile.txt").write_text("`" * 65_000)
    posts = _run_perf_matrix_comment_step(tmp_path, "geotiff zarr shapefile flatgeobuf")
    assert len(posts) >= 2
    assert all(len(p) <= 60_000 for p in posts)
    combined = "\n".join(posts)
    assert "`````text\n````\nerr 0000 " in combined
    assert "... [truncated; full report in the perf-matrix-geotiff artifact]\n`````\n" in combined
    assert "\n#### zarr\n\n```text\nzarr ok\n```\n" in combined
    assert "Report omitted: contains an unusually long run of backticks" in combined
    assert "\n#### flatgeobuf\n\nFailed before writing a report: see the run.\n" in combined


def test_perf_matrix_workflow_installs_terrio_runtime_dependencies():
    """Keep every runtime dependency of the wheel in perf-matrix.yml's --no-deps environments."""
    import re
    import tomllib

    root = Path(__file__).resolve().parents[2]
    pyproject = tomllib.loads((root / "python/pyproject.toml").read_text(encoding="utf-8"))
    deps = [re.sub(r"\s+", "", d).lower() for d in pyproject["project"]["dependencies"]]
    workflow = (root / ".github/workflows/perf-matrix.yml").read_text(encoding="utf-8")
    create_args = re.findall(r"^\s*create-args:\s*(.+)$", workflow, flags=re.MULTILINE)
    assert len(create_args) == 2
    assert create_args[0] == create_args[1]
    for line in create_args:
        tokens = {tok.lower() for tok in line.split()}
        for dep in deps:
            assert dep in tokens, f"missing runtime dependency {dep!r} in perf-matrix.yml create-args"


def test_benchmark_request_rejects_a_read_only_collaborator(tmp_path):
    """Check repository permission before preparing any expensive benchmark work.

    Args:
        tmp_path: Isolated request workspace with a GitHub permission response.
    """
    import os
    import subprocess
    import textwrap

    root = Path(__file__).resolve().parents[2]
    workflow = (root / ".github/workflows/perf-matrix.yml").read_text()
    gate, prepare = workflow.split("\n  prepare:", 1)
    assert "concurrency:" not in gate
    assert "    needs: authorize\n" in prepare
    script = textwrap.dedent(gate.split("        run: |\n", 1)[1])
    cli = tmp_path / "gh"
    cli.write_text('#!/bin/sh\ncase "$*" in *collaborators*) echo read ;; *) exit 99 ;; esac\n')
    cli.chmod(0o755)
    env = {**os.environ, "PATH": f"{tmp_path}:{os.environ['PATH']}", "PR": "1",
           "BODY": "/perf-matrix", "REQUESTER": "reader", "GITHUB_REPOSITORY": "test/repo",
           "GITHUB_OUTPUT": str(tmp_path / "outputs")}
    result = subprocess.run(["bash", "-e", "-c", script], cwd=tmp_path, env=env,
                            text=True, capture_output=True)
    assert result.returncode == 1
    assert "Repository write permission is required" in result.stdout
    assert not (tmp_path / "outputs").exists()


def _mem(np, gdal, a, gt=(500000, 10, 0, 5000000, 0, -10), nodata=None):
    """A GDAL in-memory raster of one band, in UTM 31N.

    Args:
        np: The numpy module.
        gdal: GDAL's module.
        a: The band's values.
        gt: The geotransform.
        nodata: The nodata value, if any.

    Returns:
        The dataset.
    """
    ds = gdal.GetDriverByName("MEM").Create("", a.shape[1], a.shape[0], 1, gdal.GetDataTypeByName({"float32": "Float32", "uint8": "Byte"}[a.dtype.name]))
    ds.SetGeoTransform(gt)
    ds.SetProjection("EPSG:32631")
    ds.GetRasterBand(1).WriteArray(a)
    if nodata is not None:
        ds.GetRasterBand(1).SetNoDataValue(nodata)
    return ds


def test_an_operation_output_is_compared_with_gdal_pixel_by_pixel():
    """Count every differing pixel, and put all of them beyond the tolerance on a metadata mismatch."""
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    ref = np.arange(12, dtype="float32").reshape(3, 4)
    ref[0, 0] = np.nan
    g = _mem(np, gdal, ref, nodata=-1.0)

    def out(a, gt=(500000, 10, 0, 5000000, 0, -10), nodata=-1.0):
        return SimpleNamespace(read=lambda: a[None], nodata=nodata, transform=gt, crs_wkt=g.GetProjection())

    same = perf_matrix.compare_raster(out(ref.copy()), g, 0.0)
    assert (same["differing"], same["beyond_tol"], same["n"], same["mismatch"]) == (0, 0, 12, "")
    near = ref.copy()
    near[1, 1] += 0.005
    near[2, 2] += 0.5
    near[0, 0] = 3.0  # a value where GDAL's is NaN differs infinitely
    c = perf_matrix.compare_raster(out(near), g, 1e-2)
    assert (c["differing"], c["beyond_tol"]) == (3, 2) and c["max_diff"] == pytest.approx(0.5)
    # A nodata value is compared as the output's type holds it.
    g.GetRasterBand(1).SetNoDataValue(3.402823466e+38)
    assert not perf_matrix.compare_raster(out(ref.copy(), nodata=float(np.finfo("float32").max)), g, 0.0)["mismatch"]
    g.GetRasterBand(1).SetNoDataValue(-1.0)
    for bad in (out(ref.copy(), nodata=None), out(ref.copy(), nodata=-1.5), out(ref.copy(), gt=(500010, 10, 0, 5000000, 0, -10)),
                out(ref.astype("float64")), out(ref[:2].copy())):
        c = perf_matrix.compare_raster(bad, g, 1.0)
        assert c["mismatch"] and c["beyond_tol"] == 12


class _Layer:
    """A stand-in for a `terrio.Layer`: features as `(value, WKT)`."""

    def __init__(self, rows, crs_wkt, field="DN"):
        self.rows, self.crs_wkt, self.fields = rows, crs_wkt, {field: "Integer"}

    def __len__(self):
        return len(self.rows)

    def columns(self):
        return {f: [v for v, _ in self.rows] for f in self.fields}

    def to_wkb(self):
        from osgeo import ogr

        return [ogr.CreateGeometryFromWkt(w).ExportToWkb() if w else None for _, w in self.rows]


def test_features_match_gdal_whatever_their_order_start_and_direction():
    """Match features by value and vertices, then each value's total area; anything else differs."""
    ogr = pytest.importorskip("osgeo.ogr")
    osr = pytest.importorskip("osgeo.osr")
    ogr.UseExceptions()
    crs = osr.SpatialReference()
    crs.ImportFromEPSG(32631)
    holed = "POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0), (1 1, 2 1, 2 2, 1 2, 1 1), (3 3, 3.5 3, 3.5 3.5, 3 3))"
    rows = [(1, holed), (2, "POLYGON ((4 0, 5 0, 5 1, 4 1, 4 0))")]
    ref = ogr.GetDriverByName("MEM").CreateDataSource("")
    layer = ref.CreateLayer("polygons", crs, ogr.wkbPolygon)
    layer.CreateField(ogr.FieldDefn("DN", ogr.OFTInteger))
    for v, w in rows:
        f = ogr.Feature(layer.GetLayerDefn())
        f.SetField("DN", v)
        f.SetGeometry(ogr.CreateGeometryFromWkt(w))
        layer.CreateFeature(f)
    wkt = crs.ExportToWkt()
    # The other feature first, each ring from another vertex and the other way round, holes swapped.
    same = [(2, "POLYGON ((5 1, 5 0, 4 0, 4 1, 5 1))"),
            (1, "POLYGON ((4 4, 0 4, 0 0, 4 0, 4 4), (3 3, 3.5 3.5, 3.5 3, 3 3), (2 2, 1 2, 1 1, 2 1, 2 2))")]
    c = perf_matrix.compare_features(_Layer(same, wkt), ref, 1e-9)
    assert (c["n"], c["differing"], c["beyond_tol"], c["max_diff"], c["mismatch"]) == (2, 0, 0, 0.0, "")
    # Moved by half a pixel: the same areas, but no match.
    c = perf_matrix.compare_features(_Layer([(2, "POLYGON ((4 0.5, 5 0.5, 5 1.5, 4 1.5, 4 0.5))"), rows[0]], wkt), ref, 1e-9)
    assert (c["differing"], c["beyond_tol"], c["mismatch"]) == (1, 1, ""), c
    # Another value, or the same vertices in another sequence: no match, and a value's total differs.
    for bad, totals in (([(3, rows[1][1]), rows[0]], ("DN 2: total area differs by 1", "DN 3: total area differs by 1")),
                        ([(2, "POLYGON ((4 0, 5 1, 5 0, 4 1, 4 0))"), rows[0]], ("DN 2: total area differs by",))):
        c = perf_matrix.compare_features(_Layer(bad, wkt), ref, 1e-9)
        assert (c["differing"], c["beyond_tol"]) == (1, 2) and c["mismatch"].startswith(totals), c
    c = perf_matrix.compare_features(_Layer(rows[:1], wkt), ref, 1e-9)
    assert c["mismatch"].startswith("features 1 vs 2") and c["beyond_tol"] == 2
    assert "crs" in perf_matrix.compare_features(_Layer(rows, None), ref, 1e-9)["mismatch"]
    assert perf_matrix.compare_features(_Layer(rows, wkt, field="ELEV"), ref, 1e-9)["beyond_tol"] == 2
    # A closed line from another start, and the other way round, matches; its length is compared.
    lines = ogr.GetDriverByName("MEM").CreateDataSource("")
    layer = lines.CreateLayer("contour", crs, ogr.wkbLineString)
    layer.CreateField(ogr.FieldDefn("ID", ogr.OFTInteger))
    layer.CreateField(ogr.FieldDefn("ELEV", ogr.OFTReal))
    f = ogr.Feature(layer.GetLayerDefn())
    f.SetField("ELEV", 200.0)
    f.SetGeometry(ogr.CreateGeometryFromWkt("LINESTRING (0 0, 1 0, 1 1, 0 0)"))
    layer.CreateFeature(f)
    c = perf_matrix.compare_features(_Layer([(200.0, "LINESTRING (1 1, 1 0, 0 0, 1 1)")], wkt, field="ELEV"), lines, 1e-10)
    assert (c["differing"], c["beyond_tol"], c["mismatch"]) == (0, 0, "")
    # A ring through its smallest vertex twice may start at either; an open line may run either way.
    def shapes(w):
        return perf_matrix._shapes([(1, ogr.CreateGeometryFromWkt(w))])[0]

    assert shapes("POLYGON ((0 0, 1 0, 1 1, 0 0, 0 2, 1 2, 0 0))") == shapes("POLYGON ((0 0, 0 2, 1 2, 0 0, 1 0, 1 1, 0 0))")
    assert shapes("LINESTRING (0 0, 1 0, 2 1)") == shapes("LINESTRING (2 1, 1 0, 0 0)") != shapes("LINESTRING (0 0, 2 1, 1 0)")
    assert shapes("LINESTRING (-1 0, 5 5)") != shapes("LINESTRING (-2 0, 5 5)")  # hash(-1.0) == hash(-2.0) in CPython
    # An open line and the closed line through the same vertices differ, and so do a closed line
    # and a polygon of the same ring.
    assert shapes("LINESTRING (0 0, 0 1, 1 1, 1 0)") != shapes("LINESTRING (0 0, 0 1, 1 1, 1 0, 0 0)")
    assert shapes("LINESTRING (0 0, 0 4, 4 4, 4 0, 0 0)") != shapes("POLYGON ((0 0, 0 4, 4 4, 4 0, 0 0))")


def _compare(differing=0, beyond=0, mismatch=""):
    return {"n": 4, "tol": 0.01, "differing": differing, "beyond_tol": beyond, "max_diff": 0.001 * differing, "mismatch": mismatch}


def test_an_operation_is_exact_within_tolerance_or_differs_by_its_pixels():
    """Label operations by their pixel comparison, never as a checksum match."""
    def row(*compares):
        return summarize(_row(terrio=[{**_sample(2, s=c["beyond_tol"]), "compare": c} for c in compares],
                              gdal=[_sample(1, s=0)] * len(compares)))

    exact = row(_compare(), _compare())
    assert exact["values"] == "exact" and "compare" not in exact["terrio"]
    within = row(_compare(), _compare(differing=3))  # the worst sample decides
    assert within["values"] == "within_tol" and within["compare"]["differing"] == 3
    beyond = row(_compare(differing=3, beyond=1))
    assert beyond["values"] == "DIFFER: 1 of 4 values beyond 0.01 (max 0.003)"
    shape = row(_compare(beyond=4, mismatch="shape (1, 2, 2) vs (1, 1, 4)"))
    assert shape["values"] == "DIFFER: shape (1, 2, 2) vs (1, 1, 4)"
    based = summarize(_row(terrio=[{**_sample(2, s=0), "compare": _compare()}], gdal=[_sample(1, s=0)],
                           base=[{**_sample(2, s=0), "compare": _compare(mismatch="CRS differs")}]))
    assert based["values"] == "exact"  # a base build's output does not label terrio's
    text = report([exact, {**within, "access": "aspect"}, {**beyond, "fixture": "f32_none"}])
    worst = text.split("## Worst cases")[1].split("## Geometric")[0]
    assert " exact" in worst and " within_tol" in worst and "f32_none" not in worst
    assert "within tolerance of GDAL's (ranked): 1\n  u8_none/aspect: 3 of 4 values differ, max 0.003 <= 0.01" in text
    assert "values differ from GDAL (not ranked): 1\n  f32_none" in text
    assert "within tolerance" not in report([exact])


@pytest.mark.parametrize("fmt,access", [("warp", "bilinear"), ("warp", "near_t1"), ("terrain", "slope_t1"), ("terrain", "aspect"),
                                        ("terrain", "proximity"), ("terrain", "calc"), ("vectorize", "polygonize"),
                                        ("vectorize", "polygonize8"), ("vectorize", "contour")])
def test_an_operation_runs_in_a_worker_and_matches_gdal(tmp_path, monkeypatch, fmt, access):
    """Run an operation as the runner's worker does, on a small DEM, against GDAL's output.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped environment and case replacements.
        fmt: The operation's format.
        access: The operation.
    """
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio")
    gdal.UseExceptions()
    op = perf_matrix.FORMATS[fmt]
    if access == "near_t1":
        monkeypatch.setitem(op.CASES, access, ("near", 0, 0.0))
    for name in ("RAYON_NUM_THREADS", "GDAL_NUM_THREADS"):
        monkeypatch.setenv(name, "2")
    dem = perf_matrix.terrain(np, 256, 1, "float32")[0]
    gdal.Translate(str(tmp_path / "f32_none.tif"), _mem(np, gdal, dem), format="GTiff")
    gdal.Translate(str(tmp_path / "u8_none.tif"), _mem(np, gdal, perf_matrix.terrain(np, 256, 1, "uint8")[0]), format="GTiff")
    gdal.Translate(str(tmp_path / "u8_classes.tif"), _mem(np, gdal, ((dem + 1000) // 200).astype("uint8")), format="GTiff")
    src = tmp_path / f"{op.CASES[access][0] if fmt in ('terrain', 'vectorize') else 'f32_none'}.tif"
    if fmt in ("terrain", "vectorize"):  # an operation is measured on its own input only
        assert op.meta(tmp_path / f"{next(f for f in op.FIXTURES if f != src.stem)}.tif", access) is None
    warm = _mem(np, gdal, np.ones((64, 64), "float32"), gt=(0, 1, 0, 0, 0, -1))
    warm.SetProjection("")
    gdal.Translate(str(tmp_path / "_warmup.tif"), warm, format="GTiff")
    meta = op.meta(src, access)
    samples = {tool: perf_matrix.worker({"format": fmt, "tool": tool, "src": str(src), "access": access, "meta": meta})
               for tool in ("gdal", "terrio")}
    assert os.environ["RAYON_NUM_THREADS"] == ("1" if access.endswith("_t1") else "2")
    c = samples["terrio"]["compare"]
    assert c["n"] == samples["gdal"]["n"] > 0 and c["beyond_tol"] == 0 and not c["mismatch"], c
    row = summarize({**_row(terrio=[samples["terrio"]], gdal=[samples["gdal"]]), "format": fmt, "access": access})
    assert (row["values"] == "exact") if fmt == "vectorize" else (row["values"] in ("exact", "within_tol"))


def _compared(beyond=0, differing=0, max_diff=0.0, mismatch=None):
    c = {"tol": 24, "n": 100, "differing": differing, "beyond_tol": beyond, "max_diff": max_diff, "sum_diff": 0.0, "mismatch": mismatch}
    return {**_sample(2, s=beyond + bool(mismatch), n=100), "compare": c}


def test_compared_outputs_label_a_case_by_its_worst_sample():
    """Exact, within tolerance or DIFFER, from the worst sample; only the first two are ranked."""
    gdal = [_sample(1, s=0, n=100)]
    exact = summarize(_row(terrio=[_compared(), _compared()], gdal=gdal))
    assert exact["values"] == "exact" and "compare" not in exact["terrio"]
    within = summarize(_row(terrio=[_compared(), _compared(differing=5, max_diff=3)], gdal=gdal))
    assert within["values"] == "within_tol" and within["compare"]["max_diff"] == 3
    beyond = summarize(_row(terrio=[_compared(beyond=2, differing=5, max_diff=30)], gdal=gdal))
    assert beyond["values"] == "DIFFER: 2 of 100 values beyond 24 (max 30)"
    meta = summarize(_row(terrio=[_compared(differing=9, max_diff=9), _compared(mismatch="CRS differs")], gdal=gdal))
    assert meta["values"] == "DIFFER: CRS differs"
    based = summarize(_row(terrio=[_compared()], gdal=gdal, base=[{**_compared(mismatch="CRS differs"), "sum": 0}]))
    assert based["values"] == "exact"  # a base build's output does not label terrio's
    assert "base_ratio" not in based  # nor is a base whose output differs ranked against
    assert "base_ratio" in summarize(_row(terrio=[_compared()], gdal=gdal, base=[{**_compared(), "sum": 0}]))
    text = report([exact, {**within, "fixture": "f32_none"}, {**beyond, "fixture": "u8_rgb_jpeg"}])
    worst = text.split("## Worst cases")[1].split("## Geometric")[0]
    assert "u8_none" in worst and "f32_none" in worst and "within_tol" in worst and "u8_rgb_jpeg" not in worst
    assert "values differ from GDAL (not ranked): 1\n  u8_rgb_jpeg" in text


def test_worker_keeps_the_worst_comparison_of_its_items(monkeypatch):
    results = iter([(0, 10, {"mismatch": None, "beyond_tol": 0, "differing": 1, "max_diff": 1}),
                    (1, 10, {"mismatch": None, "beyond_tol": 1, "differing": 1, "max_diff": 30})])
    fake = SimpleNamespace(EXT=".tif", reader=lambda *_: (str, [len, len], lambda _: next(results), (str, len)))
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    result = perf_matrix.worker({"format": "fake", "tool": "terrio", "src": "http://localhost/f.tif", "access": "full", "meta": {}})
    assert (result["sum"], result["n"], result["compare"]["max_diff"]) == (1, 20, 30)


def test_worker_hashes_no_digest_for_compared_outputs(monkeypatch, tmp_path):
    """A write's or an operation's output is compared by `check`: the worker hashes no values.

    Args:
        monkeypatch: Scoped format replacement.
        tmp_path: Where the fake write puts its file.
    """
    written = tmp_path / "out.tif"
    compare = {"mismatch": None, "beyond_tol": 0, "differing": 0, "max_diff": 0}
    fake = SimpleNamespace(EXT=".tif", COMPARES_OUTPUT=True,
                           reader=lambda *_: (str, [lambda _: written], lambda _: (0, 10, compare), (str, len)))
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    for tool in ("terrio", "gdal"):
        result = perf_matrix.worker({"format": "fake", "tool": tool, "src": "http://localhost/f.tif", "access": "cog", "meta": {}})
        assert result["digest"] is None and result["compare"] == compare


def test_write_comparison_reads_every_level_and_reports_what_differs(tmp_path):
    """Exact copies, one changed pixel, a tolerance, a color interpretation and an overview count."""
    gdal = pytest.importorskip("osgeo.gdal")
    np = pytest.importorskip("numpy")
    gdal.UseExceptions()

    def write(name, data, overviews=(2,), interp=None):
        ds = gdal.GetDriverByName("GTiff").Create(str(tmp_path / name), 64, 64, 1, gdal.GDT_Float32)
        ds.SetGeoTransform((0, 1, 0, 0, 0, -1))
        ds.SetProjection("EPSG:32631")
        ds.GetRasterBand(1).WriteArray(data)
        if interp is not None:
            ds.GetRasterBand(1).SetColorInterpretation(interp)
        if overviews:
            ds.BuildOverviews("NEAREST", list(overviews))
        ds = None
        return tmp_path / name

    data = np.arange(64 * 64, dtype="float32").reshape(64, 64)
    data[0, 0] = np.nan
    ref = write("ref.tif", data)
    same = perf_matrix.GeoTiffWrite.compare(write("same.tif", data), ref, 0)
    assert same["mismatch"] is None and same["differing"] == 0 and same["n"] == 64 * 64 + 32 * 32
    changed = data.copy()
    changed[10, 10] += 3  # also at (5, 5) of the overview, decimated by nearest
    off = perf_matrix.GeoTiffWrite.compare(write("off.tif", changed), ref, 0)
    assert (off["differing"], off["beyond_tol"], off["max_diff"]) == (2, 2, 3)
    assert perf_matrix.GeoTiffWrite.compare(tmp_path / "off.tif", ref, 3)["beyond_tol"] == 0
    nan = data.copy()
    nan[1, 1] = np.nan
    assert perf_matrix.GeoTiffWrite.compare(write("nan.tif", nan, ()), write("ref1.tif", data, ()), 0)["max_diff"] == np.inf
    infinite = data.copy()
    infinite[2, 2], infinite[3, 3] = np.inf, -np.inf  # equal infinities agree
    assert perf_matrix.GeoTiffWrite.compare(write("inf.tif", infinite, ()), write("inf1.tif", infinite, ()), 0)["differing"] == 0
    interp = perf_matrix.GeoTiffWrite.compare(write("interp.tif", data, interp=gdal.GCI_RedBand), ref, 0)
    assert interp["mismatch"] == "band 1 color interpretation Red vs GDAL's Gray" and interp["n"] == 64 * 64 + 32 * 32
    levels = perf_matrix.GeoTiffWrite.compare(write("levels.tif", data, (2, 4)), ref, 0)
    assert levels["mismatch"].startswith("band 1 overview sizes") and levels["n"] == 0


def test_write_cases_give_both_writers_the_same_options():
    """A COG gets its overviews and block size, a GeoTIFF tiles; RGB JPEG is GeoTIFF only."""
    w = perf_matrix.GeoTiffWrite
    assert w.options("u16_deflate_p2_t256", "cog") == ("COG", {"COMPRESS": "DEFLATE", "INTERLEAVE": "BAND", "PREDICTOR": "2", "BLOCKSIZE": "256",
                                                            "OVERVIEW_RESAMPLING": "AVERAGE", "OVERVIEWS": "IGNORE_EXISTING"})
    assert w.options("u16_deflate_p2_t256", "cog_no_overviews")[1]["OVERVIEWS"] == "NONE"
    assert w.options("u8_rgb_jpeg_rgb_t512", "gtiff") == ("GTiff", {"COMPRESS": "JPEG", "INTERLEAVE": "PIXEL", "PHOTOMETRIC": "RGB", "TILED": "YES",
                                                                 "BLOCKXSIZE": "512", "BLOCKYSIZE": "512"})
    assert w.options("u16_zstd_p2_t512", "gtiff")[1]["ZSTD_LEVEL"] == "1"
    assert w.meta(Path("/nonexistent/u8_rgb_jpeg_rgb_t512.tif"), "cog") is None
    assert all(src in perf_matrix.GeoTiff.FIXTURES and w.axes(name) for name, (src, *_) in w.FIXTURES.items())


def test_cli_info_comparison_names_the_first_field_that_differs(tmp_path):
    """`info` outputs agree on size, geotransform and each band's type and nodata, or name the first difference."""
    gdal = {"size": [4, 2], "geoTransform": [0, 1, 0, 2, 0, -1], "bands": [{"band": 1, "type": "UInt16"}]}
    terrio = {"size": [4, 2], "geo_transform": [0, 1, 0, 2, 0, -1], "bands": [{"band": 1, "data_type": "UInt16", "nodata": None}]}
    ref, out = tmp_path / "gdal.json", tmp_path / "terrio.json"
    ref.write_text(json.dumps(gdal))
    out.write_text(json.dumps(terrio))
    assert perf_matrix.Cli.compare(out, ref) == {"tol": 0, "n": 1, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "mismatch": None}
    out.write_text(json.dumps({**terrio, "bands": [{"band": 1, "data_type": "UInt16", "nodata": 0}]}))
    assert perf_matrix.Cli.compare(out, ref)["mismatch"] == "band 1 nodata 0 vs GDAL's None"
    out.write_text(json.dumps({**terrio, "size": [2, 4]}))
    assert perf_matrix.Cli.compare(out, ref)["mismatch"] == "size [2, 4] vs GDAL's [4, 2]"


def test_cli_runs_each_tool_as_a_process_and_compares_its_output(tmp_path):
    """Both tools' `info` runs as a process; terrio's output equals GDAL's reference; a failure raises."""
    import shutil

    gdal = pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio")
    if not shutil.which(perf_matrix.Cli.program("gdalinfo")):
        pytest.skip("no gdalinfo")
    try:
        perf_matrix.Cli.check_gdal()
    except RuntimeError as exc:
        pytest.skip(str(exc))
    gdal.UseExceptions()
    src = tmp_path / "u16_deflate_p2.tif"
    ds = gdal.GetDriverByName("GTiff").Create(str(src), 8, 4, 1, gdal.GDT_UInt16)
    ds.SetGeoTransform([100, 10, 0, 200, 0, -10])
    ds = None
    meta = perf_matrix.Cli.meta(src, "info")
    assert meta["n"] == 1 and json.loads(Path(meta["ref"]).read_text())["size"] == [8, 4]
    _, items, check, _ = perf_matrix.Cli.reader("terrio", "info", meta)
    out, rss = items[0](str(src))
    beyond, n, c = check((out, rss))
    assert (beyond, n, c["mismatch"]) == (0, 1, None) and not out.exists() and rss > 0
    with pytest.raises(RuntimeError, match="gdalinfo exit"):
        perf_matrix.Cli.command("gdal", ["gdalinfo", "{src}"], str(tmp_path / "missing.tif"))
    with pytest.raises(RuntimeError, match="no-such-program"):
        perf_matrix.Cli.command("gdal", ["no-such-program"], str(src))
    _, _, check, _ = perf_matrix.Cli.reader("terrio", "info", meta)
    with pytest.raises(FileNotFoundError):  # the comparison's error, not the removal's
        check((tmp_path / "never-written.json", 0.0))
    assert perf_matrix.Cli.meta(tmp_path / "other.tif", "info") is None


def test_mcp_runs_a_command_as_a_tool_call_of_a_warm_session(tmp_path):
    """terrio's `info` is a tool call on the session the warm-up started, compared as `cli`'s; an error result raises."""
    gdal = pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio")
    try:
        perf_matrix.Cli.check_gdal()
    except RuntimeError as exc:
        pytest.skip(str(exc))
    gdal.UseExceptions()
    src = tmp_path / "u16_deflate_p2.tif"
    ds = gdal.GetDriverByName("GTiff").Create(str(src), 8, 4, 1, gdal.GDT_UInt16)
    ds.SetGeoTransform([100, 10, 0, 200, 0, -10])
    ds = None
    meta = perf_matrix.Mcp.meta(src, "info")
    _, items, check, (warm_open, warm_read) = perf_matrix.Mcp.reader("terrio", "info", meta)
    warm_read(warm_open(str(src)))
    out, peak = items[0](str(src))
    assert callable(peak) and peak() > 0  # the session ends after the timed call
    beyond, n, c = check((out, peak))
    assert (beyond, n, c["mismatch"]) == (0, 1, None) and not out.exists()
    call, close = perf_matrix.Mcp.session()
    try:
        with pytest.raises(RuntimeError, match="terrio mcp info"):
            call("info", [str(tmp_path / "missing.tif")])
    finally:
        close()


def test_mcp_session_reports_why_the_server_exited_and_closes_once(tmp_path, monkeypatch):
    """A server that exits gives its last line of standard error; a second `close` repeats the first."""
    if sys.version_info < (3, 11):
        pytest.skip("the mcp formats need Python 3.11")
    fake = tmp_path / "fake"
    (fake / "terrio").mkdir(parents=True)
    (fake / "terrio" / "__init__.py").write_text("")
    (fake / "terrio" / "__main__.py").write_text("import sys\nsys.stderr.write('no such server\\n')\nsys.exit(3)\n")
    monkeypatch.setenv("PYTHONPATH", str(fake))
    with pytest.raises(RuntimeError, match="terrio mcp initialize: the server exited: no such server"):
        perf_matrix.Mcp.session()
    if hasattr(os, "waitid"):  # the same reason when the server is gone before the request is written
        popen = subprocess.Popen

        def exited_first(*a, **k):
            p = popen(*a, **k)
            os.waitid(os.P_PID, p.pid, os.WEXITED | os.WNOWAIT)
            return p

        monkeypatch.setattr(perf_matrix.subprocess, "Popen", exited_first)
        with pytest.raises(RuntimeError, match="terrio mcp initialize: the server exited: no such server"):
            perf_matrix.Mcp.session()
        monkeypatch.undo()
        monkeypatch.setenv("PYTHONPATH", str(fake))
    (fake / "terrio" / "__main__.py").write_text("import sys\nfor line in sys.stdin:\n"
                                                 "    print('{\"jsonrpc\": \"2.0\", \"id\": 0, \"result\": {}}', flush=True)\n"
                                                 "    break\nsys.stdin.read()\nsys.exit(2)\n")
    _, close = perf_matrix.Mcp.session()
    for _ in range(2):  # the same error, not a second wait for a reaped server
        with pytest.raises(RuntimeError, match="terrio mcp exit 2"):
            close()


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="reads /proc")
def test_mcp_server_kills_its_command_when_the_worker_dies(tmp_path):
    """A worker killed on timeout leaves neither the server nor the command it runs."""
    import socket
    import time

    pytest.importorskip("terrio")
    if not Path(f"/proc/{os.getpid()}/task/{os.getpid()}/children").exists():
        pytest.skip("no /proc/PID/task/TID/children (a kernel without CONFIG_PROC_CHILDREN)")
    hang = socket.socket()  # accepts no connection: a read from it waits
    hang.bind(("127.0.0.1", 0))
    hang.listen(8)
    pid_file = tmp_path / "pid"
    code = ("import os, sys; sys.path.insert(0, sys.argv[1]); import perf_matrix, subprocess; "
            "popen = subprocess.Popen; "
            "subprocess.Popen = lambda *a, **k: (p := popen(*a, **k), open(sys.argv[2], 'w').write(str(p.pid)))[0]; "
            "call, close = perf_matrix.Mcp.session(); call('info', [sys.argv[3]])")
    url = f"http://127.0.0.1:{hang.getsockname()[1]}/x.tif"
    worker = subprocess.Popen([sys.executable, "-c", code, str(Path(perf_matrix.__file__).parent), str(pid_file), url])

    def children(pid):
        try:
            return [int(c) for t in Path(f"/proc/{pid}/task").iterdir() for c in (t / "children").read_text().split()]
        except OSError:
            return []

    def alive(pid):  # a zombie, killed but not reaped yet, is dead
        try:
            return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
        except OSError:
            return False

    try:
        command = None
        for _ in range(200):
            if pid_file.exists() and pid_file.read_text().strip() and (found := children(int(pid_file.read_text()))):
                command = found[0]
                break
            time.sleep(0.05)
        assert command, "the server started no command"
        server = int(pid_file.read_text())
        worker.kill()  # as the runner's timeout does
        worker.wait()
        for _ in range(100):
            if not alive(command) and not alive(server):
                break
            time.sleep(0.05)
        assert not alive(command), "the command outlived its worker"
        assert not alive(server), "the server outlived its worker"
    finally:
        worker.kill()
        hang.close()


def test_cli_reference_command_times_out(monkeypatch):
    """A hung reference command is killed and reported, not waited for."""
    import time

    monkeypatch.setattr(perf_matrix.Cli, "program", staticmethod(lambda name: name))
    start = time.perf_counter()
    with pytest.raises(RuntimeError, match="sleep timeout: over 0 s"):
        perf_matrix.Cli.command("gdal", ["sleep", "30"], "", worker=False, timeout=0.2)
    assert time.perf_counter() - start < 5


def test_cli_native_tool_runs_the_binary_and_gdal_reads_over_vsicurl(tmp_path, monkeypatch):
    """GDAL's program opens an HTTP source through `/vsicurl/`; terrio's command is the binary of the native tool's environment."""
    import shutil

    monkeypatch.setattr(perf_matrix.Cli, "program", staticmethod(lambda name: shutil.which(name)))
    out = tmp_path / "out.txt"
    perf_matrix.Cli.command("gdal", ["echo", "{src}"], "http://127.0.0.1:1/a.tif", out, worker=False)
    assert out.read_text() == "/vsicurl/http://127.0.0.1:1/a.tif\n"
    perf_matrix.Cli.command("gdal", ["echo", "{src}"], "/data/a.tif", out, worker=False)
    assert out.read_text() == "/data/a.tif\n"
    monkeypatch.setenv("PERF_MATRIX_TERRIO_BIN", shutil.which("echo"))
    perf_matrix.Cli.command("terrio", ["info", "{src}"], "http://127.0.0.1:1/a.tif", out, worker=False)
    assert out.read_text() == "info http://127.0.0.1:1/a.tif\n"


def test_the_native_binary_is_a_tool_of_its_own_with_its_environment(tmp_path, monkeypatch):
    """`--terrio-bin` adds a `native` tool, whose worker alone is given the binary, recorded in the head."""
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["info"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix, "_settled_log", lambda: [])
    monkeypatch.setenv("PERF_MATRIX_TERRIO_BIN", "/elsewhere/terrio")  # the user's: no tool's but the native one
    binary = tmp_path / "terrio"
    binary.write_text("#!/bin/sh\n")
    binary.chmod(0o755)
    envs = {}

    def worker(cmd, env=None, **_kwargs):
        if cmd[-1] == "--version":
            return SimpleNamespace(returncode=0, stdout="terrio 9.9.9\n", stderr="")
        envs[json.loads(cmd[-1])["tool"]] = env.get("PERF_MATRIX_TERRIO_BIN")
        return SimpleNamespace(returncode=0, stdout=json.dumps(_sample(1)), stderr="")

    monkeypatch.setattr(perf_matrix.subprocess, "run", worker)
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1, base=None,
                           out=tmp_path / "results.jsonl", source=["local"], allow_battery=False, access=None, timeout=1,
                           terrio_bin=binary)
    perf_matrix.run(args)
    assert envs == {"terrio": None, "gdal": None, "native": str(binary)}
    head, row = [json.loads(x) for x in args.out.read_text().splitlines()]
    assert head["machine"]["native"] == f"{binary} terrio 9.9.9"
    assert row["native"]["total_s"] == 1 and row["native_ratio"] == 1


def test_the_native_binary_is_refused_where_terrio_is_not_its_command(tmp_path, monkeypatch, capsys):
    """`--terrio-bin` is for `cli` and `cli-vector`, whose commands it runs; MCP tool calls stay local."""
    for argv, error in ((["--format", "mcp", "--terrio-bin", "/bin/true"], "--terrio-bin: mcp does not run terrio's commands"),
                        (["--format", "geotiff", "--terrio-bin", "/bin/true"], "--terrio-bin: geotiff does not run terrio's commands"),
                        (["--format", "mcp", "--source", "http"], "--source http: mcp runs from local")):
        monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--dir", str(tmp_path), *argv])
        with pytest.raises(SystemExit) as exc:
            perf_matrix.main()
        assert exc.value.code == 2 and error in capsys.readouterr().err


def test_native_ratio_and_output_comparison():
    """The binary's time is a ratio to GDAL's of its own; its failure leaves terrio's ratio; its output mismatch labels the case."""
    ok = {"tol": 0, "n": 1, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "mismatch": None}
    row = summarize(_row(terrio=[{**_sample(2), "compare": ok}], gdal=[_sample(1)], native=[{**_sample(0.5), "compare": ok}]))
    assert (row["time_ratio"], row["native_ratio"], row["values"]) == (2, 0.5, "exact")
    assert "native" in perf_matrix.fmt_row(row)
    failed = summarize(_row(terrio=[{**_sample(2), "compare": ok}], gdal=[_sample(1)], native_error="exit 1"))
    assert failed["time_ratio"] == 2 and "native_ratio" not in failed
    bad = {**ok, "mismatch": "size [2, 4] vs GDAL's [4, 2]"}
    differ = summarize(_row(terrio=[{**_sample(2), "compare": ok}], gdal=[_sample(1)], native=[{**_sample(0.5), "compare": bad}]))
    assert differ["values"] == "DIFFER: size [2, 4] vs GDAL's [4, 2]" and "native_ratio" not in differ
    assert "native output differs" in perf_matrix.fmt_row(differ)  # the binary's output, not the Python entry's


def test_cli_refuses_a_gdalinfo_of_another_version(tmp_path, monkeypatch):
    """GDAL's programs must be the bindings' GDAL, which writes and compares the references."""
    gdal = pytest.importorskip("osgeo.gdal")
    fake = tmp_path / "gdalinfo"
    fake.write_text("#!/bin/sh\necho 'GDAL 0.0.0, released 1970/01/01'\n")  # no bindings' version
    fake.chmod(0o755)
    monkeypatch.setattr(perf_matrix.Cli, "program", staticmethod(lambda name: str(fake)))
    perf_matrix.Cli.check_gdal.cache_clear()
    try:
        with pytest.raises(RuntimeError, match=f"is GDAL 0.0.0, released 1970/01/01, the bindings GDAL {gdal.__version__}"):
            perf_matrix.Cli.check_gdal()
    finally:
        perf_matrix.Cli.check_gdal.cache_clear()


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="PR_SET_PDEATHSIG is Linux's")
def test_cli_command_dies_with_its_worker(tmp_path):
    """A worker killed on timeout takes its command with it, so the command cannot slow the next sample."""
    import signal
    import time

    pid_file = tmp_path / "pid"
    code = ("import sys; sys.path.insert(0, sys.argv[1]); import perf_matrix; "
            "perf_matrix.Cli.program = staticmethod(lambda name: name); "  # sh, not a GDAL program
            "perf_matrix.Cli.command('gdal', ['sh', '-c', 'echo $$ > ' + sys.argv[2] + '; exec sleep 60'], '')")
    worker = subprocess.Popen([sys.executable, "-c", code, str(Path(perf_matrix.__file__).parent), str(pid_file)])
    try:
        for _ in range(100):
            if pid_file.exists() and pid_file.read_text().strip():
                break
            time.sleep(0.05)
        pid = int(pid_file.read_text())
        worker.kill()  # as the runner's timeout does
        worker.wait()
        def alive():  # a zombie, killed but not reaped yet, is dead
            try:
                return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
            except FileNotFoundError:
                return False

        for _ in range(100):
            if not alive():
                break
            time.sleep(0.05)
        else:
            os.kill(pid, signal.SIGKILL)
            pytest.fail("the command outlived its worker")
    finally:
        worker.kill()


def test_geoparquet_write_comparison_checks_features_and_file_layout(tmp_path, monkeypatch):
    """Equal files, a changed attribute, and GDAL's options other than terrio's."""
    gdal = pytest.importorskip("osgeo.gdal")
    ogr = pytest.importorskip("osgeo.ogr")
    pytest.importorskip("pyarrow")
    if gdal.GetDriverByName("Parquet") is None or ogr.GetGEOSVersionMajor() == 0:
        pytest.skip("GDAL's Parquet driver and GEOS are required")
    gdal.UseExceptions()

    def write(name, value=1.5, lco=perf_matrix.GeoParquetWrite.LCO):
        src = gdal.GetDriverByName("MEM").CreateVector("")
        srs = gdal.osr.SpatialReference()
        srs.ImportFromEPSG(32631)
        layer = src.CreateLayer("data", srs, ogr.wkbPoint)
        layer.CreateField(ogr.FieldDefn("value", ogr.OFTReal))
        for i in range(10):
            f = ogr.Feature(layer.GetLayerDefn())
            f["value"] = value if i == 3 else i
            f.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({i} {2 * i})"))
            layer.CreateFeature(f)
        gdal.VectorTranslate(str(tmp_path / name), src, format="Parquet", layerCreationOptions=lco)
        return tmp_path / name

    ref = write("ref.parquet")
    same = perf_matrix.GeoParquetWrite.compare(write("same.parquet"), ref)
    assert same["mismatch"] is None and same["n"] == 10
    assert "attributes" in perf_matrix.GeoParquetWrite.compare(write("value.parquet", value=2.5), ref)["mismatch"]
    groups = perf_matrix.GeoParquetWrite.compare(write("groups.parquet", lco=["ROW_GROUP_SIZE=4"]), ref)
    assert groups["mismatch"] == "row groups 3 vs GDAL's 1"
    zstd = perf_matrix.GeoParquetWrite.compare(write("zstd.parquet", lco=["COMPRESSION=ZSTD"]), ref)
    assert zstd["mismatch"] == "compression ['ZSTD'] vs GDAL's ['SNAPPY']"
    pq = pytest.importorskip("pyarrow.parquet")
    table = pq.read_table(tmp_path / "same.parquet")
    pq.write_table(table.replace_schema_metadata({}), tmp_path / "plain.parquet")
    # Even when the features compare equal, a file without GeoParquet metadata is labelled.
    monkeypatch.setattr(pytest.importorskip("benchmark_validation"), "compare_vectors", lambda a, b: [])
    plain = perf_matrix.GeoParquetWrite.compare(tmp_path / "plain.parquet", ref)
    # A runner without GEOS or sort fails the check rather than labelling the output.
    no_geos = ["vector validation requires GDAL built with GEOS for geometry normalization"]
    monkeypatch.setattr(pytest.importorskip("benchmark_validation"), "compare_vectors", lambda a, b: no_geos)
    with pytest.raises(RuntimeError, match="requires GDAL built with GEOS"):
        perf_matrix.GeoParquetWrite.compare(tmp_path / "same.parquet", ref)
    sort_failed = ["vector validation sort failed (requires -S/-T support): sort: invalid option"]
    monkeypatch.setattr(pytest.importorskip("benchmark_validation"), "compare_vectors", lambda a, b: sort_failed)
    with pytest.raises(RuntimeError, match="sort failed"):
        perf_matrix.GeoParquetWrite.compare(tmp_path / "same.parquet", ref)
    assert plain["mismatch"] == "geometry encoding None vs GDAL's WKB"


def test_zarr_write_cases_give_both_writers_the_same_codec_and_remove_their_stores(monkeypatch, tmp_path):
    """GDAL gets terrio's ZSTD level and terrio the codec as `compress`; ZLIB is Zarr v2 only; an output store is removed whole."""
    gdal = pytest.importorskip("osgeo.gdal")
    w = perf_matrix.ZarrWrite
    assert w.options("u16_zstd", "v3") == ("Zarr", {"FORMAT": "ZARR_V3", "COMPRESS": "ZSTD", "ZSTD_LEVEL": "1"})
    assert w.options("u16_gzip", "v2_threads1") == ("Zarr", {"FORMAT": "ZARR_V2", "COMPRESS": "GZIP", "GZIP_LEVEL": "6"})
    assert w.meta(Path("/nonexistent/u16_zlib.zarr"), "v3") is None
    assert all(src in perf_matrix.GeoTiff.FIXTURES and set(w.axes(name)) == {"codec", "dtype", "layout"} for name, (src, _) in w.FIXTURES.items())
    calls = []
    monkeypatch.setattr(gdal, "Translate", lambda dst, ds, format, creationOptions: calls.append((format, creationOptions)))
    w.gdal_write(None, tmp_path / "a.zarr", *w.options("u16_zstd", "v2"))
    assert calls == [("Zarr", ["FORMAT=ZARR_V2", "COMPRESS=ZSTD", "ZSTD_LEVEL=1"])]
    writes = []
    monkeypatch.setitem(sys.modules, "terrio", SimpleNamespace(write_raster=lambda r, dst, **kw: writes.append(kw)))
    w.terrio_write(None, tmp_path / "a.zarr", *w.options("u16_zstd", "v3"))
    assert writes == [{"driver": "Zarr", "compress": "ZSTD", "options": {"FORMAT": "ZARR_V3"}}]
    (tmp_path / "store" / "c").mkdir(parents=True)
    w.remove(tmp_path / "store")
    assert not (tmp_path / "store").exists()


def test_zarr_write_reference_of_many_bands_gets_the_sources_crs(tmp_path):
    """GDAL loses a multi-band Zarr array's CRS: the reference VRT carries the source's, and compares equal."""
    gdal = pytest.importorskip("osgeo.gdal")
    np = pytest.importorskip("numpy")
    if gdal.GetDriverByName("Zarr") is None:
        pytest.skip("GDAL's Zarr driver is required")
    gdal.UseExceptions()
    src = gdal.GetDriverByName("GTiff").Create(str(tmp_path / "src.tif"), 64, 64, 3, gdal.GDT_UInt16)
    src.SetGeoTransform((500000, 10, 0, 5000000, 0, -10))
    src.SetProjection("EPSG:32631")
    for b in range(3):
        src.GetRasterBand(b + 1).WriteArray(np.full((64, 64), b, dtype="uint16"))
    src = None
    driver, options = perf_matrix.ZarrWrite.options("u16_zstd", "v2")
    n, raw = perf_matrix.ZarrWrite.reference(str(tmp_path / "src.tif"), str(tmp_path / "ref.zarr"), driver, options)
    assert (n, raw) == (3 * 64 * 64, 3 * 64 * 64 * 2)
    vrt = tmp_path / "ref.zarr.vrt"
    # GDAL 3.13.3 loses the CRS and the VRT carries it; a GDAL that keeps it needs no VRT. Either
    # way the reference compared has the source's CRS.
    kept = gdal.Open(str(tmp_path / "ref.zarr")).GetSpatialRef() is not None
    assert vrt.exists() != kept
    reference = tmp_path / "ref.zarr" if kept else vrt
    assert gdal.Open(str(reference)).GetSpatialRef().GetAuthorityCode(None) == "32631"
    gdal.Translate(str(tmp_path / "out.tif"), str(tmp_path / "src.tif"))
    assert perf_matrix.GeoTiffWrite.compare(tmp_path / "out.tif", reference, 0)["mismatch"] is None  # pixels and metadata only


def test_zarr_convert_reads_each_store_from_disk_and_compares_the_output(monkeypatch, tmp_path):
    """Both tools get the source's path, not its pixels; the outputs equal GDAL's and are removed."""
    gdal = pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio")
    if gdal.GetDriverByName("Zarr") is None:
        pytest.skip("GDAL's Zarr driver is required")
    c = perf_matrix.ZarrConvert
    monkeypatch.setattr(c, "SIZE", (1024, 256))
    monkeypatch.setattr(c, "FIXTURES", {"f32_c256": ("float32", 256), "u16_c128": ("uint16", 128)})
    c.make(tmp_path)
    for name in c.FIXTURES:
        assert set(c.axes(name)) == {"codec", "dtype", "layout"}
        for access in c.ACCESS:
            meta = c.meta(tmp_path / f"{name}.zarr", access)
            assert meta["n"] == 1024 * 256
            for tool in ("terrio", "gdal"):
                open_, [item], check, (warm_open, warm_write) = c.reader(tool, access, meta)
                warm_write(warm_open(None))
                assert open_(meta["src"]) == meta["src"]
                out = item(open_(meta["src"]))
                beyond, n, *comparison = check(out)
                assert (beyond, n) == (0, meta["n"]) and not out.exists()
                assert tool == "gdal" or (comparison[0]["mismatch"], comparison[0]["differing"]) == (None, 0)


@pytest.mark.parametrize("fmt", ["ZARR_V2", "ZARR_V3"])
def test_zarr_write_output_with_other_codecs_than_gdals_differs_with_equal_pixels(tmp_path, fmt):
    """The same pixels written uncompressed, or at another ZSTD level, do not compare equal to GDAL's store."""
    gdal = pytest.importorskip("osgeo.gdal")
    np = pytest.importorskip("numpy")
    terrio = pytest.importorskip("terrio")
    if gdal.GetDriverByName("Zarr") is None:
        pytest.skip("GDAL's Zarr driver is required")
    gdal.UseExceptions()
    src = gdal.GetDriverByName("GTiff").Create(str(tmp_path / "src.tif"), 64, 64, 1, gdal.GDT_Float32)
    src.SetGeoTransform((500000, 10, 0, 5000000, 0, -10))
    src.SetProjection("EPSG:32631")
    src.GetRasterBand(1).WriteArray(np.arange(64 * 64, dtype="float32").reshape(64, 64))
    src = None
    ref = tmp_path / "ref.zarr"
    gdal.Translate(str(ref), str(tmp_path / "src.tif"), format="Zarr", creationOptions=[f"FORMAT={fmt}", "COMPRESS=ZSTD", "ZSTD_LEVEL=1"])
    r = terrio.open_raster(str(tmp_path / "src.tif"))
    same, raw = tmp_path / "same.zarr", tmp_path / "raw.zarr"
    terrio.write_raster(r, str(same), driver="Zarr", compress="ZSTD", options={"FORMAT": fmt})
    terrio.write_raster(r, str(raw), driver="Zarr", options={"FORMAT": fmt})
    assert ("zstd", 1) in perf_matrix.ZarrWrite.codecs(ref)
    assert perf_matrix.ZarrWrite.compare(same, ref, 0)["mismatch"] is None
    c = perf_matrix.ZarrWrite.compare(raw, ref, 0)
    assert (c["differing"], c["mismatch"].startswith("codecs ")) == (0, True)


@pytest.mark.parametrize("fmt", ["flatgeobuf-write", "geopackage-write"])
def test_indexed_vector_write_comparison_checks_features_index_and_geometry_column(tmp_path, fmt):
    """Equal files, a changed attribute, an output without the spatial index GDAL writes, and a renamed geometry column."""
    gdal = pytest.importorskip("osgeo.gdal")
    ogr = pytest.importorskip("osgeo.ogr")
    if ogr.GetGEOSVersionMajor() == 0:
        pytest.skip("GEOS is required")
    gdal.UseExceptions()
    w = perf_matrix.FORMATS[fmt]

    def write(name, value=1.5, lco=w.LCO):
        src = gdal.GetDriverByName("MEM").CreateVector("")
        srs = gdal.osr.SpatialReference()
        srs.ImportFromEPSG(32631)
        layer = src.CreateLayer("data", srs, ogr.wkbPoint)
        layer.CreateField(ogr.FieldDefn("value", ogr.OFTReal))
        for i in range(10):
            f = ogr.Feature(layer.GetLayerDefn())
            f["value"] = value if i == 3 else i
            f.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({i} {2 * i})"))
            layer.CreateFeature(f)
        gdal.VectorTranslate(str(tmp_path / f"{name}{w.OUT}"), src, format=w.GDAL_FORMAT, layerCreationOptions=lco)
        return tmp_path / f"{name}{w.OUT}"

    ref = write("ref")
    same = w.compare(write("same"), ref)
    assert same["mismatch"] is None and same["n"] == 10
    assert "attributes" in w.compare(write("value", value=2.5), ref)["mismatch"]
    no_index = [o.replace("=YES", "=NO") for o in w.LCO]
    assert w.compare(write("noindex", lco=no_index), ref)["mismatch"] == "spatial index False vs GDAL's True"
    if fmt == "geopackage-write":  # FlatGeobuf names no geometry column
        renamed = [o for o in w.LCO if not o.startswith("GEOMETRY_NAME=")] + ["GEOMETRY_NAME=geometry"]
        assert w.compare(write("renamed", lco=renamed), ref)["mismatch"] == "geometry column 'geometry' vs GDAL's 'geom'"
    layout = {"flatgeobuf-write": "spatial index", "geopackage-write": "R-tree"}[fmt]
    for name, src in w.FIXTURES.items():
        dtype = perf_matrix.GeoParquet.FIXTURES[src][0]
        assert w.axes(name) == {"codec": w.DRIVER, "dtype": dtype, "layout": layout}


def test_vector_write_comparison_reports_outputs_without_layers(monkeypatch):
    """Two outputs without a layer are a mismatch, not an empty agreement."""
    ogr = pytest.importorskip("osgeo.ogr")
    import benchmark_validation

    class Empty:
        def GetLayerCount(self):
            return 0

    monkeypatch.setattr(ogr, "Open", lambda path: Empty())
    monkeypatch.setattr(benchmark_validation, "compare_vectors", lambda a, b: [])
    w = perf_matrix.FORMATS["geopackage-write"]
    assert w.compare("a.gpkg", "b.gpkg")["mismatch"] == "0 layers vs GDAL's 0"


def test_gdal_cog_writes_get_the_cog_drivers_option_names(monkeypatch, tmp_path):
    """GDAL's COG driver takes LEVEL for ZSTD_LEVEL and no PHOTOMETRIC; GTiff takes both as given."""
    gdal = pytest.importorskip("osgeo.gdal")
    calls = []
    monkeypatch.setattr(gdal, "Translate", lambda dst, ds, format, creationOptions: calls.append((format, creationOptions)))
    monkeypatch.setenv("GDAL_NUM_THREADS", "3")
    opts = {"COMPRESS": "ZSTD", "PHOTOMETRIC": "RGB", "ZSTD_LEVEL": "1"}
    perf_matrix.GeoTiffWrite.gdal_write(None, tmp_path / "a.tif", "COG", opts)
    perf_matrix.GeoTiffWrite.gdal_write(None, tmp_path / "b.tif", "GTiff", opts)
    assert calls == [("COG", ["COMPRESS=ZSTD", "LEVEL=1", "NUM_THREADS=3"]),
                     ("GTiff", ["COMPRESS=ZSTD", "PHOTOMETRIC=RGB", "ZSTD_LEVEL=1", "NUM_THREADS=3"])]


def test_threads4_is_measured_with_each_thread_count():
    """Expand a format's `threads4` to 1, 2, 4 and 8 threads, and keep the explicit name valid."""
    assert perf_matrix.accesses(perf_matrix.GeoTiff) == ["window", "windows16", "full", "overview",
                                                         "threads1", "threads2", "threads4", "threads8"]
    assert [perf_matrix.threads(a) for a in ("threads1", "threads8", "windows16", "bbox16")] == [1, 8, 0, 0]
    assert perf_matrix.accesses(SimpleNamespace(ACCESS=["full"])) == ["full"]


@pytest.mark.parametrize("access,ok", [(["threads4"], True), (["threads8", "window"], True), (["threads3"], False)])
def test_run_accepts_only_the_measured_thread_counts(tmp_path, monkeypatch, access, ok):
    """Accept `threads4` as before and the other measured counts, and reject any other count.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped argument and runner replacements.
        access: The `--access` values.
        ok: Whether the command line is accepted.
    """
    ran = []
    monkeypatch.setattr(perf_matrix, "run", ran.append)
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--dir", str(tmp_path), "--access", *access])
    if ok:
        perf_matrix.main()
        assert ran[0].access == access
    else:
        with pytest.raises(SystemExit) as exc:
            perf_matrix.main()
        assert exc.value.code == 2 and not ran


@pytest.mark.parametrize("n", [1, 2, 8])
def test_threaded_reads_open_a_handle_per_thread_and_keep_the_parts_in_order(monkeypatch, n):
    """Read a format's 16 `threads4` parts with N handles in N threads, in the parts' order.

    Args:
        monkeypatch: Scoped format replacement.
        n: The number of reading threads.
    """
    import threading

    opened, given = [], []

    def reader(_tool, access, _meta):
        """Give 16 parts that record the thread reading them.

        Args:
            _tool: Reader backend.
            access: Read pattern the format is asked for.
            _meta: Fixture metadata.

        Returns:
            Reader operations and validation.
        """
        given.append(access)

        def open_(path):
            opened.append(threading.get_ident())
            return path

        items = [lambda _d, i=i: [i] for i in range(16)]
        return open_, items, perf_matrix.checksum, (lambda p: p, lambda _d: None)

    monkeypatch.setitem(perf_matrix.FORMATS, "fake", SimpleNamespace(EXT=".tif", reader=reader))
    result = perf_matrix.worker({"format": "fake", "tool": "gdal", "src": "http://localhost/f.tif",
                                 "access": f"threads{n}", "meta": {}})
    assert given == ["threads4"] and len(set(opened)) == n  # n handles, on n distinct threads
    assert result["digest"] == perf_matrix.digest([[i] for i in range(16)])


def test_report_gives_each_tools_speedup_over_one_thread():
    """Compare each thread count with one thread, per tool, over the cases that have both."""
    rows = [summarize({**_row(terrio=[_sample(t)], gdal=[_sample(g)]), "access": f"threads{n}"})
            for n, t, g in ((1, 8.0, 4.0), (2, 4.0, 2.0), (8, 4.0, 1.0))]
    other = summarize({**_row(terrio=[_sample(1.0)], gdal=[_sample(1.0)]), "format": "zarr", "access": "threads8"})
    text = report([*rows, other])  # a zarr case without one thread is not mixed into GeoTIFF's
    assert "geotiff local threads2  terrio x2.00  gdal x2.00  terrio/gdal time x2.00  (1)" in text
    assert "geotiff local threads8  terrio x2.00  gdal x4.00  terrio/gdal time x4.00  (1)" in text
    # Files run with different library pools are not merged into one scaling section.
    mixed = report([{"machine": {**_MACHINE, "threads": 1}}, {"machine": {**_MACHINE, "threads": 4}}, *rows])
    assert "mix --threads [1, 4]" in mixed and "## Thread scaling" not in mixed
    # Thread counts pair within a results file: another file's one-thread run is not A's baseline.
    def case(n, t, g):
        return summarize({**_row(terrio=[_sample(t)], gdal=[_sample(g)]), "access": f"threads{n}"})

    two_runs = report([{"machine": _MACHINE}, case(1, 8.0, 4.0), case(8, 2.0, 1.0), {"machine": _MACHINE}, case(1, 80.0, 40.0)])
    assert "geotiff local threads8  terrio x4.00  gdal x4.00  terrio/gdal time x2.00  (1)" in two_runs


def _fs_type(path):
    """The file system type of a path.

    Args:
        path: The path.

    Returns:
        The type of the longest mount point above it, such as `ext4` or `tmpfs`.
    """
    path = str(Path(path).resolve()) + "/"  # a mount point is above itself
    mounts = [line.split()[1:3] for line in Path("/proc/mounts").read_text().splitlines()]
    return max(((m, k) for m, k in mounts if path.startswith(m.rstrip("/") + "/")), key=lambda x: len(x[0]))[1]


# File systems whose files `POSIX_FADV_DONTNEED` drops from the page cache: the eviction must work there.
EVICTING = ("ext4", "xfs", "btrfs")


@pytest.mark.skipif(not hasattr(os, "posix_fadvise") or not Path("/proc/mounts").exists(), reason="Linux page cache")
def test_eviction_drops_every_file_of_a_fixture_from_the_page_cache(tmp_path):
    """Evict a fixture's files, a directory store's nested ones too, and count the pages before and after.

    Args:
        tmp_path: A directory for the fixture.
    """
    store = tmp_path / "f.zarr"
    (store / "c" / "0").mkdir(parents=True)
    (store / "zarr.json").write_bytes(b"{}")
    (store / "c" / "0" / "0").write_bytes(os.urandom(1 << 20))  # just written: dirty pages until flushed
    (store / "empty").write_bytes(b"")
    page = perf_matrix.resource.getpagesize()
    first = perf_matrix.evict(store)
    fs = _fs_type(tmp_path)
    if first["resident_after"] and fs not in EVICTING:  # tmpfs, or overlayfs in some containers
        pytest.skip(f"{fs} keeps pages that POSIX_FADV_DONTNEED drops elsewhere")
    assert first["cache_pages"] == 1 + (1 << 20) // page and first["resident_after"] == 0
    perf_matrix.rewarm(store)
    again = perf_matrix.evict(store)
    if not again["resident_before"]:
        pytest.skip("reads do not fill the page cache here (ZFS keeps its own cache)")
    assert again["cache_pages"] == first["cache_pages"] and again["resident_before"] > 0 and again["resident_after"] == 0
    one = store / "c" / "0" / "0"
    assert perf_matrix.evict(one)["cache_pages"] == (1 << 20) // page


def test_cold_reads_evict_before_each_sample_and_refuse_a_cached_fixture(tmp_path, monkeypatch):
    """Read a cold case from the local path with eviction, fail a sample whose fixture stayed cached,
    and read the fixture into the page cache before the warm case.

    Args:
        tmp_path: Isolated fixture and results directory.
        monkeypatch: Scoped dependency replacements.
    """
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix, "_settled_log", lambda: [])
    rewarmed, specs = [], []
    monkeypatch.setattr(perf_matrix, "rewarm", rewarmed.append)

    def worker(cmd, **_kwargs):
        spec = json.loads(cmd[-1])
        specs.append(spec)
        stayed = 3 if spec["tool"] == "gdal" and spec["cold"] else 0
        cold = {"cache_pages": 8, "resident_before": 8, "resident_after": stayed, "disk_bytes": 4096}
        sample = {**_sample(1), **cold} if spec["cold"] else _sample(1)
        return SimpleNamespace(returncode=0, stdout=json.dumps(sample), stderr="")

    monkeypatch.setattr(perf_matrix.subprocess, "run", worker)
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                           base=None, out=tmp_path / "results.jsonl", source=["local", "cold"], allow_battery=False,
                           access=None, timeout=1)
    perf_matrix.run(args)
    assert {(s["src"], s["cold"]) for s in specs} == {(str(tmp_path / "a.tif"), False), (str(tmp_path / "a.tif"), True)}
    assert rewarmed == [tmp_path / "a.tif"]  # before the warm case only
    rows = [json.loads(line) for line in (tmp_path / "results.jsonl").read_text().splitlines()[1:]]
    assert [r["source"] for r in rows] == ["local", "cold"]
    assert "gdal_error" not in rows[0] and rows[1]["gdal_error"] == "not evicted: 3 of 8 pages stayed in the page cache"


@pytest.mark.parametrize("fmt,ok", [("geotiff", True), ("zarr", True), ("warp", False), ("geotiff-write", False)])
def test_cold_reads_are_a_source_of_the_read_formats_on_request(tmp_path, monkeypatch, fmt, ok):
    """Accept `--source cold` for the reads, not for operations and writes.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped argument and runner replacements.
        fmt: The format.
        ok: Whether the command line is accepted.
    """
    ran = []
    monkeypatch.setattr(perf_matrix, "run", ran.append)
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--dir", str(tmp_path), "--format", fmt, "--source", "cold"])
    if ok:
        perf_matrix.main()
        assert ran[0].source == ["cold"]
    else:
        with pytest.raises(SystemExit) as exc:
            perf_matrix.main()
        assert exc.value.code == 2 and not ran


def test_report_compares_cold_reads_with_warm_ones():
    """Give each tool's cold time over its warm time, and both ratios, over the cases read both ways."""
    def case(source, t, g):
        return summarize({**_row(terrio=[_sample(t)], gdal=[_sample(g)]), "source": source})

    text = report([{"machine": _MACHINE}, case("local", 1.0, 2.0), case("cold", 4.0, 4.0)])
    assert "geotiff cold time / warm time: terrio x4.00  gdal x2.00  terrio/gdal time warm x0.50 cold x1.00  (1)" in text
    assert "## Cold page cache" not in report([case("local", 1.0, 2.0)])


def test_a_cold_read_that_took_nothing_from_storage_is_refused(tmp_path, monkeypatch):
    """Refuse a cold sample that read no bytes from a block device: a cache `mincore` does not see served it.

    Args:
        tmp_path: Isolated fixture and results directory.
        monkeypatch: Scoped dependency replacements.
    """
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix, "_settled_log", lambda: [])
    monkeypatch.setattr(perf_matrix, "rewarm", lambda _: None)
    sample = {**_sample(1), "cache_pages": 8, "resident_before": 0, "resident_after": 0, "disk_bytes": 0}
    monkeypatch.setattr(perf_matrix.subprocess, "run", lambda *_a, **_k: SimpleNamespace(returncode=0, stdout=json.dumps(sample), stderr=""))
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                           base=None, out=tmp_path / "results.jsonl", source=["cold"], allow_battery=False, access=None, timeout=1)
    perf_matrix.run(args)
    row = json.loads((tmp_path / "results.jsonl").read_text().splitlines()[1])
    assert row["terrio_error"] == row["gdal_error"] == "not cold: the read took no bytes from a block device"


def test_a_cold_worker_evicts_after_the_warm_up_and_counts_storage_bytes_over_the_read(monkeypatch):
    """Evict after the warm-up and outside `init`, and count the block-device bytes of the timed read only.

    Args:
        monkeypatch: Scoped format and counter replacements.
    """
    events = []

    def reader(_tool, _access, _meta):
        return (lambda p: events.append("open") or p), [lambda _d: events.append("read") or [1]], perf_matrix.checksum, (
            lambda p: p, lambda _d: events.append("warm-up"))

    def evict(path):
        events.append("evict")
        return {"cache_pages": 2, "resident_before": 2, "resident_after": 0}

    monkeypatch.setitem(perf_matrix.FORMATS, "fake", SimpleNamespace(EXT=".tif", reader=reader))
    monkeypatch.setattr(perf_matrix, "evict", evict)
    # The block device gives 4096 bytes to the read, none to the warm-up or the eviction.
    monkeypatch.setattr(perf_matrix, "_proc_io", lambda: {"rchar": 0, "read_bytes": 1000 + 4096 * ("read" in events)})
    out = perf_matrix.worker({"format": "fake", "tool": "terrio", "src": "/d/f.tif", "access": "full", "meta": {}, "cold": True})
    assert events == ["warm-up", "evict", "open", "read"]
    assert out["disk_bytes"] == 4096 and out["resident_after"] == 0 and out["cache_pages"] == 2


def test_every_sample_runs_in_its_own_worker_process(tmp_path, monkeypatch):
    """Start one worker process per sample of each tool and source: every sample reads with cold caches.

    terrio's block cache and remote file cache, and GDAL's block cache and `/vsicurl/` cache,
    live in the process that reads: a sample repeats the first one's requests and bytes only
    because no process reads a case twice.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
    """
    workers = []

    def fake_run(cmd, **_kwargs):
        workers.append(cmd)
        return SimpleNamespace(returncode=0, stdout=json.dumps(_sample(1.0)), stderr="")

    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix.subprocess, "run", fake_run)
    perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=False, samples=3,
                                    base=None, out=tmp_path / "results.jsonl", source=["local", "http"], allow_battery=False,
                                    access=None, timeout=10))
    assert all(cmd[:3] == [sys.executable, perf_matrix.__file__, "_worker"] for cmd in workers)
    specs = [json.loads(cmd[3]) for cmd in workers]
    assert sorted((s["tool"], s["src"].startswith("http")) for s in specs) == sorted(
        (tool, http) for tool in ("terrio", "gdal") for http in (False, True) for _ in range(3))


@pytest.mark.parametrize("user,budgets", [
    ({}, (str(64 << 20), str(64 << 20))),  # terrio's default for both
    ({"CPL_VSIL_CURL_CACHE_SIZE": "16384000"}, ("16384000", "16384000")),  # terrio falls back to GDAL's variable
    ({"CPL_VSIL_CURL_CACHE_SIZE": "16384000", "TERRIO_HTTP_CACHE_SIZE": "1000"}, ("16384000", "1000")),
    ({"TERRIO_HTTP_CACHE_SIZE": "1000"}, ("1000", "1000")),  # GDAL takes terrio's, one budget
])
def test_both_tools_remote_caches_get_one_budget_unless_the_user_sets_them(tmp_path, monkeypatch, user, budgets):
    """Give terrio's remote cache and GDAL's `/vsicurl/` cache 64 MiB each, keep a user's own, and record them.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
        user: The user's environment variables.
        budgets: The expected `CPL_VSIL_CURL_CACHE_SIZE` and `TERRIO_HTTP_CACHE_SIZE` of every worker.
    """
    envs = []

    def fake_run(_cmd, env, **_kwargs):
        envs.append(env)
        return SimpleNamespace(returncode=0, stdout=json.dumps(_sample(1.0)), stderr="")

    for k, v in user.items():
        monkeypatch.setenv(k, v)
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix.subprocess, "run", fake_run)
    out = tmp_path / "results.jsonl"
    perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                                    base=None, out=out, source=["http", "s3"], allow_battery=False, access=None, timeout=10))
    assert envs and all((e["CPL_VSIL_CURL_CACHE_SIZE"], e["TERRIO_HTTP_CACHE_SIZE"]) == budgets for e in envs)
    head = json.loads(out.read_text().splitlines()[0])
    assert head["machine"]["remote_cache_bytes"] == {"gdal": int(budgets[0]), "terrio": int(budgets[1])}


@pytest.mark.parametrize("value", ["64M", "²", "١٦", str(1 << 63)])
@pytest.mark.parametrize("var", ["CPL_VSIL_CURL_CACHE_SIZE", "TERRIO_HTTP_CACHE_SIZE"])
def test_a_remote_cache_budget_that_is_not_a_byte_count_is_rejected(tmp_path, monkeypatch, var, value):
    """Refuse a remote cache budget such as `64M`, which the results could not record as bytes.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
        var: The environment variable given an unparseable value.
        value: A value terrio would not parse as a byte count.
    """
    monkeypatch.setenv(var, value)
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix.subprocess, "run", lambda *_a, **_k: pytest.fail("no worker may run"))
    with pytest.raises(SystemExit, match=var):
        perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True,
                                        samples=1, base=None, out=tmp_path / "results.jsonl", source=["http"],
                                        allow_battery=False, access=None, timeout=10))


def test_the_warm_up_reads_its_own_file_not_the_fixture(monkeypatch):
    """Read the warm-up file, never the fixture, before the timed open, locally and over HTTP.

    Args:
        monkeypatch: Scoped format replacement.
    """
    opened = []

    def reader(_tool, _access, _meta):
        return (lambda p: opened.append(("open", p)) or p), [lambda _d: [1]], perf_matrix.checksum, (
            lambda p: opened.append(("warm-up", p)) or p, lambda _d: None)

    monkeypatch.setitem(perf_matrix.FORMATS, "fake", SimpleNamespace(EXT=".tif", reader=reader))
    monkeypatch.setattr(perf_matrix, "_proc_io", lambda: {"rchar": 0, "read_bytes": 0})  # Linux's counters, anywhere
    for src in ("/d/f.tif", "http://127.0.0.1:1/d/f.tif"):
        opened.clear()
        perf_matrix.worker({"format": "fake", "tool": "gdal", "src": src, "access": "full", "meta": {}})
        assert opened == [("warm-up", src.rsplit("/", 1)[0] + "/_warmup.tif"), ("open", src)]


def test_flatgeobuf_index_levels_end_at_one_root_and_refuse_no_features():
    """Lay out a packed R-tree's levels down to one root, and refuse an index of no features."""
    assert perf_matrix.FlatGeobuf.levels(1) == [(1, 2), (0, 1)]
    assert perf_matrix.FlatGeobuf.levels(17)[-1] == (0, 1)
    with pytest.raises(ValueError):
        perf_matrix.FlatGeobuf.levels(0)
    with pytest.raises(ValueError, match="unknown"):
        perf_matrix.FlatGeobuf.levels(-1)


def test_flatgeobuf_needed_bytes_walk_every_level_of_a_deep_index(tmp_path, monkeypatch):
    """Count the nodes a bbox search reads through a root, branch levels and leaves.

    A node is read when its parent's box meets the bbox, so the expected count is the root's
    plus the children of every branch node that meets it, computed from the whole index rather
    than by walking it level by level.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped dependency replacements.
    """
    ogr = pytest.importorskip("osgeo.ogr")
    np = pytest.importorskip("numpy")
    if ogr.GetDriverByName("FlatGeobuf") is None:
        pytest.skip("FlatGeobuf driver is required")
    ogr.UseExceptions()
    # 300 points on a 20 x 15 grid over the extent: 300 leaves, 19, 2 and a root.
    points = [(2500 + 5000 * i, 3333 + 6666 * j) for i in range(20) for j in range(15)]
    name = "grid_index"
    monkeypatch.setitem(perf_matrix.FlatGeobuf.FIXTURES, name, ("point", len(points), True))
    path = tmp_path / f"{name}.fgb"
    ds = ogr.GetDriverByName("FlatGeobuf").CreateDataSource(str(path))
    lyr = ds.CreateLayer("data", None, ogr.wkbPoint, ["SPATIAL_INDEX=YES"])
    lyr.CreateField(ogr.FieldDefn("id", ogr.OFTInteger64))
    for i, (x, y) in enumerate(points):
        f = ogr.Feature(lyr.GetLayerDefn())
        f["id"] = i
        f.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({x} {y})"))
        lyr.CreateFeature(f)
    lyr = ds = None

    levels = perf_matrix.FlatGeobuf.levels(len(points))
    assert len(levels) == 4
    raw = path.read_bytes()
    header = 12 + int.from_bytes(raw[8:12], "little")
    num_nodes = levels[0][1]
    item = np.dtype([("x0", "<f8"), ("y0", "<f8"), ("x1", "<f8"), ("y1", "<f8"), ("off", "<u8")])
    index = np.frombuffer(raw[header:header + num_nodes * 40], item)
    feature = (len(raw) - header - num_nodes * 40) // len(points)  # equal-sized features

    for access, boxes in (("bbox", perf_matrix.GeoParquet.bboxes(1)), ("bbox16", perf_matrix.GeoParquet.bboxes(16))):
        hit = np.zeros(num_nodes, bool)
        for bx0, by0, bx1, by1 in boxes:
            hit |= (index["x0"] <= bx1) & (index["y0"] <= by1) & (index["x1"] >= bx0) & (index["y1"] >= by0)
        read = np.zeros(num_nodes, bool)
        read[levels[-1][0]:levels[-1][1]] = True
        for i in np.flatnonzero(hit[:levels[0][0]]):  # branch nodes that meet a box
            level_end = next(b for a, b in levels if a <= int(index["off"][i]) < b)
            read[int(index["off"][i]):min(int(index["off"][i]) + perf_matrix.FlatGeobuf.NODE_SIZE, level_end)] = True
        # Every hit at a level below the root was read: its parent met the box too.
        assert not (hit & ~read)[levels[-1][1]:].any()
        found = sum(any(bx0 <= x <= bx1 and by0 <= y <= by1 for bx0, by0, bx1, by1 in boxes) for x, y in points)
        assert 0 < found < len(points)
        assert read.sum() < num_nodes  # the search skips part of the index
        expected = header + int(read.sum()) * 40 + found * feature
        assert perf_matrix.FlatGeobuf.meta(path, access)["need_bytes"] == expected


def test_flatgeobuf_gdal_read_names_the_geometry_as_terrio(tmp_path):
    """Name GDAL's FlatGeobuf geometry column `geometry`, as terrio does, so the digests compare."""
    ogr = pytest.importorskip("osgeo.ogr")
    pytest.importorskip("pyogrio")
    pytest.importorskip("pyarrow")
    if ogr.GetDriverByName("FlatGeobuf") is None:
        pytest.skip("FlatGeobuf driver is required")
    ogr.UseExceptions()
    path = tmp_path / "tiny.fgb"
    ds = ogr.GetDriverByName("FlatGeobuf").CreateDataSource(str(path))
    lyr = ds.CreateLayer("data", None, ogr.wkbPoint)
    lyr.CreateField(ogr.FieldDefn("id", ogr.OFTInteger64))
    f = ogr.Feature(lyr.GetLayerDefn())
    f["id"] = 1
    f.SetGeometry(ogr.CreateGeometryFromWkt("POINT (1 2)"))
    lyr.CreateFeature(f)
    lyr = ds = None
    open_, items, check, _ = perf_matrix.FlatGeobuf.reader("gdal", "full", {})
    table = items[0](open_(str(path)))
    assert table.column_names == ["id", "geometry"]
    assert check(table) == (1.0, 1)


def test_geopackage_gdal_read_names_the_geometry_as_terrio(tmp_path):
    """Name GDAL's GeoPackage geometry column (`geom`) `geometry`, as terrio does, so the digests compare."""
    ogr = pytest.importorskip("osgeo.ogr")
    pytest.importorskip("pyogrio")
    pytest.importorskip("pyarrow")
    ogr.UseExceptions()
    path = tmp_path / "tiny.gpkg"
    ds = ogr.GetDriverByName("GPKG").CreateDataSource(str(path))
    lyr = ds.CreateLayer(perf_matrix.GeoPackage.LAYER, None, ogr.wkbPoint)
    lyr.CreateField(ogr.FieldDefn("id", ogr.OFTInteger64))
    f = ogr.Feature(lyr.GetLayerDefn())
    f["id"] = 1
    f.SetGeometry(ogr.CreateGeometryFromWkt("POINT (1 2)"))
    lyr.CreateFeature(f)
    lyr = ds = None
    open_, items, _, _ = perf_matrix.GeoPackage.reader("gdal", "full", {})
    assert items[0](open_(str(path))).column_names == ["id", "geometry"]


def test_shapefile_fixtures_are_directories_whose_bbox_reads_need_the_qix_search(tmp_path, monkeypatch):
    """Write a fixture directory per shapefile and count what a bbox read needs, with and without a `.qix`.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped dependency replacements.
    """
    ogr = pytest.importorskip("osgeo.ogr")
    if ogr.GetDriverByName("FlatGeobuf") is None:
        pytest.skip("FlatGeobuf driver is required")
    ogr.UseExceptions()
    # 300 points on a 20 x 15 grid over the extent, as the sources' layer and fields.
    points = [(2500 + 5000 * i, 3333 + 6666 * j) for i in range(20) for j in range(15)]
    src = tmp_path / "src.fgb"
    ds = ogr.GetDriverByName("FlatGeobuf").CreateDataSource(str(src))
    lyr = ds.CreateLayer("data", None, ogr.wkbPoint, ["SPATIAL_INDEX=NO"])  # in `id` order, as the sources
    for name, kind in (("id", ogr.OFTInteger64), ("value", ogr.OFTReal), ("class", ogr.OFTString), ("year", ogr.OFTInteger)):
        lyr.CreateField(ogr.FieldDefn(name, kind))
    for i, (x, y) in enumerate(points):
        f = ogr.Feature(lyr.GetLayerDefn())
        f["id"], f["value"], f["class"], f["year"] = i, i / 2, "forest", 2020
        f.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({x} {y})"))
        lyr.CreateFeature(f)
    lyr = ds = None
    fixtures = {"grid_qix": ("point", len(points), True, "UTF-8"), "grid_latin1": ("point", len(points), False, "LATIN1"), "grid_ldid": ("point", len(points), False, "LDID/77")}
    monkeypatch.setattr(perf_matrix.Shapefile, "FIXTURES", fixtures)
    monkeypatch.setattr(perf_matrix.GeoParquet, "sources", lambda out: {"point": src})
    out = tmp_path / "shapefile"
    out.mkdir()
    perf_matrix.Shapefile.make(out)
    assert (out / "_warmup" / "_warmup.shp").is_file()
    qix, latin1 = out / "grid_qix", out / "grid_latin1"
    assert (qix / "grid_qix.qix").is_file() and not (latin1 / "grid_latin1.qix").exists()
    assert (latin1 / "grid_latin1.cpg").read_text() == "LATIN1"
    assert "forést".encode("latin-1") in (latin1 / "grid_latin1.dbf").read_bytes()
    # A language driver id and no `.cpg`: GBK text.
    ldid = (out / "grid_ldid" / "grid_ldid.dbf").read_bytes()
    assert not (out / "grid_ldid" / "grid_ldid.cpg").exists() and ldid[29] == 77 and "for林st".encode("gbk") in ldid

    def size(d, ext):
        p = d / f"{d.name}.{ext}"
        return p.stat().st_size if p.exists() else 0

    meta = perf_matrix.Shapefile.meta
    for d in (qix, latin1, out / "grid_ldid"):  # the last without a `.cpg`
        assert meta(d, "full")["need_bytes"] == meta(d, "columns")["need_bytes"] == sum(size(d, e) for e in ("shp", "dbf", "prj", "cpg"))
    # The quadtree: a box over the extent reads every node, one beside it the root alone.
    shapes, nodes = perf_matrix.Shapefile.quadtree(qix / "grid_qix.qix", [(0, 0, 100_000, 100_000)])
    assert shapes == set(range(len(points))) and nodes == size(qix, "qix") - 16
    assert perf_matrix.Shapefile.quadtree(qix / "grid_qix.qix", [(-10, -10, -1, -1)]) == (set(), 40)
    # A missed node is skipped by its offset: the root's children end the file.
    raw = (qix / "grid_qix.qix").read_bytes()
    offset, n = struct.unpack_from("<i", raw, 16)[0], struct.unpack_from("<i", raw, 16 + 36)[0]
    assert raw[3] == 1 and 16 + 44 + 4 * n + offset == len(raw) and offset > 0
    dbf = (latin1 / "grid_latin1.dbf").read_bytes()
    header, row = struct.unpack_from("<HH", dbf, 8)
    for access, boxes in (("bbox", perf_matrix.GeoParquet.bboxes(1)), ("bbox16", perf_matrix.GeoParquet.bboxes(16))):
        found = {i for i, (x, y) in enumerate(points) if any(x0 <= x <= x1 and y0 <= y <= y1 for x0, y0, x1, y1 in boxes)}
        assert 0 < len(found) < len(points)
        assert perf_matrix.Shapefile.found(qix / "grid_qix.shp", len(boxes)) == found
        small = size(qix, "prj") + size(qix, "cpg")
        # Without a .qix every shape is read; the .dbf rows of the features found. No .cpg: none counted.
        for d in (latin1, out / "grid_ldid"):
            assert meta(d, access)["need_bytes"] == size(d, "prj") + size(d, "cpg") + size(d, "shp") + header + row * len(found)
        shapes, nodes = perf_matrix.Shapefile.quadtree(qix / "grid_qix.qix", boxes)
        assert found <= shapes < set(range(len(points))) and nodes < size(qix, "qix") - 16
        # The .qix header and nodes, the .shx and .shp headers, an 8-byte .shx entry and a 28-byte
        # point record for each shape given, and the .dbf rows found.
        expected = small + header + row * len(found) + 16 + nodes + 100 + 8 * len(shapes) + 100 + 28 * len(shapes)
        assert meta(qix, access)["need_bytes"] == expected


def test_shapefile_fixture_names_keep_each_cases_http_requests_apart():
    """Count a case's requests by its directory's name: no fixture's name starts another's."""
    names = [*perf_matrix.Shapefile.FIXTURES, "_warmup"]
    assert not [(a, b) for a in names for b in names if a != b and b.startswith(a)]


@pytest.mark.parametrize(("encoding", "text"), [("LATIN1", "forêt"), ("CP1251", "лес"), ("CP932", "森林"), ("LDID/77", "森林")])
def test_shapefile_reads_give_both_tools_the_same_values_and_decoded_text(tmp_path, encoding, text):
    """Read a fixture directory's `<dir>/<dir>.shp` with both tools: the same values, the text decoded.

    Args:
        tmp_path: Isolated fixture directory.
        encoding: GDAL's `ENCODING` creation option, as a fixture's.
        text: A `class` value in that encoding.
    """
    ogr = pytest.importorskip("osgeo.ogr")
    pytest.importorskip("pyogrio")
    pytest.importorskip("pyarrow")
    terrio = pytest.importorskip("terrio")
    ogr.UseExceptions()
    d = tmp_path / "tiny"
    d.mkdir()
    ds = ogr.GetDriverByName("ESRI Shapefile").CreateDataSource(str(d / "tiny.shp"))
    lyr = ds.CreateLayer("tiny", None, ogr.wkbPoint, [f"ENCODING={encoding}"])
    for name, kind in (("id", ogr.OFTInteger64), ("value", ogr.OFTReal), ("class", ogr.OFTString)):
        lyr.CreateField(ogr.FieldDefn(name, kind))
    for i, (x, y) in enumerate([(45000, 45000), (1000, 1000)]):
        f = ogr.Feature(lyr.GetLayerDefn())
        f["id"], f["value"], f["class"] = i + 1, 1.5, text
        f.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({x} {y})"))
        lyr.CreateFeature(f)
    lyr = ds = None
    for access, rows in (("full", 2), ("columns", 2), ("bbox", 1)):
        reads = []
        for tool in ("terrio", "gdal"):
            open_, items, check, _ = perf_matrix.Shapefile.reader(tool, access, {})
            reads.append([item(open_(str(d))) for item in items])
        assert [check(t) for t in reads[0]] == [check(t) for t in reads[1]]
        assert reads[0][0].num_rows == rows
        assert reads[0][0].column("class").to_pylist() == [text] * rows
        assert perf_matrix.digest(reads[0]) == perf_matrix.digest(reads[1]), (access, terrio.__version__)


def test_a_download_is_kept_only_when_it_is_the_pinned_file(tmp_path):
    """Publish a download whose size and SHA-256 are the pinned ones; refuse any other; reuse a kept one."""
    import hashlib

    src = tmp_path / "source.bin"
    src.write_bytes(b"real data" * 1000)
    size, sha = src.stat().st_size, hashlib.sha256(src.read_bytes()).hexdigest()
    out = tmp_path / "out"
    out.mkdir()
    with pytest.raises(ValueError, match="not the pinned"):
        perf_matrix.fetch(out / "a.tif", src.as_uri(), size, "0" * 64)
    with pytest.raises(ValueError, match="not the pinned"):
        perf_matrix.fetch(out / "a.tif", src.as_uri(), size + 1, sha)
    big = tmp_path / "big.bin"
    big.write_bytes(bytes(3 << 20))
    with pytest.raises(ValueError, match="more than the pinned 1 bytes"):  # stopped at the first piece past the pinned size
        perf_matrix.fetch(out / "a.tif", big.as_uri(), 1, sha)
    assert list(out.iterdir()) == []  # neither the file nor its staging directory is left
    perf_matrix.fetch(out / "a.tif", src.as_uri(), size, sha)
    assert (out / "a.tif").read_bytes() == src.read_bytes()
    perf_matrix.fetch(out / "a.tif", (tmp_path / "gone.bin").as_uri(), size, sha)  # kept: not downloaded again
    (out / "a.tif").write_bytes(b"edited")
    with pytest.raises(ValueError, match="not the pinned"):  # a kept file is checked too
        perf_matrix.fetch(out / "a.tif", (tmp_path / "gone.bin").as_uri(), size, sha)


def test_real_data_formats_are_registered_and_pinned():
    """Each real-data fixture is a pinned download or made from one, and its format is measured like its parent's."""
    for name, parent in (("geotiff-real", "geotiff"), ("geoparquet-real", "geoparquet")):
        fmt = perf_matrix.FORMATS[name]
        assert perf_matrix.PATHS[name] == perf_matrix.PATHS[parent]
        made = {**fmt.DOWNLOADS, **getattr(fmt, "DERIVED", {})}
        assert set(fmt.FIXTURES) == set(made)
        for fixture in fmt.FIXTURES:
            assert set(fmt.axes(fixture)) == {"codec", "dtype", "layout"}
            assert fixture.isidentifier()  # the `where` read names the layer after the file
        for url, size, sha in fmt.DOWNLOADS.values():
            assert url.startswith("https://") and size > 0 and len(sha) == 64 and set(sha) <= set("0123456789abcdef")
        assert all(src in fmt.DOWNLOADS for src, _ in getattr(fmt, "DERIVED", {}).values())
    assert perf_matrix.accesses(perf_matrix.GeoTiffReal)[-1] == "masks"
    assert "masks" not in perf_matrix.accesses(perf_matrix.GeoTiff)


@pytest.mark.parametrize("fmt,ok", [("geotiff-real", True), ("geoparquet-real", True), ("geotiff", False)])
def test_public_s3_is_a_source_of_the_formats_with_public_objects(tmp_path, monkeypatch, fmt, ok):
    """Accept `--source s3-public` only for a format whose fixtures include objects of a public bucket.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped argument and runner replacements.
        fmt: The format.
        ok: Whether the command line is accepted.
    """
    ran = []
    monkeypatch.setattr(perf_matrix, "run", ran.append)
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--dir", str(tmp_path), "--format", fmt, "--source", "s3-public"])
    if ok:
        perf_matrix.main()
        assert ran[0].source == ["s3-public"]
    else:
        with pytest.raises(SystemExit) as exc:
            perf_matrix.main()
        assert exc.value.code == 2 and not ran


def test_public_objects_are_the_pinned_downloads_keys_in_a_bucket():
    """Each public object is the key a pinned download names, so the fixture's SHA-256 is that object's."""
    for fmt in (perf_matrix.GeoTiffReal, perf_matrix.GeoParquetReal):
        assert fmt.S3_PUBLIC and set(fmt.S3_PUBLIC) <= set(fmt.DOWNLOADS)
        for name, (url, etag) in fmt.S3_PUBLIC.items():
            assert url.startswith("s3://") and etag.startswith('"') and etag.endswith('"')
            assert fmt.DOWNLOADS[name][0].endswith("/" + url.removeprefix("s3://").split("/", 1)[1])


def test_public_s3_env_signs_nothing_and_keeps_none_of_the_users_aws_settings():
    user = {"AWS_ACCESS_KEY_ID": "k", "AWS_SECRET_ACCESS_KEY": "s", "AWS_SESSION_TOKEN": "t", "AWS_S3_ENDPOINT": "h:9",
            "AWS_HTTPS": "NO", "AWS_VIRTUAL_HOSTING": "FALSE", "AWS_PROFILE": "p", "PATH": "/bin"}
    env = perf_matrix.s3_public_env(user)
    assert env["PATH"] == "/bin" and env["AWS_NO_SIGN_REQUEST"] == "YES" and env["AWS_REGION"] == "us-west-2"
    assert not ((set(user) - {"PATH"}) & set(env))
    assert env["AWS_CONFIG_FILE"] == env["AWS_SHARED_CREDENTIALS_FILE"] == env["GDAL_CONFIG_FILE"] == os.devnull
    assert env["CPL_VSIL_NETWORK_STATS_ENABLED"] == "YES"  # GDAL's own counts


def test_unsigned_s3_reads_send_no_signature_and_count_as_the_server_does(tmp_path, monkeypatch):
    """Under the public source's environment both tools send unsigned requests, which their own counters count.

    The harness's server stands in for the bucket: the counters `network_counts` reads give the
    requests and bytes the server logged.

    Args:
        tmp_path: Isolated served directory.
        monkeypatch: Scoped handler latency and environment.
    """
    import threading
    from http.server import ThreadingHTTPServer

    gdal = pytest.importorskip("osgeo.gdal")
    data = bytes(range(256)) * 1024
    (tmp_path / "f.bin").write_bytes(data)
    monkeypatch.setattr(perf_matrix._Handler, "latency", 0)
    signatures = []

    class Signed(perf_matrix._Handler):
        def _serve(self, head):
            signatures.append(self.headers.get("Authorization"))
            super()._serve(head)

    server = ThreadingHTTPServer(("127.0.0.1", 0), lambda *a, **k: Signed(*a, directory=str(tmp_path), **k))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    env = perf_matrix.s3_public_env({"AWS_ACCESS_KEY_ID": "user", "AWS_SECRET_ACCESS_KEY": "user"}) | {
        "AWS_S3_ENDPOINT": f"127.0.0.1:{server.server_address[1]}", "AWS_HTTPS": "NO", "AWS_VIRTUAL_HOSTING": "FALSE",
        "GDAL_DISABLE_READDIR_ON_OPEN": "EMPTY_DIR"}
    try:
        with perf_matrix._lock:
            perf_matrix._log.clear()
        with gdal.config_options(env):
            gdal.NetworkStatsReset()
            f = gdal.VSIFOpenL(perf_matrix._vsi(f"s3://{perf_matrix.BUCKET}/f.bin"), "rb")
            gdal.VSIFSeekL(f, 100_000, 0)
            assert gdal.VSIFReadL(1, 50, f) == data[100_000:100_050]
            gdal.VSIFCloseL(f)
            counts = perf_matrix.network_counts("gdal")
        log = perf_matrix._settled_log()
        assert signatures and not any(signatures)
        assert counts == {"requests": len(log), "open_bytes": 0, "read_bytes": sum(x[2] for x in log)}
        rio = pytest.importorskip("terrio.rio")
        import terrio

        gdal.GetDriverByName("GTiff").Create(str(tmp_path / "f.tif"), 64, 64, 1, gdal.GDT_UInt16).Close()
        signatures.clear()
        for name, value in env.items():
            monkeypatch.setenv(name, value)
        for name in [k for k in os.environ if k.startswith("AWS_") and k not in env]:  # as the sample's: gone
            monkeypatch.delenv(name, raising=False)
        with perf_matrix._lock:
            perf_matrix._log.clear()
        terrio.reset_network_stats()
        with rio.open(f"s3://{perf_matrix.BUCKET}/f.tif") as ds:
            assert (ds.read(1, window=((8, 16), (4, 12))) == 0).all()
        counts = perf_matrix.network_counts("terrio")
        log = perf_matrix._settled_log()
        assert signatures and not any(signatures)
        assert counts == {"requests": len(log), "open_bytes": 0, "read_bytes": sum(x[2] for x in log)}
    finally:
        server.shutdown()
        server.server_close()


def _public_fake(tmp_path, monkeypatch, check):
    """A format of two fixtures, one of them in a public bucket, run from `s3-public` with fake workers.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped replacements.
        check: What stands for `check_public`.

    Returns:
        The specs and environments the workers got, and the result rows.
    """
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "user")
    monkeypatch.setenv("AWS_S3_ENDPOINT", "127.0.0.1:9")
    specs, envs = [], []

    def worker(cmd, **kw):
        specs.append(json.loads(cmd[-1]))
        envs.append(kw["env"])
        return SimpleNamespace(returncode=0, stdout=json.dumps({**_sample(1), "requests": 7, "read_bytes": 4096}), stderr="")

    fake = SimpleNamespace(FIXTURES={"a": None, "b": None}, ACCESS=["full"], EXT=".tif",
                           DOWNLOADS={"a": ("https://h/k/a.tif", 10, "0" * 64), "b": ("https://h/k/b.tif", 20, "0" * 64)},
                           S3_PUBLIC={"a": ("s3://bkt/k/a.tif", '"e"')}, meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix.subprocess, "run", worker)
    monkeypatch.setattr(perf_matrix, "check_public", check)
    out = tmp_path / "results.jsonl"
    perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                                    base=None, out=out, source=["s3-public"], allow_battery=False, access=None, timeout=1))
    return specs, envs, [json.loads(line) for line in out.read_text().splitlines()[1:]]


def test_public_s3_samples_read_the_bucket_object_unsigned_and_count_their_own_requests(tmp_path, monkeypatch):
    pinned = []
    specs, envs, rows = _public_fake(tmp_path, monkeypatch, lambda *a: pinned.append(a))
    assert pinned == [("s3://bkt/k/a.tif", 10, '"e"')]  # before its samples; `b` is in no bucket: skipped
    assert [(s["tool"], s["src"], s["local_copy"]) for s in specs] == [
        ("terrio", "s3://bkt/k/a.tif", str(tmp_path / "a.tif")), ("gdal", "s3://bkt/k/a.tif", str(tmp_path / "a.tif"))]
    assert all(e["AWS_NO_SIGN_REQUEST"] == "YES" and "AWS_ACCESS_KEY_ID" not in e and "AWS_S3_ENDPOINT" not in e for e in envs)
    [row] = rows
    assert row["source"] == "s3-public" and row["terrio"]["requests"] == 7 and row["terrio"]["read_bytes"] == 4096
    line = perf_matrix.fmt_row(row)  # no request rounds: the server saw none of the requests
    assert "req    7/   7 |" in line and "rounds" not in line


def test_a_public_object_that_cannot_be_checked_is_an_error_of_its_case(tmp_path, monkeypatch):
    def offline(*_):
        raise OSError("no network")

    specs, _, rows = _public_fake(tmp_path, monkeypatch, offline)
    assert not specs and rows[0]["meta_error"] == "OSError: no network"


def test_a_public_sample_warms_up_on_the_local_file_and_reports_the_tools_own_counts(tmp_path, monkeypatch):
    opened = []

    def reader(tool, access, meta):
        return opened.append, [lambda _ds: (1.0, 1)], lambda x: x, (opened.append, lambda _ds: None)

    monkeypatch.setitem(perf_matrix.FORMATS, "fake", SimpleNamespace(EXT=".tif", reader=reader))
    monkeypatch.setattr(perf_matrix, "network_counts", lambda tool: {"requests": 5, "open_bytes": 0, "read_bytes": 9 if tool == "gdal" else 0})
    result = perf_matrix.worker({"format": "fake", "tool": "gdal", "src": "s3://bkt/k/a.tif", "access": "full", "meta": {},
                                 "local_copy": str(tmp_path / "a.tif")})
    assert opened == [str(tmp_path / "_warmup.tif"), "s3://bkt/k/a.tif"]
    assert (result["requests"], result["open_bytes"], result["read_bytes"]) == (5, 0, 9)


def test_check_public_heads_the_object_unsigned_and_refuses_another(monkeypatch):
    import urllib.request

    seen = []

    class Answer:
        headers = {"Content-Length": "10", "ETag": '"other"'}

        def __enter__(self):
            return self

        def __exit__(self, *_):
            return False

    monkeypatch.setattr(urllib.request, "urlopen", lambda req, timeout: seen.append(req) or Answer())
    with pytest.raises(ValueError, match="not the pinned"):
        perf_matrix.check_public("s3://bkt/k/a b.tif", 10, '"e"')
    assert seen[0].get_method() == "HEAD" and seen[0].full_url == "https://s3.us-west-2.amazonaws.com/bkt/k/a%20b.tif"
    assert not seen[0].has_header("Authorization")
    Answer.headers = {"Content-Length": "10", "ETag": '"e"'}
    perf_matrix.check_public("s3://bkt/k/a b.tif", 10, '"e"')


@pytest.mark.skipif(not os.environ.get("TERRIO_TEST_REMOTE"), reason="TERRIO_TEST_REMOTE is not set")
def test_the_public_objects_are_still_the_pinned_ones():
    """Each public object answers an unsigned HEAD with its pinned size and ETag (with `TERRIO_TEST_REMOTE`; skipped offline)."""
    import urllib.error

    for fmt in (perf_matrix.GeoTiffReal, perf_matrix.GeoParquetReal):
        for name, (url, etag) in fmt.S3_PUBLIC.items():
            try:
                perf_matrix.check_public(url, fmt.DOWNLOADS[name][1], etag)
            except urllib.error.HTTPError:
                raise
            except OSError as exc:
                pytest.skip(f"offline: {exc}")


def test_geoparquet_real_reads_its_own_extent_columns_and_filter(tmp_path):
    """Boxes lie in the file's extent, and the filter's own column prunes row groups by their statistics."""
    pa = pytest.importorskip("pyarrow")
    pq = pytest.importorskip("pyarrow.parquet")
    pytest.importorskip("pyogrio")  # the GDAL reader
    real = perf_matrix.GeoParquetReal
    x0, y0, x1, y1 = real.EXTENT
    assert all(x0 <= a < c <= x1 and y0 <= b < d <= y1 for a, b, c, d in real.bboxes(16))
    assert perf_matrix.GeoParquet.bboxes(1) != real.bboxes(1)
    table = pa.table({"area_in_meters": [1.0, 2.0, 50.0, 60.0], "bf_source": ["a"] * 4, "geometry": [b"x"] * 4})
    geo = {"primary_column": "geometry", "columns": {"geometry": {}}}
    path = tmp_path / "buildings.parquet"
    pq.write_table(table.replace_schema_metadata({b"geo": json.dumps(geo).encode()}), path, row_group_size=2)
    md = pq.ParquetFile(path).metadata
    first = sum(md.row_group(0).column(c).total_compressed_size for c in range(md.num_columns))
    assert real.meta(path, "where")["need_bytes"] == md.serialized_size + 8 + first
    check = real.reader("gdal", "columns", {})[2]
    assert check(table) == (113.0, 4)


def test_geotiff_reads_of_a_raster_that_is_not_square_cover_it_whole(tmp_path):
    """The whole and decimated reads cover both sides; the windows stay inside; an all-valid mask needs no block."""
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    path = tmp_path / "tall.tif"
    gdal.Translate(str(path), _mem(np, gdal, np.arange(600 * 1100, dtype="float32").reshape(1100, 600)), format="GTiff",
                   creationOptions=["TILED=YES", "BLOCKXSIZE=256", "BLOCKYSIZE=256", "COMPRESS=DEFLATE"])
    ds = gdal.Open(str(path))
    band = ds.GetRasterBand(1)
    every = sum(int(band.GetMetadataItem(f"BLOCK_SIZE_{x}_{y}", "TIFF")) for y in range(5) for x in range(3))
    ds = band = None
    meta = perf_matrix.GeoTiff.meta(path, "full")
    assert (meta["size"], meta["xsize"], meta["ysize"], meta["need_bytes"]) == (600, 600, 1100, every)
    assert perf_matrix.GeoTiffReal.meta(path, "masks")["need_bytes"] == 0  # all valid: no pixel is read
    assert all(x + w <= 600 and y + h <= 600 for x, y, w, h in windows(meta["size"], 16))
    open_, items, _, _ = perf_matrix.GeoTiff.reader("gdal", "overview", meta)
    assert items[0](open_(str(path))).shape == (1100 // 8, 600 // 8)


@pytest.mark.parametrize(("name", "magic"), [("rgb_png_tiles.gpkg", b"\x89PNG"), ("rgb_jpeg_tiles.gpkg", b"\xff\xd8\xff"),
                                           ("rgb_webp_tiles.gpkg", b"RIFF")])
def test_geopackage_tile_fixtures_keep_their_tile_format_at_every_zoom_level(tmp_path, monkeypatch, name, magic):
    """The overviews are written in the fixture's tile format, not GDAL's default JPEG for opaque tiles.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped size and fixture replacements.
        name: The GeoPackage fixture.
        magic: The first bytes of its tile format.
    """
    import sqlite3

    pytest.importorskip("osgeo.gdal")
    tiles = perf_matrix.GeoPackageTiles
    monkeypatch.setattr(tiles, "SIZE", 1024)
    monkeypatch.setattr(tiles, "FIXTURES", {name: tiles.FIXTURES[name]})
    tiles.make(tmp_path)
    db = sqlite3.connect(tmp_path / name)
    table = db.execute("SELECT table_name FROM gpkg_contents").fetchone()[0]
    found = set(db.execute(f'SELECT DISTINCT zoom_level, substr(tile_data, 1, {len(magic)}) FROM "{table}"'))
    db.close()
    assert found == {(z, magic) for z in range(5)}  # 1024 pixels, 64 at 16x


def test_geopackage_tiles_need_the_blobs_of_the_zoom_level_read_and_warm_up_on_their_own_type(tmp_path, monkeypatch):
    """A tile read needs its level's tiles under the windows; a PNG file needs itself, and has no overview.

    Each fixture warms up on a file of its own extension, and both tools read the same values.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped size and fixture replacements.
    """
    import sqlite3

    pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio.rio")
    tiles = perf_matrix.GeoPackageTiles
    monkeypatch.setattr(tiles, "SIZE", 1024)
    monkeypatch.setattr(tiles, "FIXTURES", {k: tiles.FIXTURES[k] for k in ("rgb_png_tiles.gpkg", "rgb.png")})
    tiles.make(tmp_path)
    gpkg, png = tmp_path / "rgb_png_tiles.gpkg", tmp_path / "rgb.png"
    db = sqlite3.connect(gpkg)
    level = dict(db.execute("SELECT zoom_level, sum(length(tile_data)) FROM rgb_png_tiles GROUP BY zoom_level").fetchall())
    magic = {m for (m,) in db.execute("SELECT DISTINCT substr(tile_data, 1, 4) FROM rgb_png_tiles")}
    db.close()
    assert magic == {b"\x89PNG"}  # the lower levels too, not GDAL's default JPEG for opaque tiles
    assert sorted(level) == [0, 1, 2, 3, 4]  # 1024 pixels, 64 at 16x
    assert tiles.meta(gpkg, "full")["need_bytes"] == level[4]
    assert tiles.meta(gpkg, "overview")["need_bytes"] == level[1]  # 128 pixels: the 8x level, one tile
    assert 0 < tiles.meta(gpkg, "window")["need_bytes"] < tiles.meta(gpkg, "windows16")["need_bytes"] <= level[4]
    assert tiles.meta(png, "full")["need_bytes"] == tiles.meta(png, "window")["need_bytes"] == png.stat().st_size
    assert tiles.meta(png, "overview") is None
    for path in (gpkg, png):
        meta = tiles.meta(path, "window")
        samples = {tool: perf_matrix.worker({"format": "geopackage-tiles", "tool": tool, "src": str(path), "access": "window",
                                             "meta": meta}) for tool in ("gdal", "terrio")}
        assert samples["terrio"]["digest"] == samples["gdal"]["digest"]
        assert samples["gdal"]["n"] == 3 * WIN * WIN


@pytest.mark.parametrize("mask_band", [False, True])
def test_masks_are_read_by_both_tools_and_need_their_own_blocks(tmp_path, mask_band):
    """terrio's `read_masks` and GDAL's mask bands hash the same: 0 where nodata or masked, 255 elsewhere.

    A mask from nodata needs the pixel blocks; a mask band needs its own blocks only.

    Args:
        tmp_path: Isolated fixture directory.
        mask_band: Whether the file has an internal mask band in place of nodata.
    """
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio.rio")
    gdal.UseExceptions()
    a = np.ones((64, 64), "uint8")
    a[:20] = 0
    path = tmp_path / "masked.tif"
    opts = {"maskBand": "mask,1", "noData": "none"} if mask_band else {}
    gdal.Translate(str(path), _mem(np, gdal, a, nodata=0), format="GTiff", creationOptions=["TILED=YES", "BLOCKXSIZE=32", "BLOCKYSIZE=32"], **opts)
    gdal.Translate(str(tmp_path / "_warmup.tif"), _mem(np, gdal, a), format="GTiff")
    meta = perf_matrix.GeoTiffReal.meta(path, "masks")
    ds = gdal.Open(str(path))
    band = ds.GetRasterBand(1).GetMaskBand() if mask_band else ds.GetRasterBand(1)
    assert meta["need_bytes"] == sum(int(band.GetMetadataItem(f"BLOCK_SIZE_{x}_{y}", "TIFF")) for y in range(2) for x in range(2))
    ds = band = None
    samples = {tool: perf_matrix.worker({"format": "geotiff-real", "tool": tool, "src": str(path),
                                         "access": "masks", "meta": meta}) for tool in ("gdal", "terrio")}
    assert samples["gdal"]["sum"] == 255 * 44 * 64 and samples["gdal"]["n"] == 64 * 64
    assert samples["terrio"]["digest"] == samples["gdal"]["digest"]


@pytest.mark.parametrize("fmt", ["geoparquet", "geoparquet-real", "geopackage"])
def test_sql_filter_reads_are_labelled_against_gdals_attribute_filter(tmp_path, monkeypatch, fmt):
    """terrio's `where` is `terrio.sql` and GDAL's `read_arrow(where=...)`: the row says so for each vector format.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
        fmt: A format whose `where` read is terrio's SQL.
    """
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["where"], EXT=".parquet", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "polygon", "layout": "x"})
    monkeypatch.setitem(perf_matrix.FORMATS, fmt, fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix, "_settled_log", lambda: [])
    monkeypatch.setattr(perf_matrix.subprocess, "run", lambda *_a, **_k: SimpleNamespace(returncode=0, stdout=json.dumps(_sample(1)), stderr=""))
    args = SimpleNamespace(format=fmt, dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1, base=None,
                           out=tmp_path / "results.jsonl", source=["local"], allow_battery=False, access=None, timeout=1)
    perf_matrix.run(args)
    rows = [json.loads(line) for line in (tmp_path / "results.jsonl").read_text().splitlines()[1:]]
    assert [r["access"] for r in rows] == ["where/sql-vs-filter"]


def test_gdals_second_configuration_gets_its_own_ratio_and_its_failure_drops_only_that_ratio():
    """Report terrio against GDAL in both configurations; a failure in the second keeps the others."""
    both = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)], gdal_allcpus=[_sample(4)], base=[_sample(4)]))
    assert (both["time_ratio"], both["gdal_allcpus_ratio"], both["base_ratio"], both["values"]) == (2, 0.5, 0.5, "checksum_match")
    failed = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)], gdal_allcpus=[], base=[_sample(4)],
                            gdal_allcpus_error="timeout: over 120 s"))
    assert (failed["time_ratio"], failed["base_ratio"], failed["values"]) == (2, 0.5, "checksum_match")
    assert "gdal_allcpus_ratio" not in failed
    # Values unlike GDAL's drop its ratio too, and leave the case's `values` to terrio's.
    differ = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)], gdal_allcpus=[_sample(4, n=5)]))
    assert differ["values"] == "checksum_match" and "gdal_allcpus_ratio" not in differ
    # Equal digests match although a NaN read's sums do not.
    nan = summarize(_row(**{t: [{**_sample(k, s=float("nan")), "digest": "a"}] for t, k in (("terrio", 2), ("gdal", 1), ("gdal_allcpus", 4))}))
    assert (nan["values"], nan["gdal_allcpus_ratio"], nan["gdal_allcpus_values_match"]) == ("exact", 0.5, True)
    # Both GDAL configurations failed: the case is an error, not a failure of the second only.
    both_failed = summarize(_row(terrio=[_sample(2)], gdal=[], gdal_allcpus=[], gdal_error="exit 1", gdal_allcpus_error="exit 1"))
    text = report([{"machine": {**_MACHINE, "gdal_allcpus": True}}, both, {**failed, "fixture": "f32_none"},
                   {**differ, "fixture": "f64_deflate_p3"}, {**both_failed, "fixture": "i16_lzw_strip"}])
    assert "all     x2.00 / x0.50(1)" in text and "source  local x2.00 / x0.50(1)" in text
    assert "terrio faster than GDAL in one configuration only: 1\n  u8_none" in text
    section = text.split("this configuration only (no second ratio): ")[1].split("\n\n")[0]
    assert section.startswith("2\n") and "i16_lzw_strip" not in section
    assert "f32_none" in section and "gdal ALL_CPUS timeout: over 120 s" in section
    assert "f64_deflate_p3" in section and "gdal ALL_CPUS values differ from the first configuration" in section
    assert "ALL_CPUS" not in report([{"machine": _MACHINE}, summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)]))])
    # A second-configuration failure is listed when terrio's own values differ from GDAL's too.
    unranked = summarize(_row(terrio=[_sample(2, s=11.0)], gdal=[_sample(1)], gdal_allcpus=[], gdal_allcpus_error="timeout: over 120 s"))
    text = report([{"machine": {**_MACHINE, "gdal_allcpus": True}}, both, {**unranked, "fixture": "u16_zstd"}])
    section = text.split("this configuration only (no second ratio): ")[1].split("\n\n")[0]
    assert section.startswith("1\n") and "u16_zstd" in section and "gdal ALL_CPUS timeout: over 120 s" in section


def test_gdals_second_configuration_runs_with_its_default_cache_and_every_cpu(tmp_path, monkeypatch):
    """Time GDAL a second time with GDAL_CACHEMAX unset and GDAL_NUM_THREADS=ALL_CPUS, in turn with the others.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
    """
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "report", lambda _: "recorded")
    monkeypatch.setattr(perf_matrix, "_settled_log", lambda: [])
    monkeypatch.setenv("GDAL_CACHEMAX", "64")  # a shell's value is not the default either
    envs = {}

    def worker(cmd, env, **_kwargs):
        envs.setdefault(json.loads(cmd[-1])["tool"], []).append(env)
        return SimpleNamespace(returncode=0, stdout=json.dumps(_sample(1)), stderr="")

    monkeypatch.setattr(perf_matrix.subprocess, "run", worker)
    args = SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=4, only=None, quick=False, samples=2,
                           base=None, out=tmp_path / "results.jsonl", source=["local"], allow_battery=False,
                           access=None, timeout=1, gdal_allcpus=True)
    perf_matrix.run(args)
    assert {t: len(e) for t, e in envs.items()} == {"terrio": 2, "gdal": 2, "gdal_allcpus": 2}
    second = envs["gdal_allcpus"][0]
    assert "GDAL_CACHEMAX" not in second and second["GDAL_NUM_THREADS"] == "ALL_CPUS"
    assert envs["gdal"][0]["GDAL_CACHEMAX"] == "512" and envs["gdal"][0]["GDAL_NUM_THREADS"] == "4"
    head = json.loads((tmp_path / "results.jsonl").read_text().splitlines()[0])
    assert head["machine"]["gdal_allcpus"] is True


def test_gdals_second_configuration_reads_with_gdal(monkeypatch):
    """Read with GDAL's reader in a `gdal_allcpus` worker.

    Args:
        monkeypatch: Scoped format replacement.
    """
    tools = []

    def reader(tool, _access, _meta):
        tools.append(tool)
        return (lambda p: p), [lambda _d: [1]], perf_matrix.checksum, (lambda p: p, lambda _d: None)

    monkeypatch.setitem(perf_matrix.FORMATS, "fake", SimpleNamespace(EXT=".tif", reader=reader))
    perf_matrix.worker({"format": "fake", "tool": "gdal_allcpus", "src": "http://localhost/f.tif", "access": "full", "meta": {}})
    assert tools == ["gdal"]


def test_rasterize_and_zonal_are_chosen_by_their_operations():
    """The rasterizer picks both formats, as zonal statistics grid their zones with it."""
    assert perf_matrix.touched(["crates/terrio/src/ops/rasterize.rs"]) == ["rasterize", "zonal"]
    assert perf_matrix.touched(["crates/terrio/src/ops/zonal_reduce.rs", "python/src/analysis.rs"]) == ["zonal", "vectorize", "vector-ops", "stac-cube"]


def _polygons(ogr, osr, path, rings, points=False):
    """A FlatGeobuf file of polygons (or of their first vertices) with `id` and `value`, in UTM 31N.

    Args:
        ogr: OGR's module.
        osr: OSR's module.
        path: The file.
        rings: Each polygon's vertices.
        points: Write each ring's first vertex as a point instead.
    """
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(32631)
    ds = ogr.GetDriverByName("FlatGeobuf").CreateDataSource(str(path))
    lyr = ds.CreateLayer("data", srs, ogr.wkbPoint if points else ogr.wkbPolygon)
    for name, kind in (("id", ogr.OFTInteger64), ("value", ogr.OFTReal)):
        lyr.CreateField(ogr.FieldDefn(name, kind))
    for i, ring in enumerate(rings):
        f = ogr.Feature(lyr.GetLayerDefn())
        f["id"], f["value"] = i, 10.5 * (i + 1)
        pts = ", ".join(f"{x} {y}" for x, y in [*ring, ring[0]])
        f.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({ring[0][0]} {ring[0][1]})" if points else f"POLYGON (({pts}))"))
        lyr.CreateFeature(f)
    lyr = ds = None


@pytest.mark.parametrize("fmt,access", [("rasterize", "burn"), ("rasterize", "attribute_all_touched"), ("rasterize", "burn_t1"),
                                        ("zonal", "polygons"), ("zonal", "polygons_all_touched")])
def test_rasterize_and_zonal_run_in_a_worker_and_match_gdal(tmp_path, monkeypatch, fmt, access):
    """Run a rasterization or zonal statistics as the runner's worker does, on small files, against GDAL's output.

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped environment and grid replacements.
        fmt: The operation's format.
        access: The operation.
    """
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    ogr, osr = pytest.importorskip("osgeo.ogr"), pytest.importorskip("osgeo.osr")
    pytest.importorskip("terrio")
    gdal.UseExceptions()
    for name in ("RAYON_NUM_THREADS", "GDAL_NUM_THREADS"):
        monkeypatch.setenv(name, "2")
    # Off the pixel grid, overlapping, one reaching past the raster's edge.
    rings = [[(x, y), (x + 431.3, y + 87.1), (x + 254.9, y + 503.7)]
             for x, y in ((500113.7, 4998021.3), (500301.2, 4998219.9), (502401.1, 4999800.4))]
    op = perf_matrix.FORMATS[fmt]
    if fmt == "rasterize":
        monkeypatch.setattr(op, "RES", 1000.0)  # 100 x 100 pixels over the fixtures' extent
        rings = [[(x - 500000, y - 4900000) for x, y in r] for r in rings]
        src = tmp_path / "poly_index.fgb"
        _polygons(ogr, osr, src, rings)
        _polygons(ogr, osr, tmp_path / "_warmup.fgb", rings, points=True)
    else:
        src = tmp_path / "f32_none.tif"
        gdal.Translate(str(src), _mem(np, gdal, perf_matrix.terrain(np, 256, 1, "float32")[0]), format="GTiff")
        warm = _mem(np, gdal, np.ones((64, 64), "float32"), gt=(500000, 10, 0, 4959680, 0, -10))
        gdal.Translate(str(tmp_path / "_zonal_warmup.tif"), warm, format="GTiff")
        gdal.Translate(str(tmp_path / "_warmup.tif"), warm, format="GTiff")
        _polygons(ogr, osr, tmp_path / "_zones_polygons.fgb", rings)
        _polygons(ogr, osr, tmp_path / "_zones_warmup.fgb", [[(500000, 4959040), (500300, 4959040), (500300, 4959340)]])
    meta = op.meta(src, access)
    samples = {tool: perf_matrix.worker({"format": fmt, "tool": tool, "src": str(src), "access": access, "meta": meta})
               for tool in ("gdal", "terrio")}
    assert os.environ["RAYON_NUM_THREADS"] == ("1" if access.endswith("_t1") else "2")
    c = samples["terrio"]["compare"]
    assert c["n"] == samples["gdal"]["n"] == (10_000 if fmt == "rasterize" else 15) and c["beyond_tol"] == 0, c
    assert not c["mismatch"], c
    row = summarize({**_row(terrio=[samples["terrio"]], gdal=[samples["gdal"]]), "format": fmt, "access": access})
    assert row["values"] in ("exact", "within_tol")


def test_zonal_statistics_are_compared_zone_by_zone():
    """Match zones by id; a value missing in both tools agrees, one missing in one tool differs."""
    nan = float("nan")
    stats = perf_matrix.Zonal.STATS

    def ours(rows):
        return SimpleNamespace(columns=lambda: {"id": [r[0] for r in rows],
                                                **{f"raster1_b1_{s}": [r[k + 1] for r in rows] for k, s in enumerate(stats)}})

    def theirs(rows):
        return SimpleNamespace(GetLayer=lambda _: [{"id": r[0], **dict(zip(stats, r[1:], strict=True))} for r in rows])

    gdal_rows = [(1, 4.0, 10.0, 2.5, 1.0, 4.0), (2, 0.0, 0.0, nan, None, None)]  # zone 2 is empty
    same = perf_matrix.compare_zonal(ours([(2, 0, 0.0, None, None, None), (1, 4, 10.0 + 1e-12, 2.5, 1.0, 4.0)]), theirs(gdal_rows), 1e-9)
    assert (same["n"], same["differing"], same["beyond_tol"], same["mismatch"]) == (10, 1, 0, "")
    empty = perf_matrix.compare_zonal(ours([(1, 4, 10.0, 2.5, 1.0, 4.0), (2, 0, None, None, None, None)]), theirs(gdal_rows), 1e-9)
    assert (empty["beyond_tol"], empty["max_diff"], empty["worst"]) == (1, 0.0, "zone 2 sum: None vs GDAL's 0.0")
    off = perf_matrix.compare_zonal(ours([(1, 5, 12.0, 2.4, 1.0, 4.0), (2, 0, 0.0, None, None, None)]), theirs(gdal_rows), 1e-9)
    assert (off["differing"], off["beyond_tol"], off["max_diff"]) == (3, 3, 0.25)  # count 1/4, sum 2/10, mean 0.1/2.5
    other = perf_matrix.compare_zonal(ours([(1, 4, 10.0, 2.5, 1.0, 4.0)]), theirs(gdal_rows), 1e-9)
    assert other["mismatch"] == "zones 1 vs 2, 1 ids in one only" and other["beyond_tol"] == 10


def test_vector_ops_features_match_gdal_by_id():
    """Equal normalized parts are identical; others differ by position, within or beyond the tolerance."""
    ogr = pytest.importorskip("osgeo.ogr")
    osr = pytest.importorskip("osgeo.osr")
    ogr.UseExceptions()
    crs = osr.SpatialReference()
    crs.ImportFromEPSG(32631)
    wkt = crs.ExportToWkt()

    def ref(rows):
        ds = ogr.GetDriverByName("MEM").CreateDataSource("")
        layer = ds.CreateLayer("ops", crs, ogr.wkbUnknown)
        layer.CreateField(ogr.FieldDefn("id", ogr.OFTInteger64))
        for v, w in rows:
            f = ogr.Feature(layer.GetLayerDefn())
            f.SetField("id", v)
            f.SetGeometry(ogr.CreateGeometryFromWkt(w))
            layer.CreateFeature(f)
        return ds

    rows = [(1, "POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))"), (2, "LINESTRING (0 0, 10 0)")]
    gdal = ref(rows)

    def compare(ours, tol=0.0, against=gdal):
        return perf_matrix.compare_by_id(_Layer(ours, wkt, field="id"), against, tol)

    # Another order, another ring start and direction: identical.
    c = compare([(2, "LINESTRING (0 0, 10 0)"), (1, "POLYGON ((4 4, 4 0, 0 0, 0 4, 4 4))")])
    assert (c["n"], c["differing"], c["beyond_tol"], c["max_diff"], c["mismatch"]) == (2, 0, 0, 0.0, "")
    # A line split into two features of one id matches GDAL's multi-line of the same parts.
    split = [(1, "LINESTRING (0 0, 1 0)"), (1, "LINESTRING (2 0, 3 0)")]
    multi = ref([(1, "MULTILINESTRING ((3 0, 2 0), (0 0, 1 0))")])
    assert compare(split, against=multi)["differing"] == 0
    assert compare(split[:1], against=multi)["beyond_tol"] == 1
    # A reversed line is the same line; a self-intersecting polygon GEOS refuses differs, without failing.
    assert compare([rows[0], (2, "LINESTRING (10 0, 0 0)")])["differing"] == 0
    bowtie = compare([(1, "POLYGON ((0 0, 4 4, 4 0, 0 4, 0 0))"), rows[1]], 1.0)
    assert (bowtie["differing"], bowtie["beyond_tol"]) == (1, 1)
    # Counted in GDAL's features: an id GDAL split into two features counts two.
    two = ref([(1, "LINESTRING (0 0, 1 0)"), (1, "LINESTRING (2 0, 3 0)")])
    c = compare([(1, "LINESTRING (0 0, 1 0)")], 1.0, against=two)
    assert (c["n"], c["differing"], c["beyond_tol"]) == (2, 2, 2)
    # The same vertices joined into one part, or a collinear vertex more on the square: differ.
    assert compare([(1, "LINESTRING (0 0, 1 0, 2 0, 3 0)")], 1.0, against=multi)["beyond_tol"] == 1
    assert compare([(1, "POLYGON ((0 0, 2 0, 4 0, 4 4, 0 4, 0 0))"), rows[1]])["beyond_tol"] == 1
    # A null geometry has no parts: it differs rather than failing the check.
    assert compare([(1, "POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))"), (2, None)], 1.0)["beyond_tol"] == 1
    # A vertex moved by 1e-12 of the line's extent: within 1e-9, beyond 0.
    moved = [rows[0], (2, "LINESTRING (0 0, 10 0.00000000001)")]
    assert (compare(moved, 1e-9)["differing"], compare(moved, 1e-9)["beyond_tol"], compare(moved)["beyond_tol"]) == (1, 0, 1)
    # The same length or area elsewhere differs: a swapped line, a shifted square, a vertex more.
    for wrong in ([rows[0], (2, "LINESTRING (0 0, 0 10)")], [(1, "POLYGON ((1 0, 5 0, 5 4, 1 4, 1 0))"), rows[1]],
                  [rows[0], (2, "LINESTRING (0 0, 5 0, 10 0)")]):
        c = compare(wrong, 0.05)
        assert (c["differing"], c["beyond_tol"]) == (1, 1), (wrong, c)
    assert compare([(1, "POLYGON ((1 0, 5 0, 5 4, 1 4, 1 0))"), rows[1]], 1.0)["max_diff"] == pytest.approx(0.5)
    # Points are compared by their vertex: a moved point differs at a positive tolerance.
    point = ref([(3, "POINT (1 2)")])
    assert compare([(3, "POINT (1 2)")], 0.05, against=point)["differing"] == 0
    assert compare([(3, "POINT (1 3)")], 0.05, against=point)["beyond_tol"] == 1
    # A missing id, no id field, or another CRS puts every feature beyond the tolerance.
    c = compare(rows[:1])
    assert c["mismatch"] == "1 ids in one only" and c["beyond_tol"] == 2
    assert compare(rows, against=gdal)["beyond_tol"] == 0
    assert perf_matrix.compare_by_id(_Layer(rows, wkt), gdal, 0.0)["mismatch"] == "no id field"
    assert perf_matrix.compare_by_id(_Layer(rows, None, field="id"), gdal, 0.0)["mismatch"] == "crs"


def test_netcdf_fixtures_read_north_up_and_windows_need_the_chunks_of_the_south_up_rows(tmp_path):
    """A window's chunks are found in the file's south-up rows; contiguous storage needs the values read."""
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    if gdal.GetDriverByName("netCDF") is None:
        pytest.skip("GDAL without its netCDF driver")
    # North half zeros, south half noise: the chunks of either half differ in size.
    data = np.zeros((3, 1024, 1024), "float32")
    data[:, 512:] = np.random.default_rng(0).standard_normal((3, 512, 1024), dtype="float32")
    chunked, contiguous = tmp_path / "chunked.nc", tmp_path / "contiguous.nc"
    perf_matrix.NetCdf.write(chunked, "NC4", data, (1, 256, 256), "DEFLATE")
    perf_matrix.NetCdf.write(contiguous, "NC", data, None, "NONE")
    ds = gdal.Open(perf_matrix.NetCdf.subdataset(str(chunked)))
    assert ds.GetGeoTransform() == (500000, 10, 0, 5000000, 0, -10)
    assert np.array_equal(ds.ReadAsArray(), data)
    b = gdal.OpenEx(str(chunked), gdal.OF_MULTIDIM_RASTER).GetRootGroup().OpenMDArray("b")

    def chunk_bytes(steps, rows, cols):
        return sum(b.GetRawBlockInfo([t, r, c]).GetSize() for t in steps for r in rows for c in cols)

    # The window (100, 37, 512 x 512) covers raster rows 37-548, the file's rows 475-986: chunk rows 1-3.
    assert windows(1024, 1) == [(100, 37, 512, 512)]
    need = perf_matrix.NetCdf.meta(chunked, "window")["need_bytes"]
    assert need == chunk_bytes(range(3), range(1, 4), range(3)) != chunk_bytes(range(3), range(3), range(3))
    assert perf_matrix.NetCdf.meta(chunked, "band")["need_bytes"] == chunk_bytes([1], range(4), range(4))
    assert perf_matrix.NetCdf.meta(chunked, "full")["need_bytes"] == chunk_bytes(range(3), range(4), range(4))
    assert perf_matrix.NetCdf.meta(contiguous, "window")["need_bytes"] == 3 * 512 * 512 * 4
    assert perf_matrix.NetCdf.meta(contiguous, "band")["need_bytes"] == 1024 * 1024 * 4
    assert perf_matrix.NetCdf.meta(contiguous, "overview") is None  # netCDF has no overviews
    assert all(set(perf_matrix.NetCdf.axes(name)) == {"codec", "dtype", "layout"} for name in perf_matrix.NetCdf.FIXTURES)
    assert perf_matrix.NetCdf.axes("nc4_f32_deflate_c512")["codec"] == "NC4/deflate+shuffle"
    assert perf_matrix.Hdf5.axes("nc4_f32_deflate_c512")["codec"] == "deflate+shuffle"


def test_hdf5_fixtures_are_netcdf_4_files_read_as_stored(tmp_path):
    """A netCDF-4 file named `.h5` opens with GDAL's HDF5 driver, south-up, and a window needs the chunks of its rows unflipped."""
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    if gdal.GetDriverByName("netCDF") is None or gdal.GetDriverByName("HDF5") is None:
        pytest.skip("GDAL without its netCDF or HDF5 driver")
    data = np.zeros((3, 1024, 1024), "float32")
    data[:, 512:] = np.random.default_rng(0).standard_normal((3, 512, 1024), dtype="float32")
    path = tmp_path / "chunked.h5"
    perf_matrix.Hdf5.write(path, "NC4", data, (1, 256, 256), "DEFLATE")
    ds = gdal.Open(perf_matrix.Hdf5.subdataset(str(path)))
    assert ds.GetDriver().ShortName == "HDF5Image"
    assert np.array_equal(ds.ReadAsArray(), data[:, ::-1])
    b = gdal.OpenEx(str(path), gdal.OF_MULTIDIM_RASTER).GetRootGroup().OpenMDArray("b")

    def chunk_bytes(rows):
        return sum(b.GetRawBlockInfo([t, r, c]).GetSize() for t in range(3) for r in rows for c in range(3))

    assert perf_matrix.Hdf5.meta(path, "window")["need_bytes"] == chunk_bytes(range(3)) != chunk_bytes(range(1, 4))


def test_grib_reads_need_the_whole_messages_of_the_bands_read(tmp_path):
    """Each band is one message; a window needs every band's message, `band` only the second's."""
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    if gdal.GetDriverByName("GRIB") is None:
        pytest.skip("GDAL without its GRIB driver")
    src = gdal.GetDriverByName("MEM").Create("", 64, 64, 3, gdal.GDT_Float32)
    src.SetGeoTransform((-1.6, 0.05, 0, 1.6, 0, -0.05))
    src.SetProjection("EPSG:4326")
    for b in range(3):  # messages of different lengths: constant, ramp, noise
        v = [np.zeros((64, 64)), np.arange(64 * 64).reshape(64, 64), np.random.default_rng(0).standard_normal((64, 64))][b]
        src.GetRasterBand(b + 1).WriteArray(v.astype("float32"))
    path = tmp_path / "three.grib2"
    gdal.Translate(str(path), src, format="GRIB", creationOptions=["DATA_ENCODING=SIMPLE_PACKING"])
    lengths = perf_matrix.Grib.messages(path)
    assert len(lengths) == 3 and len(set(lengths)) == 3 and sum(lengths) == path.stat().st_size
    assert perf_matrix.Grib.meta(path, "band")["need_bytes"] == lengths[1]
    assert perf_matrix.Grib.meta(path, "window")["need_bytes"] == perf_matrix.Grib.meta(path, "full")["need_bytes"] == sum(lengths)
    assert perf_matrix.Grib.meta(path, "overview") is None  # GRIB has no overviews
    (tmp_path / "trailing.grib2").write_bytes(path.read_bytes() + b"7777")
    with pytest.raises(ValueError, match="not a GRIB2 message"):
        perf_matrix.Grib.messages(tmp_path / "trailing.grib2")
    # A length shorter than the indicator section, or past the end of the file, is refused.
    for name, n in (("short.grib2", 15), ("cut.grib2", path.stat().st_size + 1)):
        (tmp_path / name).write_bytes(b"GRIB\0\0\0\2" + struct.pack(">Q", n) + path.read_bytes()[16:])
        with pytest.raises(ValueError, match="has a length of"):
            perf_matrix.Grib.messages(tmp_path / name)
    assert all(set(perf_matrix.Grib.axes(name)) == {"codec", "dtype", "layout"} for name in perf_matrix.Grib.FIXTURES)


def test_osm_check_sums_the_ids_of_points_and_ways_given_as_text():
    """`osm_id` and `osm_way_id` are text in both tools; a multipolygon has one of the two, and a `columns` read neither."""
    pa = pytest.importorskip("pyarrow")
    rows = pa.table({"osm_id": ["12", None, "5"], "osm_way_id": [None, "100", None], "name": ["a", "b", None]})
    assert perf_matrix.OsmPbf.check(rows) == (117.0, 3)
    assert perf_matrix.OsmPbf.check(rows.select(["name"])) == (0.0, 3)
    assert all("-latest" not in url for url, _, _ in [*perf_matrix.OsmPbf.DOWNLOADS.values(), perf_matrix.OsmPbf.WARMUP])


def test_vector_ops_polygon_fixture_keeps_the_valid_polygons_only(tmp_path):
    """A self-intersecting ring (a bow tie) is left out; a valid polygon keeps its fields."""
    gdal = pytest.importorskip("osgeo.gdal")
    ogr = pytest.importorskip("osgeo.ogr")
    gdal.UseExceptions()
    if ogr.GetGEOSVersionMajor() == 0:
        pytest.skip("GDAL without GEOS: no ST_IsValid")
    src, dst = tmp_path / "src.fgb", tmp_path / "valid.fgb"
    ds = ogr.GetDriverByName("FlatGeobuf").CreateDataSource(str(src))
    lyr = ds.CreateLayer("data", None, ogr.wkbPolygon)
    lyr.CreateField(ogr.FieldDefn("id", ogr.OFTInteger64))
    lyr.CreateField(ogr.FieldDefn("name", ogr.OFTString))
    for i, wkt in enumerate(["POLYGON ((0 0, 1 0, 1 1, 0 1, 0 0))", "POLYGON ((0 0, 1 1, 1 0, 0 1, 0 0))"]):
        f = ogr.Feature(lyr.GetLayerDefn())
        f["id"], f["name"] = i, f"zone {i}"
        f.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        lyr.CreateFeature(f)
    lyr = ds = None
    perf_matrix.VectorOps.write_valid_polygons(src, dst)
    out = ogr.Open(str(dst))
    assert out.GetLayer(0).GetName() == "data" and [(f["id"], f["name"]) for f in out.GetLayer(0)] == [(0, "zone 0")]
    assert perf_matrix.VectorOps.axes("poly_valid_noindex") == {"codec": "flatgeobuf", "dtype": "polygon", "layout": "no index/valid of 400000"}
    assert perf_matrix.VectorOps.axes("line_noindex") == perf_matrix.FlatGeobuf.axes("line_noindex")


def _codestream(parts: list[tuple[int, int, bool]], tile: int = 512) -> bytes:
    """A JPEG 2000 codestream of 1024 x 1024 pixels in square tiles, with the given tile-parts.

    Args:
        parts: `(tile index, bytes after the SOT marker segment, last)`: a last tile-part's `Psot` is
            0, so that it runs to EOC.
        tile: The tile side, in pixels.

    Returns:
        SOC, SIZ, a COD segment, the tile-parts (each SOT, SOD and zeros) and EOC.
    """
    siz = struct.pack(">HHH8IHBBB", 0xFF51, 41, 0, 1024, 1024, 0, 0, tile, tile, 0, 0, 1, 7, 1, 1)
    out = b"\xff\x4f" + siz + struct.pack(">HH", 0xFF52, 12) + b"\1" * 10
    for tile, n, last in parts:
        out += struct.pack(">HHHIBB", 0xFF90, 10, tile, 0 if last else 12 + n, 0, 1) + b"\xff\x93" + b"\0" * (n - 2)
    return out + b"\xff\xd9"


def test_jpeg2000_needed_bytes_are_the_tile_parts_of_the_tiles_touched(tmp_path):
    """Tile 1 comes in two tile-parts; the last tile-part's `Psot` of 0 runs to EOC; JP2 boxes wrap the codestream."""
    cs = _codestream([(0, 100, False), (1, 50, False), (2, 40, False), (1, 30, False), (3, 60, True)])
    tile_bytes = {0: 112, 1: 62 + 42, 2: 52, 3: 72}
    raw = tmp_path / "tiny.j2k"
    raw.write_bytes(cs)
    jp2 = tmp_path / "tiny.jp2"
    signature, ftyp = struct.pack(">I4sI", 12, b"jP  ", 0x0D0A870A), struct.pack(">I4s4sI4s", 20, b"ftyp", b"jp2 ", 0, b"jp2 ")
    # The codestream box with a 64-bit length, as a writer may give a large one.
    jp2.write_bytes(signature + ftyp + struct.pack(">I4sQ", 1, b"jp2c", 16 + len(cs)) + cs)
    for path in (raw, jp2):
        assert perf_matrix.Jpeg2000.tiles(path) == ((1024, 1024, 0, 0, 512, 512, 0, 0), tile_bytes)
        for access in ("full", "overview"):
            assert perf_matrix.Jpeg2000.meta(path, access)["need_bytes"] == sum(tile_bytes.values())
        x, y, w, h = windows(1024, 1)[0]
        touched = {ty * 2 + tx for ty in range(y // 512, (y + h - 1) // 512 + 1) for tx in range(x // 512, (x + w - 1) // 512 + 1)}
        assert perf_matrix.Jpeg2000.meta(path, "window")["need_bytes"] == sum(tile_bytes[t] for t in touched)
    # A box after the codestream is not the last tile-part's, whose Psot is 0.
    trailing = tmp_path / "trailing.jp2"
    trailing.write_bytes(signature + ftyp + struct.pack(">I4s", 8 + len(cs), b"jp2c") + cs + struct.pack(">I4s", 40, b"xml ") + bytes(32))
    assert perf_matrix.Jpeg2000.tiles(trailing)[1] == tile_bytes
    # In 256-pixel tiles, the window at (100, 37), 512 pixels wide, touches columns and rows 0 to 2.
    fine = tmp_path / "fine.j2k"
    fine.write_bytes(_codestream([(t, 20 + t, False) for t in range(16)], tile=256))
    assert perf_matrix.Jpeg2000.meta(fine, "window")["need_bytes"] == sum(32 + t for t in (0, 1, 2, 4, 5, 6, 8, 9, 10))
    (tmp_path / "none.jp2").write_bytes(signature + ftyp)
    with pytest.raises(ValueError, match="no codestream"):
        perf_matrix.Jpeg2000.tiles(tmp_path / "none.jp2")


def test_jpeg2000_fixtures_parse_as_gdal_writes_them(tmp_path):
    """A file GDAL's JP2OpenJPEG driver writes has the grid it was asked for, and its tile-parts fill its codestream."""
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    if gdal.GetDriverByName("JP2OpenJPEG") is None:
        pytest.skip("GDAL without its JP2OpenJPEG driver")
    path = tmp_path / "small.jp2"
    src = _mem(np, gdal, (np.arange(1024 * 1024) % 251).astype("uint8").reshape(1024, 1024))
    gdal.Translate(str(path), src, format="JP2OpenJPEG", creationOptions=perf_matrix.Jpeg2000.options(512, True))
    grid, parts = perf_matrix.Jpeg2000.tiles(path)
    assert grid[:2] == (1024, 1024) and grid[4:6] == (512, 512) and sorted(parts) == [0, 1, 2, 3]
    assert perf_matrix.Jpeg2000.meta(path, "full")["need_bytes"] == sum(parts.values()) > path.stat().st_size * 0.9
    assert all(set(perf_matrix.Jpeg2000.axes(name)) == {"codec", "dtype", "layout"} for name in perf_matrix.Jpeg2000.FIXTURES)


def test_spawned_keeps_the_function_s_own_timeout_error():
    """A `TimeoutError` raised by the function is re-raised, not taken for the wait's timeout."""
    with pytest.raises(TimeoutError, match="the function's own") as exc:
        perf_matrix._spawned(exec, "raise TimeoutError(\"the function's own\")")
    assert not isinstance(exc.value, perf_matrix.SpawnTimeout)


def test_javascript_readers_read_the_parts_the_python_readers_read():
    """Give a Node.js reader the windows, overview, band, boxes, columns and filter of the case."""
    items = perf_matrix.js_items
    meta = {"size": 4096, "xsize": 4096, "ysize": 4096}
    assert items("geotiff", "threads4", meta) == [{"window": list(w)} for w in windows(4096, 16)]
    assert items("geotiff", "overview", meta) == [{"overview": [512, 512]}]
    assert items("zarr", "full", {"size": 2048}) == [{}]
    assert items("zarr", "band", {"size": 2048}) == [{"band": 6}]
    gp = perf_matrix.GeoParquet
    assert items("geoparquet", "bbox16", {}) == [{"bbox": list(b)} for b in gp.bboxes(16)]
    assert items("geoparquet", "columns", {}) == [{"columns": gp.COLUMNS}]
    assert items("geoparquet", "where", {}) == [{"where": [gp.WHERE_COLUMN, gp.WHERE_BELOW]}]


def test_a_javascript_reader_gets_its_own_ratio_and_values_check_and_its_failure_spares_terrio():
    """Rank a Node.js reader against GDAL apart from terrio, whose ratio its failure leaves alone."""
    row = summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)], terrio_js=[_sample(3)], geotiff_js=[],
                         geotiff_js_error="RuntimeError: geotiff_js: no WebP decoder"))
    assert (row["time_ratio"], row["values"]) == (2, "checksum_match")
    assert (row["terrio_js_ratio"], row["terrio_js_values"]) == (3, "checksum_match")
    assert "geotiff_js_ratio" not in row
    assert summarize(_row(terrio=[_sample(2)], gdal=[_sample(1)], terrio_js=[_sample(3, n=5)]))["terrio_js_values"].startswith("DIFFER")
    text = report([row])
    assert "## JavaScript in Node.js" in text
    assert "terrio_js  x3.00 (1) / x1.50 (1)  local x3.00 (1) / x1.50 (1)" in text
    assert "geotiff_js failed: 1\n  RuntimeError: geotiff_js: no WebP decoder (1): u8_none/window/local" in text


def test_a_javascript_reader_is_ranked_against_gdal_when_terrio_failed():
    """Keep a Node.js reader's GDAL ratio in the report when terrio's Python samples failed or are partial."""
    failed = summarize(_row(terrio=[], gdal=[_sample(1)], terrio_js=[_sample(3)], terrio_error="RuntimeError: boom"))
    partial = summarize(_row(fixture="u8_deflate", terrio=[_sample(100)], gdal=[_sample(1), _sample(1)],
                             terrio_js=[_sample(3), _sample(3)], terrio_error="timeout: over 120 s"))
    assert "time_ratio" not in failed and "time_ratio" not in partial
    assert failed["terrio_js_ratio"] == partial["terrio_js_ratio"] == 3
    text = report([failed, partial])
    # Both cases count for the GDAL ratio; neither for terrio's Python time, the partial one's
    # 100 s median included.
    assert "terrio_js  x3.00 (2) / - (0)  local x3.00 (2) / - (0)" in text
    complete = summarize(_row(fixture="u8_lzw", terrio=[_sample(2)], gdal=[_sample(1)], terrio_js=[_sample(3)]))
    assert "terrio_js  x3.00 (3) / x1.50 (1)" in report([failed, partial, complete])


def test_a_differing_base_build_keeps_the_javascript_readers_python_ratio():
    """Compare a Node.js reader with terrio's Python time when only the base build's values differ."""
    row = summarize(_row(fixture="u8_lzw", terrio=[_sample(2)], gdal=[_sample(1)], base=[_sample(2, n=5)], terrio_js=[_sample(3)]))
    assert row["values"].startswith("DIFFER: base ")
    assert "terrio_js  x3.00 (1) / x1.50 (1)" in report([row])


def _node_tool(tool, *paths):
    """Skip a test without Node.js or the JavaScript builds and libraries it reads with.

    Args:
        tool: The Node.js reader.
        *paths: Files under js/ that it needs.
    """
    import shutil

    js = Path(perf_matrix.__file__).resolve().parents[1] / "js"
    missing = [p for p in paths if not (js / p).exists()]
    if not shutil.which("node") or missing:
        pytest.skip(f"{tool} needs node" + "".join(f" and js/{p}" for p in missing))


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="the Node.js readers count bytes and memory from /proc")
@pytest.mark.parametrize("cold", [False, True])
@pytest.mark.parametrize("tool, needs", [("terrio_js", "pkg-node/cog/terrio.js"), ("terrio_js_full", "pkg-node/terrio.js"),
                                         ("geotiff_js", "node_modules/geotiff")])
def test_a_javascript_reader_reads_the_values_gdal_reads(tmp_path, monkeypatch, tool, needs, cold):
    """Hash a Node.js reader's windows and overview exactly as GDAL's, warm or from an evicted file.

    Args:
        tmp_path: The fixture directory.
        monkeypatch: The JavaScript builds' directory.
        tool: The Node.js reader.
        needs: What it reads with.
        cold: Whether the fixture leaves the page cache between the warm-up and the read.
    """
    _node_tool(tool, needs)
    gdal = pytest.importorskip("osgeo.gdal")
    import numpy as np

    gdal.UseExceptions()
    # 2048 x 2048 in 256-pixel tiles: overviews down to 256 x 256, the 8x decimation's
    mem = gdal.GetDriverByName("MEM").Create("", 2048, 2048, 2, gdal.GDT_UInt16)
    for b in (1, 2):
        mem.GetRasterBand(b).WriteArray(np.arange(2048 * 2048, dtype="uint16").reshape(2048, 2048) * b)
    opts = ["COMPRESS=DEFLATE", "PREDICTOR=2", "BLOCKSIZE=256", "OVERVIEW_RESAMPLING=AVERAGE"]
    gdal.Translate(str(tmp_path / "dem.tif"), mem, format="COG", creationOptions=opts)
    gdal.Translate(str(tmp_path / "_warmup.tif"), mem, format="COG", creationOptions=opts)
    monkeypatch.setenv("TERRIO_JS_PKG", str(Path(perf_matrix.__file__).resolve().parents[1] / "js" / "pkg-node"))
    for access in ("windows16", "overview", "threads2"):
        meta = perf_matrix.GeoTiff.meta(tmp_path / "dem.tif", "threads4" if access == "threads2" else access)
        spec = {"format": "geotiff", "src": str(tmp_path / "dem.tif"), "access": access, "meta": meta}
        ref, js = perf_matrix.worker({**spec, "tool": "gdal"}), perf_matrix.js_worker({**spec, "tool": tool, "cold": cold})
        assert (js["digest"], js["n"]) == (ref["digest"], ref["n"]) and js["read_bytes"] > 0 and js["rss_mb"] > 0
        # The fixture's pages and the block-device bytes, which the runner rejects a cold sample without
        assert all(k in js for k in ("cache_pages", "resident_before", "resident_after", "disk_bytes")) == cold


def test_the_worker_runs_a_javascript_reader_in_node(monkeypatch):
    """Hand a Node.js reader's sample to `js_worker`, not to the format's Python readers.

    Args:
        monkeypatch: The Node.js sample.
    """
    monkeypatch.setattr(perf_matrix, "js_worker", lambda spec: {"node": spec["tool"]})
    for tool in perf_matrix.JS_NAMES:
        assert perf_matrix.worker({"format": "geotiff", "tool": tool, "src": "/x.tif", "access": "window", "meta": {}}) == {"node": tool}


def test_a_javascript_sample_writes_its_values_in_the_runner_s_directory(tmp_path, monkeypatch):
    """Write Node.js's values in the directory the runner owns and removes, and leave it there.

    Args:
        tmp_path: The runner's values directory.
        monkeypatch: A stand-in for Node.js.
    """
    import numpy as np

    def node(cmd, **kwargs):
        job = json.loads(cmd[-1])
        np.arange(4, dtype="uint8").tofile(job["out"])
        line = {"init_s": 0, "open_s": 0, "read_s": 0, "open_bytes": 0, "read_bytes": 4, "t0": 0, "rss_mb": 1,
                "items": [{"dtype": "uint8", "shape": [1, 2, 2]}]}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(line) + "\n", "")

    monkeypatch.setattr(perf_matrix.subprocess, "run", node)
    spec = {"format": "geotiff", "tool": "terrio_js", "src": "/data/x.tif", "access": "full", "meta": {}, "values_dir": str(tmp_path)}
    r = perf_matrix.js_worker(spec)
    assert (r["n"], r["sum"]) == (4, 6) and (tmp_path / "values").exists()


def test_a_javascript_reader_reads_an_s3_source_as_the_servers_path_style_url(tmp_path, monkeypatch):
    """Give Node.js the harness's endpoint and bucket as an unsigned URL, for the fixture and its warm-up file.

    Args:
        tmp_path: The runner's values directory.
        monkeypatch: The S3 sample's endpoint, and a stand-in for Node.js.
    """
    import numpy as np

    jobs = []

    def node(cmd, **kwargs):
        jobs.append(json.loads(cmd[-1]))
        np.arange(4, dtype="uint8").tofile(jobs[-1]["out"])
        line = {"init_s": 0, "open_s": 0, "read_s": 0, "open_bytes": 0, "read_bytes": 4, "t0": 0, "rss_mb": 1,
                "items": [{"dtype": "uint8", "shape": [1, 2, 2]}]}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(line) + "\n", "")

    monkeypatch.setattr(perf_matrix.subprocess, "run", node)
    monkeypatch.setenv("AWS_S3_ENDPOINT", "127.0.0.1:8123")
    assert perf_matrix.js_url("s3://perf-matrix/x.tif") == "http://127.0.0.1:8123/perf-matrix/x.tif"
    assert perf_matrix.js_url("http://127.0.0.1:1/x.tif") == "http://127.0.0.1:1/x.tif" and perf_matrix.js_url("/d/x.tif") == "/d/x.tif"
    spec = {"format": "geotiff", "tool": "terrio_js_full", "src": "s3://perf-matrix/x.tif", "access": "full", "meta": {}, "values_dir": str(tmp_path)}
    perf_matrix.js_worker(spec)
    assert (jobs[0]["src"], jobs[0]["warm"]) == ("http://127.0.0.1:8123/perf-matrix/x.tif", "http://127.0.0.1:8123/perf-matrix/_warmup.tif")
    with pytest.raises(RuntimeError, match="public S3"):  # no unsigned AWS reads of the real buckets
        perf_matrix.js_worker({**spec, "local_copy": "/d/x.tif"})


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="eviction counts pages through mincore")
def test_a_cold_node_run_evicts_the_fixture_between_the_warm_up_and_the_read(tmp_path, monkeypatch):
    """Answer `go` only after the fixture left the page cache, and return the eviction's counts."""
    import shutil

    if not shutil.which("node"):
        pytest.skip("needs node")
    fixture = tmp_path / "x.bin"
    fixture.write_bytes(b"x" * (2 * os.sysconf("SC_PAGE_SIZE")))
    # What matrix.mjs does around the read: say ready, wait for a line, print the sample. The
    # eviction leaves a marker, which the script looks for when the line arrives.
    marker, evict = tmp_path / "evicted", perf_matrix.evict

    def evict_and_mark(path):
        counts = evict(path)
        marker.touch()
        return counts

    monkeypatch.setattr(perf_matrix, "evict", evict_and_mark)
    script = ('console.log("ready"); process.stdin.once("data", () => { '
              f'console.log(JSON.stringify({{ evicted_before_go: require("fs").existsSync({json.dumps(str(marker))}) }})); process.exit(0); }});')
    code, out, err, cold = perf_matrix._run_node(["node", "-e", script], None, str(fixture))
    assert (code, json.loads(out), err) == (0, {"evicted_before_go": True}, "")
    assert cold["cache_pages"] >= 2 and set(cold) == {"cache_pages", "resident_before", "resident_after"}
    # Without a cold path nothing is evicted or awaited
    code, out, _, cold = perf_matrix._run_node(["node", "-e", 'console.log("{}")'], None, None)
    assert (code, json.loads(out), cold) == (0, {}, {})


def test_the_report_ranks_a_javascript_reader_by_each_source_it_read():
    """List a Node.js reader's cold and S3 cases beside its local and HTTP ones, the full module apart from the lean one."""
    def sample(t, source):
        return {**_sample(t), "requests": 1, "rounds": 1} if source in ("http", "s3") else _sample(t)

    rows = [summarize(_row(source=source, terrio=[sample(2, source)], gdal=[sample(1, source)], terrio_js=[sample(3, source)],
                           terrio_js_full=[sample(4, source)]))
            for source in ("local", "cold", "http", "s3")]
    text = report(rows)
    assert "terrio_js  x3.00 (4) / x1.50 (4)  local x3.00 (1) / x1.50 (1)  cold x3.00 (1) / x1.50 (1)  http x3.00 (1) / x1.50 (1)  s3 x3.00 (1) / x1.50 (1)" in text
    assert "terrio_js_full x4.00 (4) / x2.00 (4)" in text


def test_a_rust_api_sample_gets_its_own_ratio_and_values_check():
    """The `rust` tool's samples are checked against GDAL's as terrio's, and its time divides terrio's."""
    row = summarize(_row(terrio=[_sample(3)], gdal=[_sample(1)], rust=[_sample(2)]))
    assert (row["time_ratio"], row["rust_ratio"], row["values"]) == (3, 1.5, "checksum_match")
    text = report([row])
    assert "## terrio's Python module against its Rust API" in text and "x1.50" in text
    assert summarize(_row(terrio=[_sample(3)], gdal=[_sample(1)], rust=[_sample(2, n=5)]))["values"].startswith("DIFFER: rust n 5")
    # A failed Rust sample drops only its own ratio, and is listed in its section.
    failed = summarize(_row(terrio=[_sample(3)], gdal=[_sample(1)], rust=[], rust_error="RuntimeError: perf_matrix_reader exit 1: no such file"))
    assert failed["time_ratio"] == 3 and "rust_ratio" not in failed and failed["values"] == "checksum_match"
    assert "the Rust API failed: 1" in report([failed]) and "no such file" in report([failed])


def test_rust_spec_lists_the_reads_of_the_formats_reader():
    """The Rust program reads what the format's reader reads, in order: windows, an overview, a band, bboxes, columns, SQL."""
    meta = {"size": 4096, "xsize": 4096, "ysize": 4000}
    spec = perf_matrix.rust_spec({"format": "geotiff", "src": "/d/u8_none.tif", "access": "windows16", "meta": meta})
    assert spec["kind"] == "raster" and spec["threads"] == 0 and spec["warm"] == "/d/_warmup.tif"
    assert spec["items"] == [{"window": list(w)} for w in windows(4096, 16)]
    threaded = perf_matrix.rust_spec({"format": "geotiff", "src": "/d/u8_none.tif", "access": "threads8", "meta": meta})
    assert threaded["threads"] == 8 and threaded["items"] == spec["items"]
    overview = perf_matrix.rust_spec({"format": "geotiff", "src": "/d/u8_none.tif", "access": "overview", "meta": meta})
    assert overview["items"] == [{"size": [512, 500]}]
    assert perf_matrix.rust_spec({"format": "zarr", "src": "http://h/v3.zarr", "access": "band", "meta": meta})["items"] == [{"bands": [6]}]
    assert perf_matrix.rust_spec({"format": "zarr", "src": "http://h/v3.zarr", "access": "full", "meta": meta})["warm"] == "http://h/_warmup.zarr"
    gp = perf_matrix.GeoParquet
    bbox = perf_matrix.rust_spec({"format": "geoparquet", "src": "/d/p.parquet", "access": "bbox16", "meta": {}})
    assert bbox["kind"] == "table" and bbox["items"] == [{"bbox": list(b)} for b in gp.bboxes(16)]
    assert perf_matrix.rust_spec({"format": "geoparquet", "src": "/d/p.parquet", "access": "columns", "meta": {}})["items"] == [{"columns": gp.COLUMNS}]
    where = perf_matrix.rust_spec({"format": "geoparquet", "src": "s3://b/p.parquet", "access": "where", "meta": {}})
    assert where["items"] == [{"sql": f"SELECT * FROM p WHERE {gp.WHERE}"}]


def test_warped_vrt_reads_rows_of_tiles_with_a_handle_per_thread(tmp_path, monkeypatch):
    """A warped VRT's item is a row of adjacent tiles; threads read whole rows, and the Rust program the same rows.

    Its read needs some of the source's blocks; terrio reads the same values in one thread or
    several, as many as GDAL and close to its sum (its warp samples otherwise: see `WarpedVrt`).

    Args:
        tmp_path: Isolated fixture directory.
        monkeypatch: Scoped size and fixture replacements.
    """
    pytest.importorskip("osgeo.gdal")
    pytest.importorskip("terrio.rio")
    vrt = perf_matrix.WarpedVrt
    for name, value in {"SRC": (1024, 512), "TILE": 40, "ROWS": 4, "PER_ROW": 5, "FIXTURES": {"rgb_lzw_band_strip128": ["BLOCKYSIZE=128"]}}.items():
        monkeypatch.setattr(vrt, name, value)
    vrt.make(tmp_path)
    path = tmp_path / "rgb_lzw_band_strip128.vrt"
    meta = vrt.meta(path, "threads4")
    assert 0 < meta["need_bytes"] < (tmp_path / "rgb_lzw_band_strip128_src.tif").stat().st_size
    rows = vrt.rows(meta)
    assert len(rows) == 4 and all(len(r) == 5 and r[1][0] - r[0][0] == 40 and len({w[1] for w in r}) == 1 for r in rows)
    spec = perf_matrix.rust_spec({"format": "warped-vrt", "src": str(path), "access": "threads2", "meta": meta})
    assert spec["threads"] == 2 and spec["items"] == [{"windows": [list(w) for w in r]} for r in rows]
    assert spec["warm"] == str(tmp_path / "_warmup.vrt")
    samples = {(tool, access): perf_matrix.worker({"format": "warped-vrt", "tool": tool, "src": str(path), "access": access, "meta": meta})
               for tool, access in (("gdal", "tiles"), ("terrio", "tiles"), ("terrio", "threads2"))}
    one, many, gdal = samples["terrio", "tiles"], samples["terrio", "threads2"], samples["gdal", "tiles"]
    assert many["digest"] == one["digest"]
    # terrio's grid-invariant sampling puts some values a few levels off GDAL's.
    assert one["n"] == gdal["n"] == 4 * 5 * 3 * 40 * 40 and math.isclose(one["sum"], gdal["sum"], rel_tol=1e-4)


@pytest.mark.parametrize("tool", ["terrio", "gdal", "odc_geo"])
@pytest.mark.parametrize("access", ["numpy", "dask", "dask_window"])
def test_xarray_reprojections_agree_with_rioxarray(tmp_path, monkeypatch, tool, access):
    """Each tool warps the mirrored DEM onto the same grid, within the tolerance of rioxarray's values.

    Args:
        tmp_path: The DEM's directory.
        monkeypatch: A scoped size and environment.
        tool: The tool.
        access: The case.
    """
    np = pytest.importorskip("numpy")
    gdal = pytest.importorskip("osgeo.gdal")
    for module in ("terrio.xarray", "rioxarray", "dask.array", *(["odc.geo.xr"] if tool == "odc_geo" else [])):
        pytest.importorskip(module)
    if not pytest.importorskip("rasterio").__gdal_version__.startswith("3.13."):
        pytest.skip("rasterio's GDAL has another kernel than the one terrio runs")
    monkeypatch.setattr(perf_matrix.XarrayReproject, "CHUNK", 200)
    monkeypatch.setenv("TERRIO_GDAL_COMPAT", "3.13")  # restored after the test: the reader sets it
    with gdal.GetDriverByName("GTiff").Create(str(tmp_path / "dem.tif"), 400, 400, 1, gdal.GDT_Float32) as ds:
        ds.SetGeoTransform((500000, 10, 0, 5000000, 0, -10))
        ds.SetProjection("EPSG:32631")
        ds.GetRasterBand(1).WriteArray(perf_matrix.terrain(np, 400, 1, "float32")[0])
    meta = perf_matrix.XarrayReproject.meta(tmp_path / "dem.tif", access)
    r = perf_matrix.worker({"format": "xarray-reproject", "tool": tool, "src": meta["path"], "access": access, "meta": meta})
    assert r["sum"] == 0 and (r["n"] == WIN * WIN if access == "dask_window" else r["n"] > 0.9 * 800 * 800)
    assert tool == "gdal" or (r["compare"]["mismatch"], r["compare"]["beyond_tol"]) == ("", 0)


@pytest.mark.parametrize("tool", ["terrio", "gdal"])
@pytest.mark.parametrize("access", ["zonal", "time_mean", "next_zone", "merge_days", "windows"])
def test_time_cubes_agree_with_gdal(tmp_path, monkeypatch, tool, access):
    """A small cube's results equal those computed from GDAL's reads, and hold values and NaN."""
    np = pytest.importorskip("numpy")
    for module in ("osgeo.gdal", "terrio.xarray", "dask.array", "shapely"):
        pytest.importorskip(module)
    cube = perf_matrix.StacCube
    monkeypatch.setattr(cube, "FIXTURES", {"small": (3, 512)})
    monkeypatch.setattr(cube, "CHUNK", 256)
    cube.make(tmp_path)
    meta = cube.meta(tmp_path / "small.json", access)
    assert 0 < meta["need_bytes"] < 10 * sum(f.stat().st_size for f in tmp_path.glob("small-*.tif"))
    r = perf_matrix.worker({"format": "stac-cube", "tool": tool, "src": meta["path"], "access": access, "meta": meta})
    assert r["sum"] == 0 and r["n"] == {"zonal": 3 * 16, "windows": 16 * 256**2}.get(access, 512**2)
    assert tool == "gdal" or (r["compare"]["mismatch"], r["compare"]["beyond_tol"]) == ("", 0)
    items = json.loads((tmp_path / "small.json").read_text())
    out = cube.op(tool, access)(items, f"{tmp_path}/")
    assert np.isfinite(out).any() and (access == "zonal" or np.isnan(out).any())


def test_a_time_cube_that_differs_from_gdals_is_seen():
    np = pytest.importorskip("numpy")
    ref = np.array([[1.0, np.nan, 3.0]])
    compare = perf_matrix.StacCube.compare
    assert compare(ref.copy(), ref, 0.0)["beyond_tol"] == 0
    assert compare(ref + 0.5, ref, 0.1)["beyond_tol"] == 2
    assert compare(np.nan_to_num(ref), ref, 0.1)["mismatch"] == "NaN"
    assert compare(np.nan_to_num(ref), ref, 0.1, edge=0.3)["mismatch"] == "NaN"
    edge_nan = compare(np.nan_to_num(ref), ref, 0.1, edge=0.4)
    assert (edge_nan["differing"], edge_nan["beyond_tol"]) == (1, 0)
    assert perf_matrix._compare_values(edge_nan) == "within_tol"
    assert compare(np.array([[1.5, 0.0, 3.0]]), ref, 0.1, edge=0.4)["beyond_tol"] == 2
    assert compare(ref + 0.5, ref, 0.1, edge=0.4)["beyond_tol"] == 2
    assert compare(ref[:, :2], ref, 0.1)["beyond_tol"] == ref.size


def test_arrays_compare_by_pixel_and_allow_a_rounded_footprint_edge():
    """A value beyond the tolerance counts; NaN in one array only does past 1 pixel in 100,000."""
    np = pytest.importorskip("numpy")
    xr = pytest.importorskip("xarray")
    ref = xr.DataArray(np.ones((500, 500), "float32"), dims=("y", "x"), coords={"y": np.arange(500.0), "x": np.arange(500.0)})
    out = ref.copy(deep=True)
    out[0, 0], out[0, 1], out[1, 0] = np.nan, 1.5, 9
    c = perf_matrix.compare_arrays(out, ref, 1.0)
    assert (c["differing"], c["beyond_tol"], c["max_diff"], c["mismatch"]) == (3, 1, 8.0, "")
    out[2, :3] = np.nan
    assert perf_matrix.compare_arrays(out, ref, 1.0)["beyond_tol"] == 1 + 4
    assert perf_matrix.compare_arrays(out[:5], ref, 1.0)["beyond_tol"] == ref.size
    assert perf_matrix.compare_arrays(ref.assign_coords(x=ref.x + 0.5), ref, 1.0)["mismatch"] == "pixel centres"


def test_terrio_is_set_against_the_best_tool_of_the_run():
    """The report sets terrio against the lowest time and memory of the other tools with matching values."""
    same = {"n": 4, "differing": 0, "beyond_tol": 0, "max_diff": 0.0, "tol": 1.0, "mismatch": ""}

    def sample(seconds, mb, **kw):
        return {"init_s": 0, "open_s": 0, "read_s": seconds, "open_bytes": 0, "read_bytes": 0, "rss_mb": mb, "sum": 0.0, "n": 4, "digest": None, **kw}

    row = {"format": "xarray-reproject", "fixture": "f32_none", "access": "dask", "source": "local", "need_bytes": 0, "codec": "NONE",
           "dtype": "float32", "layout": "", "terrio": [sample(4, 900, compare=same)], "gdal": [sample(2, 300)]}
    fast = summarize({**row, "odc_geo": [sample(1, 600, compare=same)]})
    assert fast["odc_geo_ratio"] == 0.5 and fast["odc_geo_values"] == "exact"
    assert "f32_none/dask: 4000 ms vs odc_geo 1000 x4.00, 900 MB vs gdal 300 x3.00" in report([fast])
    wrong = summarize({**row, "odc_geo": [sample(1, 600, compare={**same, "differing": 2, "beyond_tol": 2, "max_diff": 5.0})]})
    text = report([wrong])
    assert wrong["values"] == "exact" and "f32_none/dask: odc_geo DIFFER: 2 of 4 values beyond 1 (max 5)" in text
    assert "4000 ms vs gdal 2000 x2.00" in text
    wrong = summarize({**row, "terrio": [sample(4, 900, compare={**same, "differing": 2, "beyond_tol": 2})], "odc_geo": [sample(1, 600, compare=same)]})
    assert "against the best other tool" not in report([wrong])  # terrio's own values differ
    failed = summarize({**row, "odc_geo_error": "ModuleNotFoundError: No module named 'odc'"})
    assert failed["time_ratio"] == 2 and "odc_geo ModuleNotFoundError" in report([failed])


_FAKE_READER = """
import io, json, sys
import numpy as np

spec = json.loads(sys.argv[1])
if spec["src"].endswith("fail.tif"):
    sys.exit("perf_matrix_reader: no such file")
if spec["src"].endswith("gone.tif"):  # dies after `ready`, its standard input closed: the worker's "go" meets a broken pipe
    import os
    os.close(0)
    print("ready", flush=True)
    sys.exit("perf_matrix_reader: died before go")
print("ready", flush=True)
sys.stdin.readline()
print(json.dumps({"init_s": 0.5, "open_s": 0.25, "read_s": 2.0, "io": [[100, 7], [140, 7], [1140, 9]], "rss_mb": 12.0}), flush=True)
if spec["src"].endswith("short.tif"):  # dies in the middle of a value frame
    sys.stdout.buffer.write((1000).to_bytes(8, "little") + bytes(10))
    sys.stdout.flush()
    sys.exit("perf_matrix_reader: killed mid-frame")
for i, item in enumerate(spec["items"]):
    x, y, w, h = item["window"]
    buf = io.BytesIO()
    np.save(buf, np.full((1, h, w), i + 1, "uint16"))
    sys.stdout.buffer.write(len(buf.getvalue()).to_bytes(8, "little") + buf.getvalue())
"""


def test_the_rust_worker_times_the_programs_reads_and_checks_its_values_here(tmp_path, monkeypatch):
    """The worker takes the program's times, bytes and memory, and digests the values it sends as terrio's."""
    np = pytest.importorskip("numpy")
    program = tmp_path / "perf_matrix_reader"
    program.write_text(f"#!{sys.executable}\n{_FAKE_READER}")
    program.chmod(0o755)
    monkeypatch.setenv("PERF_MATRIX_RUST", str(program))
    meta = {"size": 2048, "xsize": 2048, "ysize": 2048}
    r = perf_matrix.worker({"format": "geotiff", "tool": "rust", "src": "/d/u16.tif", "access": "windows16", "meta": meta})
    arrays = [np.full((1, WIN, WIN), i + 1, "uint16") for i in range(16)]
    assert (r["init_s"], r["open_s"], r["read_s"], r["rss_mb"]) == (0.5, 0.25, 2.0, 12.0)
    assert (r["open_bytes"], r["read_bytes"]) == (40, 1000)  # rchar, local
    assert (r["sum"], r["n"], r["digest"]) == (sum(perf_matrix.checksum(a)[0] for a in arrays), 16 * WIN * WIN, perf_matrix.digest(arrays))
    assert isinstance(r["t0"], float)
    remote = perf_matrix.worker({"format": "geotiff", "tool": "rust", "src": "http://h/u16.tif", "access": "window", "meta": meta})
    assert (remote["open_bytes"], remote["read_bytes"]) == (0, 0)  # the runner counts what the server sent
    with pytest.raises(RuntimeError, match="exit 1: perf_matrix_reader: no such file"):
        perf_matrix.worker({"format": "geotiff", "tool": "rust", "src": "/d/fail.tif", "access": "window", "meta": meta})
    with pytest.raises(RuntimeError, match="exit 1: perf_matrix_reader: killed mid-frame"):
        perf_matrix.worker({"format": "geotiff", "tool": "rust", "src": "/d/short.tif", "access": "window", "meta": meta})
    with pytest.raises(RuntimeError, match="exit 1: perf_matrix_reader: died before go"):
        perf_matrix.worker({"format": "geotiff", "tool": "rust", "src": "/d/gone.tif", "access": "window", "meta": meta})


@pytest.mark.parametrize("args", [["--format", "grib"], ["--format", "geotiff", "--memory-max", "512"]])
def test_rust_is_refused_for_other_formats_and_under_a_memory_cap(monkeypatch, tmp_path, args):
    monkeypatch.setattr(sys, "argv", ["perf_matrix.py", "run", "--dir", str(tmp_path), "--rust", str(tmp_path / "reader"), *args])
    with pytest.raises(SystemExit) as exc:
        perf_matrix.main()
    assert exc.value.code == 2


def test_rust_is_refused_without_proc(tmp_path, monkeypatch):
    """Refuse `--rust` where `/proc` is missing, for an HTTP source too: the program reads it.

    Args:
        tmp_path: Isolated results directory.
        monkeypatch: Scoped dependency replacements.
    """
    fake = SimpleNamespace(FIXTURES={"a": None}, ACCESS=["full"], EXT=".tif", meta=lambda *_: {"need_bytes": 1},
                           axes=lambda _: {"codec": "none", "dtype": "uint8", "layout": "cog"})
    monkeypatch.setitem(perf_matrix.FORMATS, "fake", fake)
    monkeypatch.setattr(perf_matrix, "machine", lambda: {"machine": {"on_ac": True}})
    monkeypatch.setattr(perf_matrix, "PROC_IO", tmp_path / "no-proc-io")
    monkeypatch.setattr(perf_matrix.subprocess, "run", lambda *_a, **_k: pytest.fail("no worker may run"))
    with pytest.raises(SystemExit, match="--rust"):
        perf_matrix.run(SimpleNamespace(format="fake", dir=tmp_path, latency_ms=0, threads=1, only=None, quick=True, samples=1,
                                        base=None, out=tmp_path / "results.jsonl", source=["http"], allow_battery=False,
                                        access=None, timeout=10, rust=tmp_path / "reader"))


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="PR_SET_PDEATHSIG is Linux's")
def test_the_rust_program_dies_with_its_worker(tmp_path):
    """A worker killed on timeout takes the Rust API's program with it, as `Cli`'s commands."""
    import signal

    pid_file, program = tmp_path / "pid", tmp_path / "perf_matrix_reader"
    program.write_text(f"#!/bin/sh\necho $$ > {shlex.quote(str(pid_file))}\nexec sleep 60\n")
    program.chmod(0o755)
    spec = json.dumps({"format": "geotiff", "tool": "rust", "src": "/d/u16.tif", "access": "full", "meta": {}})
    code = f"import json, sys; sys.path.insert(0, sys.argv[1]); import perf_matrix; perf_matrix.worker(json.loads({spec!r}))"
    worker = subprocess.Popen([sys.executable, "-c", code, str(Path(perf_matrix.__file__).parent)],
                              env={**os.environ, "PERF_MATRIX_RUST": str(program)})
    try:
        for _ in range(100):
            if pid_file.exists() and pid_file.read_text().strip():
                break
            time.sleep(0.05)
        pid = int(pid_file.read_text())
        worker.kill()  # as the runner's timeout does
        worker.wait()
        for _ in range(100):
            try:  # a zombie, killed but not reaped yet, is dead
                if Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] == "Z":
                    break
            except FileNotFoundError:
                break
            time.sleep(0.05)
        else:
            os.kill(pid, signal.SIGKILL)
            pytest.fail("the program outlived its worker")
    finally:
        worker.kill()


def test_workers_run_with_one_blas_thread_unless_the_user_set_more():
    env = {"PATH": "/bin", "OPENBLAS_NUM_THREADS": "8"}
    assert single_blas_threads(env) == {"PATH": "/bin", "OMP_NUM_THREADS": "1", "OPENBLAS_NUM_THREADS": "8"}
    assert env == {"PATH": "/bin", "OPENBLAS_NUM_THREADS": "8"}  # the caller's environment is left alone
    assert single_blas_threads({"OMP_NUM_THREADS": ""})["OMP_NUM_THREADS"] == "1"  # empty counts as unset
