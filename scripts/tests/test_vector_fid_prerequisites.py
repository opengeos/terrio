# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Keep CLI comparisons when ordered FID checks lack optional dependencies."""

import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

pytest.importorskip("osgeo")
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import compare_with_gdal as comparison  # noqa: E402
import conformance  # noqa: E402


@pytest.mark.parametrize("missing", ["terrio", "pyarrow", None])
def test_summary_fid_prerequisites_preserve_cli_and_pixel_checks(
    monkeypatch, tmp_path, capsys, missing
):
    """Run summary dispatch with optional FIDs and retain the existing comparisons.

    Args:
        monkeypatch: Scoped runner and dependency replacements.
        tmp_path: Directory containing named input fixtures.
        capsys: Captured comparison-script output.
        missing: Optional dependency to make unavailable, or None.
    """
    monkeypatch.setattr(
        comparison.importlib.util,
        "find_spec",
        lambda name: None if name == missing else object(),
    )
    calls = []
    monkeypatch.setattr(
        comparison,
        "terrio_info",
        lambda path, stats=False: {
            "type": "raster" if path.endswith(".tif") else "vector"
        },
    )
    monkeypatch.setattr(
        comparison, "compare_vector", lambda *args: calls.append("vector") or []
    )
    monkeypatch.setattr(
        comparison, "compare_raster", lambda *args: calls.append("raster") or []
    )
    monkeypatch.setattr(
        comparison, "compare_pixels", lambda *args: calls.append("pixels") or []
    )
    monkeypatch.setattr(
        comparison,
        "compare_vector_fids",
        lambda *args: calls.append("fids") or ["FID 1 vs 2"],
    )
    monkeypatch.setattr(
        sys,
        "argv",
        ["compare", "--pixels", "--fids", str(tmp_path), "points.csv", "image.tif"],
    )
    with pytest.raises(SystemExit) as exited:
        comparison.main()
    output = capsys.readouterr().out
    assert all(check in calls for check in ("vector", "raster", "pixels"))
    assert ("fids" in calls) == (missing is None)
    assert exited.value.code == (1 if missing is None else 0)
    assert "OK    image.tif" in output
    assert (f"SKIP  ordered FIDs: needs {missing}" in output) == (missing is not None)


@pytest.mark.parametrize("missing", ["terrio", "pyarrow", None])
def test_roundtrip_fid_prerequisites_preserve_conversion_checks(
    monkeypatch, tmp_path, capsys, missing
):
    """Check conversion dispatch still compares outputs when FIDs are unavailable.

    Args:
        monkeypatch: Scoped runner and dependency replacements.
        tmp_path: Directory containing the source fixture.
        capsys: Captured comparison-script output.
        missing: Optional dependency to make unavailable, or None.
    """
    monkeypatch.setattr(
        comparison.importlib.util,
        "find_spec",
        lambda name: None if name == missing else object(),
    )
    conversions = []
    checked = []
    fids = []
    monkeypatch.setattr(
        comparison.subprocess,
        "run",
        lambda command, **kwargs: conversions.append(command)
        or SimpleNamespace(returncode=0),
    )
    monkeypatch.setattr(
        comparison,
        "compare_roundtrip",
        lambda *args, **kwargs: checked.append(args) or [],
    )
    monkeypatch.setattr(
        comparison, "compare_vector_fids", lambda path: fids.append(path) or []
    )
    monkeypatch.setattr(
        sys,
        "argv",
        ["compare", "--roundtrip", "--fids", str(tmp_path), "points.csv", "fgb"],
    )
    with pytest.raises(SystemExit) as exited:
        comparison.main()
    output = capsys.readouterr().out
    assert exited.value.code == 0
    assert len(conversions) == len(checked) == 1
    assert len(fids) == (2 if missing is None else 0)
    assert "OK    points.csv -> fgb" in output
    assert (f"SKIP  ordered FIDs: needs {missing}" in output) == (missing is not None)


@pytest.mark.parametrize("missing", ["terrio", "pyarrow", None])
def test_supplemental_fids_skip_only_when_dependencies_are_missing(
    monkeypatch, tmp_path, missing
):
    """Check supplemental FIDs run for available fixtures or report missing tools.

    Args:
        monkeypatch: Scoped dependency and comparison replacements.
        tmp_path: Directory containing one available supplemental fixture.
        missing: Optional dependency to make unavailable, or None.
    """
    monkeypatch.setattr(
        conformance, "missing_modules", lambda *names: [missing] if missing else []
    )
    path = tmp_path / "cad/3dface.dxf"
    path.parent.mkdir()
    path.touch()
    checked = []
    monkeypatch.setattr(
        comparison, "compare_vector_fids", lambda path: checked.append(path) or []
    )
    cases = list(conformance.vector_file_fid_cases(tmp_path))
    if missing:
        assert not checked
        assert len(cases) == 1
        assert cases[0].status == conformance.NOT_COMPARED
        assert missing in cases[0].detail
    else:
        assert checked == [str(path)]
        assert (
            next(case for case in cases if case.group == "DXF").status
            == conformance.IDENTICAL
        )
    assert all(case.status != conformance.DIFFERS for case in cases)


@pytest.mark.parametrize("suite_name", ["suite_summaries", "suite_vector_roundtrip"])
@pytest.mark.parametrize("runner_failed", [False, True])
def test_conformance_keeps_cli_success_and_marks_fids_not_compared(
    monkeypatch, tmp_path, suite_name, runner_failed
):
    """Check the report distinguishes unavailable FIDs from passing CLI comparisons.

    Args:
        monkeypatch: Scoped comparison-runner replacements.
        tmp_path: Directory containing the round-trip source fixture.
        suite_name: Conformance suite whose script output is being parsed.
        runner_failed: Whether CLI comparisons fail before producing any result.
    """
    (tmp_path / "points.csv").touch()
    monkeypatch.setattr(conformance, "VECTOR_ROUNDTRIPS", [("points.csv", ["fgb"])])
    monkeypatch.setattr(conformance, "vector_file_fid_cases", lambda data: [])
    result = (
        "points.csv -> fgb" if suite_name == "suite_vector_roundtrip" else "points.csv"
    )
    output = "SKIP  ordered FIDs: needs pyarrow\n"
    if not runner_failed:
        output += f"OK    {result}\n"
    monkeypatch.setattr(
        conformance,
        "run",
        lambda *args, **kwargs: (
            int(runner_failed),
            output,
            "comparison runner failed" if runner_failed else "",
        ),
    )
    context = SimpleNamespace(data=str(tmp_path), terrio="terrio", names={})
    suite = getattr(conformance, suite_name)(context)
    if runner_failed:
        assert "comparison runner failed" in suite.error
        assert [case.status for case in suite.cases] == [conformance.NOT_COMPARED]
    else:
        assert not suite.error
        assert sorted(case.status for case in suite.cases) == sorted(
            [conformance.IDENTICAL, conformance.NOT_COMPARED]
        )
