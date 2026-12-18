"""The GeoZarr pyramid benchmark lists levels, turns the writer order and checks overviews without any writer installed."""

import json
import shutil
import subprocess
import sys
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import benchmark_geozarr_pyramids as bench


def test_level_factors_stop_before_a_level_smaller_than_the_minimum_side():
    assert bench.level_factors((16384, 16384)) == [2, 4, 8, 16, 32, 64]
    assert bench.level_factors((10980, 10980)) == [2, 4, 8, 16, 32]
    assert bench.level_factors((200, 100)) == []


def test_turned_gives_each_writer_the_first_place_in_turn():
    names = ["a", "b", "c"]
    assert [bench.turned(names, i)[0] for i in range(4)] == ["a", "b", "c", "a"]
    assert sorted(bench.turned(names, 1)) == names
    assert bench.turned([], 3) == []


def test_run_stops_with_a_message_when_no_writer_can_run(tmp_path):
    import argparse

    import pytest

    store = tmp_path / "dem_8_float32.zarr"
    _array(store, "data", [8, 8], [{"name": "bytes"}], [8, 8])
    args = argparse.Namespace(dir=str(tmp_path), json=None, case=["dem"], size=8, dtype="float32", writers=["terrio"], terrio=str(tmp_path / "missing"),
                              python=sys.executable, gdal_bin=None, resampling="average", threads=1, rounds=1, wait_idle=[], no_check=False)
    with pytest.raises(SystemExit, match="no writer can run"):
        bench.run_benchmark(args)


def test_a_check_of_an_input_too_large_to_hold_is_refused_before_any_timing(tmp_path, monkeypatch):
    import argparse

    import pytest

    store = tmp_path / "dem_8_float32.zarr"
    _array(store, "data", [8, 8], [{"name": "bytes"}], [8, 8])
    args = argparse.Namespace(dir=str(tmp_path), json=None, case=["dem"], size=8, dtype="float32", writers=["terrio"], terrio=str(tmp_path / "missing"),
                              python=sys.executable, gdal_bin=None, resampling="average", threads=1, rounds=1, wait_idle=[], no_check=False)
    monkeypatch.setattr(bench, "MAX_CHECK_BYTES", 100)  # the 8x8 UInt16 fixture is 128 bytes
    with pytest.raises(SystemExit, match="add --no-check"):
        bench.run_benchmark(args)
    args.no_check = True
    with pytest.raises(SystemExit, match="no writer can run"):  # with --no-check it goes on
        bench.run_benchmark(args)


def test_a_missing_gdal_skips_its_writer_instead_of_stopping(tmp_path, monkeypatch):
    import argparse

    store = tmp_path / "dem_8_float32.zarr"
    _array(store, "data", [8, 8], [{"name": "bytes"}], [8, 8])
    args = argparse.Namespace(dir=str(tmp_path), case=["dem"], size=8, dtype="float32", gdal_bin=str(tmp_path), resampling="average", threads=1, python=sys.executable)
    monkeypatch.setenv("PATH", str(tmp_path))
    reason = bench.writer_phases("gdal", bench.Case(store, args), tmp_path / "out.zarr", args)
    assert isinstance(reason, str) and "gdal_translate not found" in reason


def _array(root: Path, rel: str, shape: list[int], codecs: list[dict], chunk: list[int], attrs: dict | None = None) -> None:
    d = root / rel
    d.mkdir(parents=True, exist_ok=True)
    meta = {"zarr_format": 3, "node_type": "array", "shape": shape, "data_type": "uint16", "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": chunk}},
            "fill_value": 0, "codecs": codecs, "attributes": attrs or {}, "dimension_names": ["y", "x"]}
    (d / "zarr.json").write_text(json.dumps(meta))


def test_read_nodes_finds_levels_in_any_layout_and_the_shard_and_codec(tmp_path):
    blosc = {"name": "blosc", "configuration": {"cname": "zstd", "clevel": 3, "shuffle": "shuffle"}}
    (tmp_path / "zarr.json").write_text(json.dumps({"zarr_format": 3, "node_type": "group", "attributes": {"multiscales": {}}}))
    _array(tmp_path, "0/data", [1024, 1024], [{"name": "bytes"}, blosc], [512, 512])
    shard = {"name": "sharding_indexed", "configuration": {"chunk_shape": [256, 256], "codecs": [{"name": "bytes"}, blosc]}}
    _array(tmp_path, "1/data", [512, 512], [shard], [512, 512])
    _array(tmp_path, "ovr_2x/other", [1024, 1024], [], [512, 512])
    _array(tmp_path, "0/x", [1024], [], [1024])
    arrays, groups = bench.read_nodes(tmp_path)
    levels = bench.pyramid_levels(arrays, 2)
    assert [lv["path"] for lv in levels if lv["path"] != "ovr_2x/other"] == ["0/data", "1/data"]
    assert [lv["path"] for lv in levels][-1] == "1/data"
    assert levels[0]["codec"] == "blosc(zstd,3,shuffle)" and levels[0]["shard"] is None
    assert levels[-1]["shard"] == [512, 512] and levels[-1]["chunk"] == [256, 256]
    assert bench.attribute_summary(arrays, groups) == "multiscales"


def test_reference_level_averages_the_valid_pixels_under_each_pixel_and_rounds_integers():
    prev = np.array([[1, 2, 5], [4, 0, 7], [9, 9, 9]], np.uint16)
    # 3 to 2: each output pixel covers 1.5 input pixels a side, by area. The first window holds
    # (4*1 + 2*2 + 2*4) / 8 = 2 over the pixels that are not nodata, the second (4*5 + 2*2 + 2*7) / 8 = 4.75.
    assert bench.reference_level(prev, (2, 2), "average", 0).tolist() == [[2, 5], [8, 8]]
    assert bench.reference_level(prev, (2, 2), "nearest", 0).tolist() == [[1, 5], [9, 9]]
    floats = np.array([[1.0, np.nan], [2.0, 3.0]], np.float32)
    assert bench.reference_level(floats, (1, 1), "average", None).tolist() == [[2.0]]


def test_reference_level_uses_aligned_pairs_when_the_overview_is_half_rounded_down():
    prev = np.arange(25, dtype=np.float32).reshape(5, 5)
    out = bench.reference_level(prev, (2, 2), "average", None)
    assert out.tolist() == [[3.0, 5.0], [13.0, 15.0]]  # the odd last row and column are dropped
    start, w = bench.axis_weights(5, 3)  # rounded up: area weights over 5/3 pixels, each row summing to 1
    assert start.tolist() == [0, 1, 3] and np.allclose(w.sum(axis=1), 1)


def test_compare_reports_the_fraction_equal_and_within_the_tolerance():
    a, b = np.array([[1, 2], [3, 5]], np.uint16), np.array([[1, 3], [3, 3]], np.uint16)
    r = bench.compare(a, b, 1.0)
    assert (r["equal"], r["within"], r["max_abs"]) == (0.5, 0.75, 2.0)
    assert bench.compare(a, b[:1], 1.0)["shape_ok"] is False


def test_summarize_takes_medians_of_the_runs_that_ended_and_counts_the_failed():
    def row(w, wall, rc=0):
        return {"kind": "run", "case": "dem", "writer": w, "wall_s": wall, "cpu_s": wall, "peak_mib": 10 * wall, "size_mib": 5, "objects": 7, "rc": rc, "phase_s": [wall]}

    rows = [row("terrio", 3), row("terrio", 1), row("terrio", 2), row("terrio", 99, 137), row("peer", 5, 1)]
    out = {d["writer"]: d for d in bench.summarize(rows)}
    assert out["terrio"]["wall_s"] == 2 and out["terrio"]["n"] == 3 and out["terrio"]["failed"] == 1
    assert out["peer"]["n"] == 0 and out["peer"]["failed"] == 1


def test_compare_in_strips_gives_the_numbers_of_a_whole_comparison():
    rng = np.random.default_rng(3)
    for dtype, tol in ((np.float32, 1e-5), (np.uint16, 1.0)):
        want = (rng.random((2, 11, 7)) * 1000).astype(dtype)
        got = want.copy()
        got[0, 2:5, 1:4] += 1  # inside the integer tolerance, outside the float one
        got[1, 9, 6] = 0
        if dtype == np.float32:
            want[0, 0, 0] = got[0, 0, 0] = np.nan  # equal NaNs count as the same value
            got[1, 3, 3] = np.nan
        g, w = got.astype(np.float64), want.astype(np.float64)
        same = (g == w) | (np.isnan(g) & np.isnan(w))
        diff = np.abs(g - w)
        scale = np.maximum(np.abs(w), 1.0) if dtype == np.float32 else 1.0
        expect = {"equal": same.mean(), "within": (same | (diff <= tol * scale)).mean(), "max_abs": np.nanmax(diff)}
        for strip in (1, 3, 4, 11, 256):  # 3 and 4 do not divide the 11 rows
            r = bench.compare(got, want, tol, strip=strip)
            assert r["shape_ok"] and all(np.isclose(r[k], v) for k, v in expect.items()), (dtype, strip, r, expect)


def _run_row(writer, wall, size, threads=4):
    return {"kind": "run", "case": "dem", "writer": writer, "size": size, "dtype": "float32", "threads": threads, "resampling": "average",
            "wall_s": wall, "cpu_s": wall, "peak_mib": 1, "size_mib": 1, "objects": 1, "rc": 0, "phase_s": [wall]}


def test_runs_of_different_sizes_or_threads_in_one_file_are_not_merged():
    import io

    rows = [_run_row("terrio", 1, 2048), _run_row("terrio", 9, 16384), _run_row("terrio", 5, 16384, threads=1)]
    rows.append({k: v for k, v in _run_row("terrio", 3, 0).items() if k not in bench.SETUP})  # a row of an older file
    out = bench.summarize(rows)
    assert sorted(d["wall_s"] for d in out) == [1, 3, 5, 9]
    buf = io.StringIO()
    bench.print_report(rows, buf)
    assert buf.getvalue().count("| terrio |") == 4 and "size 16384" in buf.getvalue()


def test_a_program_that_cannot_start_is_a_failed_run_and_leaves_no_log(tmp_path, monkeypatch):
    monkeypatch.setattr(bench.tempfile, "tempdir", str(tmp_path))
    r = bench.run_tree(["/no/such/program"], {}, None, None)
    assert r["rc"] == 127 and "/no/such/program" in r["stderr"]
    assert list(tmp_path.iterdir()) == []


def test_an_interpreter_that_does_not_exist_makes_the_probe_false_not_a_crash():
    assert bench.probe(["/no/such/python"], "numpy") is False


def test_nearest_references_of_a_size_rounded_up_keep_the_edge_pixels():
    prev = np.arange(25, dtype=np.uint16).reshape(5, 5)
    top_left = bench.reference_level(prev, (3, 3), "nearest", None)
    bottom_right = bench.reference_level(prev, (3, 3), "nearest_br", None)
    assert top_left.tolist() == [[0, 2, 3], [10, 12, 13], [15, 17, 18]]  # rows and columns 0, 2, 3: floor(0.5 + i * 5 / 3)
    assert bottom_right.tolist() == [[6, 8, 9], [16, 18, 19], [21, 23, 24]]  # rows and columns 1, 3, 4
    evens = np.arange(16, dtype=np.uint16).reshape(4, 4)
    assert bench.reference_level(evens, (2, 2), "nearest_br", None).tolist() == [[5, 7], [13, 15]]
    cube = np.stack([prev, prev + 100])
    assert bench.reference_level(cube, (3, 3), "nearest_br", None).shape == (2, 3, 3)


def test_the_rows_of_sentinel_2_say_uint16_whatever_the_dem_type_asked(tmp_path):
    import argparse

    store = tmp_path / "s2_8_uint16.zarr"
    _array(store, "data", [4, 8, 8], [{"name": "bytes"}], [1, 8, 8])
    args = argparse.Namespace(size=8, dtype="float32", threads=2, resampling="average")
    row = bench.setup_fields(bench.Case(store, args), args)
    assert row["dtype"] == "uint16" and row["size"] == 8


def test_each_case_has_a_default_size_it_can_be_built_at():
    assert bench.case_size("dem", None) == 16384 and bench.case_size("s2", None) == 10980
    assert bench.case_size("dem", 2048) == 2048 and bench.case_size("s2", 2048) == 2048
    assert bench.case_size("s2", 16384) == 10980  # a Sentinel-2 band holds no more


def test_a_missing_sentinel_2_band_stops_the_fixture_and_names_it(tmp_path, monkeypatch):
    import pytest

    monkeypatch.setattr(bench, "fetch", lambda url, dest: "B03" not in url)
    with pytest.raises(SystemExit, match="B03.tif"):
        bench.fetch_s2_bands(tmp_path)
    monkeypatch.setattr(bench, "fetch", lambda url, dest: True)
    assert [p.name for p in bench.fetch_s2_bands(tmp_path)] == [f"s2_{b}.tif" for b in bench.S2_BANDS]


def test_a_reader_that_cannot_start_is_a_failed_read():
    got = bench._translate(["/no/such/terrio", "translate"], Path("/no/such/out"), (2, 2), np.dtype("uint16"), {})
    assert isinstance(got, str) and got.startswith("failed:")


def test_geometry_problems_name_a_missing_extra_or_wrongly_sized_level():
    chain = [[2050, 2050], [1025, 1025], [513, 513], [257, 257]]
    assert bench.geometry_problems(chain, 4) == []
    assert bench.geometry_problems([[2050, 2050], [1025, 1025], [512, 512], [256, 256]], 4) == []  # rounded down, as topozarr does
    assert bench.geometry_problems(chain[:3], 4) == ["3 levels, 4 asked for"]
    assert bench.geometry_problems(chain + [[128, 128]], 4)[0].startswith("5 levels")
    assert bench.geometry_problems([[2048, 2048], [1024, 1024], [1024, 1024]], 3) == ["level 2 is 1024x1024, not half of 1024x1024"]
    assert bench.geometry_problems([[2050, 2050]], 1) == []


def _user_scope_works() -> bool:
    """Whether `systemd-run --user --scope` starts here (a CI runner may have no user manager)."""
    try:
        return subprocess.run(["systemd-run", "--user", "--scope", "-q", "true"], capture_output=True, timeout=30).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


def test_a_kill_is_a_memory_cap_only_when_the_journal_says_so():
    if not _user_scope_works() or shutil.which("journalctl") is None:
        return
    capped = bench.run_tree([sys.executable, "-c", "x = bytearray(400 * 2**20)"], {}, None, "100M")
    assert capped["rc"] in (-9, 137) and capped["oom_killed"]
    killed = bench.run_tree([sys.executable, "-c", "import os, signal; os.kill(os.getpid(), signal.SIGKILL)"], {}, None, "100M")
    assert killed["rc"] in (-9, 137) and not killed["oom_killed"]  # killed, but not by the cap


def test_a_phase_is_timed_to_the_end_of_its_process_not_to_the_next_sample():
    r = bench.run_tree(["true"], {}, None, None)
    assert r["rc"] == 0 and r["wall_s"] < 0.09  # the sampler waits 0.1 s between reads


def test_oom_kill_is_found_in_the_journal_wording_of_each_systemd():
    v257 = "run-p1-i2.scope: A process of this unit has been killed by the OOM killer.\nrun-p1-i2.scope: Failed with result 'oom-kill'.\n"
    v262 = "run-p1-i2.scope: The kernel OOM killer killed some processes in this unit.\nrun-p1-i2.scope: Failed with result 'oom-kill'.\n"
    assert bench.oom_in_journal(v257) and bench.oom_in_journal(v262)
    assert bench.oom_in_journal("run-p1-i2.scope: The kernel OOM killer killed some processes in this unit.\n")
    assert bench.oom_in_journal("run-p1-i2.scope: Failed with result 'oom-kill'.\n")
    assert not bench.oom_in_journal("run-p1-i2.scope: Consumed 117ms CPU time.\n") and not bench.oom_in_journal("")


def test_the_versions_row_is_printed_and_old_files_without_it_still_render(tmp_path, capsys):
    import types

    args = types.SimpleNamespace(terrio="/no/such/terrio", gdal_bin=None, python=sys.executable, threads=1)
    env = bench.environment(args)
    assert env["kind"] == "env" and env["terrio"] == "not installed"
    assert set(bench.PEERS) <= set(env)
    results = tmp_path / "r.jsonl"
    bench.record_environment(results, env)
    bench.record_environment(results, env)  # the same versions are not written twice
    assert [json.loads(x) for x in results.read_text().splitlines()] == [env]
    run = {"kind": "run", "case": "dem", "writer": "terrio", "round": 0, "size": 64, "dtype": "float32", "threads": 1, "resampling": "average", "wall_s": 1.0,
           "phase_s": [1.0], "cpu_s": 1.0, "peak_mib": 1.0, "size_mib": 1.0, "objects": 1, "rc": 0}
    bench.print_report([env, run])
    text = capsys.readouterr().out
    assert text.startswith("versions: terrio not installed") and "zarr " in text and "| terrio | 1 |" in text
    bench.print_report([run])
    assert "versions:" not in capsys.readouterr().out


def test_a_dollar_in_an_argument_reaches_the_program_unchanged_under_a_cap():
    if not _user_scope_works():
        return
    r = bench.run_tree([sys.executable, "-c", "import sys; sys.exit(0 if sys.argv[1] == '$HOME/$$' else 3)", "$HOME/$$"], {}, None, "100M")
    assert r["rc"] == 0


def test_every_module_a_worker_imports_is_probed(monkeypatch):
    import types

    asked = []
    monkeypatch.setattr(bench, "probe", lambda py, m: asked.append(m) or m != "xproj")
    args = types.SimpleNamespace(python=sys.executable, threads=1, gdal_bin=None, terrio="terrio", chunk=512, resampling="average", size=None)
    case = types.SimpleNamespace(path=Path("/x"), shape=(1, 1), dtype="float32", dims=("y", "x"), resampling="average", factors=[2], nodata=None, itemsize=4, name="dem")
    how = bench.writer_phases("topozarr", case, Path("/o"), args)
    assert isinstance(how, str) and "xproj" in how and {"rioxarray", "xproj", "topozarr"} <= set(asked)


def test_a_store_no_reader_can_read_is_a_failed_check_row_not_the_end_of_the_run(tmp_path, monkeypatch):
    import types

    out = tmp_path / "out.zarr"
    _array(out, "data", (4, 4), [{"name": "bytes"}], (4, 4))
    monkeypatch.setattr(bench, "_check_levels", lambda *a, **k: (_ for _ in ()).throw(RuntimeError("neither zarr-python nor GDAL reads data")))
    args = types.SimpleNamespace(dir=str(tmp_path), threads=1, resampling="average", size=None)
    case = types.SimpleNamespace(name="dem", shape=(4, 4), dtype="float32", resampling="average", factors=[], nodata=None)
    row = bench.check_store("terrio", case, out, args)
    assert row["kind"] == "check" and row["base"].startswith("check failed: neither zarr-python nor GDAL")
    assert not list(tmp_path.glob("readback_*"))


def test_nearest_convention_is_the_first_levels_and_a_level_that_follows_the_other_is_reported():
    prev = np.arange(64, dtype=np.float32).reshape(8, 8)
    tl = bench.reference_level(prev, (4, 4), "nearest", None)
    br = bench.reference_level(prev, (4, 4), "nearest_br", None)
    assert bench.pick_convention(prev, tl, None)[0] == "nearest" and bench.pick_convention(prev, br, None)[0] == "nearest_br"
    convention = bench.pick_convention(prev, tl, None)[0]
    later = bench.compare(br, bench.reference_level(prev, (4, 4), convention, None), 0.0)  # a later level on the other convention
    assert later["equal"] < 1.0
