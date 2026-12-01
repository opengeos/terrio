# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Tests for native thread budget controls: set_max_threads, max_threads, thread_limit, CLI."""

from __future__ import annotations

import subprocess
import sys
import threading

import numpy as np
import pytest

import terrio
from terrio import _terrio


def _write_tiled_tiff(path, cols: int = 256, rows: int = 256, bands: int = 3) -> np.ndarray:
    """Writes a multi-tile compressed GeoTIFF and returns its reference pixel array."""
    data = (np.arange(bands * rows * cols, dtype=np.uint16) % 65521).reshape(bands, rows, cols)
    transform = (500000.0, 10.0, 0.0, 4100000.0, 0.0, -10.0)
    terrio.Raster.from_array(data, transform, crs="EPSG:32610").write(
        str(path), compress="DEFLATE", tile_size=64
    )
    return data


def test_set_max_threads_lifecycle_in_fresh_process(tmp_path):
    tif = tmp_path / "tiles.tif"
    expected = _write_tiled_tiff(tif)
    script = f"""
import numpy as np
import terrio

assert terrio.max_threads() is None
invalid_values = (
    0, -1, -100, True, False, "2", 1.5, None,
    1 << 100, -(1 << 100), np.int64(0), np.int64(-1),
)
for bad in invalid_values:
    try:
        terrio.set_max_threads(bad)
    except terrio.InvalidArgumentError:
        pass
    else:
        raise AssertionError(f"expected InvalidArgumentError for {{bad!r}}")

terrio.set_max_threads(np.int64(2))
assert terrio.max_threads() == 2

try:
    terrio.set_max_threads(1)
except terrio.InvalidArgumentError:
    pass
else:
    raise AssertionError("second set_max_threads call should fail")

r = terrio.open_raster({str(tif)!r})
arr = r.read()
assert arr.shape == {expected.shape!r}
assert int(arr.sum(dtype="int64")) == {int(expected.sum(dtype="int64"))}
"""
    res = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True)
    assert res.returncode == 0, res.stderr


def test_set_max_threads_rejected_after_pool_starts(tmp_path):
    tif = tmp_path / "tiles.tif"
    _write_tiled_tiff(tif)
    script = f"""
import terrio

assert terrio.max_threads() is None
_ = terrio.open_raster({str(tif)!r}).read()
try:
    terrio.set_max_threads(2)
except terrio.InvalidArgumentError:
    pass
else:
    raise AssertionError("set_max_threads after pool start should fail")
assert terrio.max_threads() is None
"""
    res = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True)
    assert res.returncode == 0, res.stderr


def test_thread_limit_nesting_and_exception_safety():
    assert _terrio._scoped_thread_limit() is None
    with terrio.thread_limit(4):
        assert _terrio._scoped_thread_limit() == 4
        with terrio.thread_limit(2):
            assert _terrio._scoped_thread_limit() == 2
            with terrio.thread_limit(8):
                assert _terrio._scoped_thread_limit() == 2
            assert _terrio._scoped_thread_limit() == 2
        assert _terrio._scoped_thread_limit() == 4
        with pytest.raises(RuntimeError, match="boom"):
            with terrio.thread_limit(1):
                assert _terrio._scoped_thread_limit() == 1
                raise RuntimeError("boom")
        assert _terrio._scoped_thread_limit() == 4
    assert _terrio._scoped_thread_limit() is None


@pytest.mark.parametrize(
    "bad",
    [0, -1, -100, True, False, "2", 1.5, None, 1 << 100, -(1 << 100), np.int64(0), np.int64(-1)],
)
def test_thread_limit_rejects_invalid_values(bad):
    with pytest.raises(terrio.InvalidArgumentError):
        with terrio.thread_limit(bad):
            pass
    assert _terrio._scoped_thread_limit() is None


def test_thread_limit_accepts_index_integers():
    class CustomIndex:
        def __index__(self) -> int:
            return 2

    with terrio.thread_limit(np.int64(2)):
        assert _terrio._scoped_thread_limit() == 2
        with terrio.thread_limit(CustomIndex()):
            assert _terrio._scoped_thread_limit() == 2
    assert _terrio._scoped_thread_limit() is None


def test_cli_main_threads_does_not_mutate_process_max_threads(tmp_path):
    tif = tmp_path / "src.tif"
    out = tmp_path / "out.tif"
    _write_tiled_tiff(tif, cols=64, rows=64, bands=1)
    script = f"""
import terrio
from terrio import _terrio

assert terrio.max_threads() is None
# In-process cli_main with --threads must not set max_threads or block set_max_threads.
rc = _terrio.cli_main(["terrio", "--threads", "2", "formats"])
assert rc == 0
assert terrio.max_threads() is None

# Even after a raster translate with --threads 1, max_threads stays unset and set_max_threads works.
rc2 = _terrio.cli_main(["terrio", "--threads", "1", "translate", {str(tif)!r}, {str(out)!r}])
assert rc2 == 0
assert terrio.max_threads() is None

terrio.set_max_threads(3)
assert terrio.max_threads() == 3
"""
    res = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True)
    assert res.returncode == 0, res.stderr

    # Parallel --threads 2 translate via cli_main also leaves max_threads() unset.
    out2 = tmp_path / "out2.tif"
    script2 = f"""
import terrio
from terrio import _terrio

assert terrio.max_threads() is None
rc = _terrio.cli_main(["terrio", "--threads", "2", "translate", {str(tif)!r}, {str(out2)!r}])
assert rc == 0
assert terrio.max_threads() is None
"""
    res2 = subprocess.run([sys.executable, "-c", script2], capture_output=True, text=True)
    assert res2.returncode == 0, res2.stderr


def test_thread_limit_isolated_to_calling_thread():
    entered = threading.Barrier(2)
    release = threading.Barrier(2)
    observed: list[int | None] = []

    def worker() -> None:
        entered.wait(timeout=10)
        observed.append(_terrio._scoped_thread_limit())
        with terrio.thread_limit(3):
            observed.append(_terrio._scoped_thread_limit())
        observed.append(_terrio._scoped_thread_limit())
        release.wait(timeout=10)

    t = threading.Thread(target=worker)
    t.start()
    with terrio.thread_limit(1):
        assert _terrio._scoped_thread_limit() == 1
        entered.wait(timeout=10)
        release.wait(timeout=10)
        assert _terrio._scoped_thread_limit() == 1
    t.join(timeout=10)
    assert not t.is_alive()
    assert observed == [None, 3, None]
    assert _terrio._scoped_thread_limit() is None


def test_thread_limit_raster_reads_and_operations(tmp_path):
    tif = tmp_path / "tiles.tif"
    expected = _write_tiled_tiff(tif)
    base_warped = terrio.warp(str(tif), t_srs="EPSG:4326", resampling="bilinear").read()

    for limit in (1, 2):
        with terrio.thread_limit(limit):
            eager = terrio.open_raster(str(tif)).read()
            assert np.array_equal(eager, expected)

            lazy = terrio.open_raster(str(tif), lazy=True)
            full = lazy.read()
            assert np.array_equal(full, expected)
            win = lazy.read(window=(32, 32, 128, 128))
            assert np.array_equal(win, expected[:, 32:160, 32:160])

            warped = terrio.warp(str(tif), t_srs="EPSG:4326", resampling="bilinear").read()
            assert np.array_equal(warped, base_warped)

            ovr_path = tmp_path / f"ovr_{limit}.tif"
            terrio.Raster.from_array(
                expected, (500000.0, 10.0, 0.0, 4100000.0, 0.0, -10.0), crs="EPSG:32610"
            ).write(str(ovr_path), compress="DEFLATE", tile_size=64)
            terrio.add_overviews(str(ovr_path), [2, 4], resampling="average")
            ovr = terrio.open_raster(str(ovr_path), lazy=True)
            assert ovr.overviews == [(128, 128), (64, 64)]


def test_cli_threads_option(tmp_path):
    tif = tmp_path / "src.tif"
    out1 = tmp_path / "out1.tif"
    out2 = tmp_path / "out2.tif"
    expected = _write_tiled_tiff(tif, cols=128, rows=128, bands=1)

    res1 = subprocess.run(
        [sys.executable, "-m", "terrio", "--threads", "2", "translate", str(tif), str(out1)],
        capture_output=True,
        text=True,
    )
    assert res1.returncode == 0, res1.stderr
    assert np.array_equal(terrio.open_raster(str(out1)).read(), expected)

    res2 = subprocess.run(
        [sys.executable, "-m", "terrio", "translate", "--threads", "1", str(tif), str(out2)],
        capture_output=True,
        text=True,
    )
    assert res2.returncode == 0, res2.stderr
    assert np.array_equal(terrio.open_raster(str(out2)).read(), expected)

    bad = subprocess.run(
        [sys.executable, "-m", "terrio", "--threads", "0", "info", str(tif)],
        capture_output=True,
        text=True,
    )
    assert bad.returncode == 2
    assert "threads" in bad.stderr.lower()
