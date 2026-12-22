"""Tests of scripts/bench_timed.py: a run's results recorded, and timed.json built from them."""

import datetime as dt
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bench_timed as bt

MACHINE = {"machine": {"cpu": "AMD EPYC 9V74 80-Core Processor", "threads": 4}}


def result(fixture, access, source, terrio=0.2, gdal=0.4, **extra):
    r = {"format": "geotiff-write", "fixture": fixture, "access": access, "source": source}
    if terrio is not None:
        r["terrio"] = {"total_s": terrio}
    else:
        r["terrio_error"] = "timeout: over 120 s"
    r["gdal"] = {"total_s": gdal}
    if terrio is not None:
        r["time_ratio"], r["values"] = terrio / gdal, "exact"
    r.update(extra)
    return r


def write(out, cell, results):
    out.mkdir(exist_ok=True)
    (out / f"{cell}.jsonl").write_text("".join(json.dumps(r) + "\n" for r in [MACHINE, *results]))


def test_a_run_is_recorded_by_cell_and_a_failed_tool_is_none(tmp_path):
    out = tmp_path / "out"
    write(out, "t1", [result("u16", "gtiff", "local"), result("u16", "cog", "local", terrio=None)])
    write(out, "t2", [result("z", "full", "http", terrio=0.1, gdal=0.5)])
    path = bt.record(out, "a" * 40, tmp_path / "data", url="https://run",
                     now=dt.datetime(2026, 12, 19, 15, 50, tzinfo=dt.timezone.utc))
    assert path.name == "2026-12-19T155000Z-aaaaaaaaaaaa.json"
    rec = json.loads(path.read_text())
    assert rec["cpu"] == "AMD EPYC 9V74 80-Core Processor" and rec["threads"] == 4 and rec["url"] == "https://run"
    assert rec["cells"] == {
        "t1 geotiff-write u16 gtiff local": [0.2, 0.4, 0.5, None, "exact"],
        "t1 geotiff-write u16 cog local": [None, 0.4, None, None, None],
        "t2 geotiff-write z full http": [0.1, 0.5, 0.2, None, "exact"],
    }


def test_the_counts_of_a_remote_read_are_kept(tmp_path):
    out = tmp_path / "out"
    remote = result("u16_6dates", "zonal", "http")
    remote["terrio"] |= {"requests": 95, "read_bytes": 34_000_000, "rss_mb": 298.7}
    write(out, "t7a", [remote])
    cells, _ = bt.rows(out)
    assert cells == {"t7a geotiff-write u16_6dates zonal http": [0.2, 0.4, 0.5, [95, 34_000_000, 299], "exact"]}


def test_a_tool_that_fails_after_a_sample_has_no_time(tmp_path):
    out = tmp_path / "out"
    gdal_partial = result("u16", "tiles", "local", terrio=0.2, gdal=0.4, gdal_error="timeout: over 120 s")
    del gdal_partial["time_ratio"], gdal_partial["values"]
    terrio_partial = result("u16_6dates", "zonal", "http", terrio=0.2, gdal=0.4, terrio_error="timeout: over 120 s")
    terrio_partial["terrio"] |= {"requests": 95, "read_bytes": 34_000_000, "rss_mb": 298.7}
    del terrio_partial["time_ratio"], terrio_partial["values"]
    write(out, "t5a", [gdal_partial])
    write(out, "t7a", [terrio_partial])
    assert bt.rows(out)[0] == {
        "t5a geotiff-write u16 tiles local": [0.2, None, None, None, None],
        "t7a geotiff-write u16_6dates zonal http": [None, 0.4, None, None, None],
    }


def test_another_output_than_gdal_s_is_recorded(tmp_path):
    out = tmp_path / "out"
    write(out, "t5a", [result("u16", "tiles", "local", values="DIFFER: terrio n 1 sum 2 vs gdal n 1 sum 3")])
    assert bt.rows(out)[0]["t5a geotiff-write u16 tiles local"][4].startswith("DIFFER")


def test_two_runs_of_one_commit_are_both_kept_oldest_first(tmp_path):
    out, data = tmp_path / "out", tmp_path / "data"
    write(out, "t1", [result("u16", "gtiff", "local")])
    for hour in (16, 15):
        bt.record(out, "b" * 40, data, now=dt.datetime(2026, 12, 19, hour, tzinfo=dt.timezone.utc))
    doc = bt.history(data)
    assert [r["time"] for r in doc["runs"]] == ["2026-12-19T15:00:00Z", "2026-12-19T16:00:00Z"]
    assert json.loads((data / "timed.json").read_text()) == doc


def test_the_page_links_only_to_http_urls():
    """Each link of the dashboard is a fixed https:// address, or a URL from the data checked to be
    http(s): the data can come from any repository or URL, and a javascript: link would run there."""
    page = (Path(__file__).resolve().parents[2] / "docs" / "bench" / "index.html").read_text(encoding="utf-8")
    for line in page.splitlines():
        for value in re.findall(r"\.href = ([^;]+);", line):
            assert value.startswith("`https://") or f"/^https?:\\/\\//.test({value} " in line, line.strip()
