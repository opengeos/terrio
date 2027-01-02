"""Grid confinement, in-memory grids and refusal diagnostics at the Python boundary."""

import struct
import subprocess
import sys
import warnings

import pytest

import terrio


@pytest.fixture(autouse=True)
def grid_settings():
    """Restore process-wide grid settings after each test.

    Yields:
        None: Grid policy with networking disabled.
    """
    terrio.set_network_enabled(False)
    terrio.set_grid_search_paths(None)
    try:
        yield
    finally:
        terrio.set_grid_search_paths(None)
        terrio.set_network_enabled(None)


def tiny_grid():
    """Return a GTX geoid with a 22.5 metre offset at the test point."""
    return struct.pack(">4d2i4f", 0.0, 0.0, 1.0, 1.0, 2, 2, 10.0, 20.0, 30.0, 40.0)


def height(name, **kwargs):
    """Transform through the named geoid and return its ellipsoidal height."""
    source = f"+proj=longlat +datum=WGS84 +geoidgrids={name} +vunits=m"
    return terrio.transform_points([0.25], [0.5], source, "EPSG:4979", [100.0], **kwargs)[2][0]


@pytest.mark.parametrize("explicit", [False, True])
def test_confinement_preserves_effective_directories(tmp_path, monkeypatch, explicit):
    """Keep host or explicit directories while refusing path-named grids."""
    grid = tmp_path / "tiny.gtx"
    grid.write_bytes(tiny_grid())
    monkeypatch.setenv("TERRIO_GRID_DIR", str(tmp_path))
    if explicit:
        terrio.set_grid_search_paths([tmp_path])
    else:
        assert height(str(grid)) == pytest.approx(122.5)
    terrio.confine_grid_search_paths()
    terrio.confine_grid_search_paths()
    assert height("tiny.gtx") == pytest.approx(122.5)
    with pytest.warns(UserWarning, match="named by a path is not read"):
        with pytest.raises(terrio.CRSError):
            height(str(grid))
    terrio.set_grid_search_paths(None)
    assert height(str(grid)) == pytest.approx(122.5)


def test_registered_grid_survives_confinement():
    """Supply a registered grid even with an empty filesystem search list."""
    terrio.set_grid_search_paths([])
    terrio.register_grid("python_policy_registered.gtx", tiny_grid())
    terrio.confine_grid_search_paths()
    assert height("python_policy_registered.gtx") == pytest.approx(122.5)


@pytest.mark.parametrize("name", ["absolute", "./tiny.gtx", "sub/../tiny.gtx"])
def test_refusal_warns_without_leaking_to_later_calls(tmp_path, name):
    """Emit failed-transform diagnostics once and leave unrelated calls warning-free."""
    grid = tmp_path / "tiny.gtx"
    grid.write_bytes(tiny_grid())
    terrio.set_grid_search_paths([tmp_path])
    name = str(grid) if name == "absolute" else name
    for _ in range(2):
        with pytest.warns(UserWarning) as caught:
            with pytest.raises(terrio.CRSError):
                height(name)
        assert len(caught) == 1
        assert "is not read" in str(caught[0].message)
    with warnings.catch_warnings(record=True) as later:
        warnings.simplefilter("always")
        assert height("tiny.gtx") == pytest.approx(122.5)
    assert not later


def test_size_refusal_is_warned(tmp_path):
    """Report the size refusal of a sparse grid before trying to decode it."""
    grid = tmp_path / "huge.gtx"
    grid.write_bytes(tiny_grid())
    with grid.open("r+b") as stream:
        stream.truncate((2 << 30) + 1)
    terrio.set_grid_search_paths([tmp_path])
    for _ in range(2):
        with pytest.warns(UserWarning, match="larger than"):
            with pytest.raises(terrio.CRSError):
                height("huge.gtx")


def test_refusal_warns_when_failed_points_are_returned(tmp_path):
    """Emit the diagnostic when non-strict batches return infinite coordinates."""
    terrio.set_grid_search_paths([])
    with pytest.warns(UserWarning, match="named by a path is not read"):
        assert height(str(tmp_path / "missing.gtx"), errcheck=False) == float("inf")


def test_grid_refusal_escapes_terminal_controls():
    """Keep terminal controls in untrusted grid names out of emitted warnings."""
    terrio.set_grid_search_paths([])
    # Use a short relative path rather than tmp_path so long runner temp paths (e.g. macOS)
    # do not push the escaped filename past the diagnostic's 120-char truncation cap.
    with pytest.warns(UserWarning, match="named by a path is not read") as caught:
        with pytest.raises(terrio.CRSError):
            height("./\x1b[31m.gtx")
    assert len(caught) == 1
    assert "\x1b" not in str(caught[0].message)
    assert r"\u{1b}" in str(caught[0].message)


def test_cli_reports_grid_lookup_refusal():
    """Report standalone grid diagnostics in the CLI as well as Python warnings."""
    result = subprocess.run(
        [
            sys.executable,
            "-m",
            "terrio",
            "crs",
            "+proj=longlat +datum=WGS84 +geoidgrids=sub/../tiny.gtx +vunits=m",
            "--to",
            "EPSG:4979",
            "--dim",
            "3",
            "0.25",
            "0.5",
            "100",
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode != 0
    assert "cannot transform" in result.stderr
    assert "sub/../tiny.gtx" in result.stderr
    assert "warning" in result.stderr.lower()


def test_transformer_operation_and_best_operation_grids(tmp_path, monkeypatch):
    """Inspect active operations, required grids, default search paths and cache resets."""
    env_dir = tmp_path / "env_grids"
    env_dir.mkdir()
    monkeypatch.setenv("TERRIO_GRID_DIR", str(env_dir))
    default_paths = terrio.default_grid_search_paths()
    assert isinstance(default_paths, list)
    assert all(isinstance(p, str) for p in default_paths)
    assert str(env_dir) in default_paths

    terrio.set_grid_search_paths([])

    # 1. Active fallback operation and missing best-operation grids (without OSTN15).
    tx_bng = terrio.Transformer("EPSG:27700", "EPSG:4326")
    with pytest.warns(UserWarning, match="uk_os_OSTN15_NTv2_OSGBtoETRS.tif"):
        op = tx_bng.operation_at(530000.0, 180000.0)
    assert op == {
        "name": "OSGB36 to WGS 84 (6)",
        "accuracy": 2.0,
        "grids": [],
        "ballpark": False,
    }
    assert tx_bng.best_operation_grids_at(400000.0, 300000.0) == [
        {
            "name": "uk_os_OSTN15_NTv2_OSGBtoETRS.tif",
            "url": "https://cdn.proj.org/uk_os_OSTN15_NTv2_OSGBtoETRS.tif",
            "direct_download": True,
            "open_license": True,
            "available": False,
            "optional": False,
        }
    ]

    # 2. Same-datum and exact-identity transformers return None / [], and still validate domain.
    tx_same_datum = terrio.Transformer("EPSG:4326", "EPSG:3857")
    assert tx_same_datum.operation_at(10.0, 45.0) is None
    assert tx_same_datum.best_operation_grids_at(10.0, 45.0) == []
    with pytest.raises(terrio.CRSError):
        tx_same_datum.operation_at(0.0, 95.0)

    tx_identity = terrio.Transformer("EPSG:4326", "EPSG:4326")
    assert tx_identity.is_identity
    assert tx_identity.operation_at(10.0, 45.0) is None
    assert tx_identity.best_operation_grids_at(10.0, 45.0) == []
    assert tx_identity.best_operation_grids_3d_at(10.0, 45.0, 100.0) == []

    tx_ecef_id = terrio.Transformer("EPSG:4978", "EPSG:4978")
    assert tx_ecef_id.is_identity
    assert tx_ecef_id.operation_at(6378137.0, 0.0, 0.0) is None
    with pytest.raises(terrio.CRSError):
        tx_ecef_id.operation_at(float("nan"), 0.0, 0.0)

    local_crs = 'LOCAL_CS["site grid",UNIT["metre",1]]'
    tx_local_id = terrio.Transformer(local_crs, local_crs)
    assert tx_local_id.is_identity
    assert tx_local_id.operation_at(12.0, 34.0) is None
    assert tx_local_id.best_operation_grids_at(12.0, 34.0) == []
    assert tx_local_id.best_operation_grids_3d_at(12.0, 34.0, 5.0) == []

    # 3. 3D geoid grid discovery vs 2D horizontal grid discovery.
    # Cross-datum pairs whose non-ballpark horizontal and geoid routes all require missing grids
    # (`EPSG:6319 -> EPSG:4269+5703`) refuse `allow_ballpark=False` at construction (as in Rust),
    # while same-datum geoid pairs (`EPSG:4979 -> EPSG:4326+5773`) build and still discover their
    # geoid grid before per-point `ALLOW_BALLPARK=NO` checks run.
    with pytest.raises(terrio.CRSError, match="ALLOW_BALLPARK"):
        terrio.Transformer("EPSG:6319", "EPSG:4269+5703", allow_ballpark=False)
    assert any(
        g["name"] == "us_noaa_g2018u0.tif"
        for g in terrio.Transformer("EPSG:6319", "EPSG:4269+5703").best_operation_grids_3d_at(
            -100.0, 40.0, 100.0
        )
    )
    tx_geoid_strict = terrio.Transformer("EPSG:4979", "EPSG:4326+5773", allow_ballpark=False)
    assert tx_geoid_strict.best_operation_grids_3d_at(10.0, 50.0, 100.0)[0]["name"] == (
        "us_nga_egm96_15.tif"
    )
    with pytest.raises(terrio.CRSError, match="ALLOW_BALLPARK"):
        tx_geoid_strict.operation_at(10.0, 50.0, 100.0)
    assert (
        terrio.Transformer(
            "EPSG:27700", "EPSG:4326", allow_ballpark=False, only_best=True
        ).best_operation_grids_at(400000.0, 300000.0)[0]["name"]
        == "uk_os_OSTN15_NTv2_OSGBtoETRS.tif"
    )
    tx_geoid = terrio.Transformer("EPSG:4979", "EPSG:4326+5773")
    assert tx_geoid.best_operation_grids_at(10.0, 50.0, 100.0) == []
    assert tx_geoid.best_operation_grids_3d_at(10.0, 50.0, 100.0) == [
        {
            "name": "us_nga_egm96_15.tif",
            "url": "https://cdn.proj.org/us_nga_egm96_15.tif",
            "direct_download": True,
            "open_license": True,
            "available": False,
            "optional": False,
        }
    ]

    # 4. ONLY_BEST=YES refusal on operation_at does not emit warnings or poison the transformer.
    tx_strict = terrio.Transformer("EPSG:25832", "EPSG:31467", only_best=True)
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        with pytest.raises(terrio.CRSError, match="ONLY_BEST=YES.*de_adv_BETA2007"):
            tx_strict.operation_at(565000.0, 5935000.0)
    assert not [w for w in caught if issubclass(w.category, UserWarning)], caught
    assert tx_strict.operation_at(0.0, 0.0) is not None

    # 5. Saving a grid to a search directory becomes visible after reset_grid_cache().
    cache_dir = tmp_path / "downloaded_grids"
    cache_dir.mkdir()
    terrio.set_grid_search_paths([cache_dir])
    custom_src = "+proj=longlat +datum=WGS84 +geoidgrids=cached_tiny.gtx +vunits=m"
    assert (
        terrio.Transformer(custom_src, "EPSG:4979").best_operation_grids_3d_at(0.25, 0.5, 100.0)[0][
            "available"
        ]
        is False
    )
    (cache_dir / "cached_tiny.gtx").write_bytes(tiny_grid())
    terrio.reset_grid_cache()
    grids_after = terrio.Transformer(custom_src, "EPSG:4979").best_operation_grids_3d_at(
        0.25, 0.5, 100.0
    )
    assert grids_after[0]["name"] == "cached_tiny.gtx"
    assert grids_after[0]["available"] is True
    assert height("cached_tiny.gtx") == pytest.approx(122.5)


def test_domain_error_is_raised_over_a_warning_turned_into_an_error(tmp_path):
    """Raise the domain error, naming the point, when the refused grid's warning is an error."""
    grid = tmp_path / "tiny.gtx"
    grid.write_bytes(tiny_grid())
    terrio.set_grid_search_paths([tmp_path])
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        with pytest.raises(terrio.errors.TransformDomainError, match="cannot transform"):
            height(str(grid))
