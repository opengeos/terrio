# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

import subprocess
import sys
from pathlib import Path

import pytest

import terrio

pytestmark = pytest.mark.skipif(
    sys.platform == "emscripten", reason="native Terrio thread controls"
)


def test_startup_setter_runs_before_pool_startup():
    subprocess.run(
        [
            sys.executable,
            "-c",
            """
import terrio
from terrio.errors import InvalidArgumentError

terrio.set_max_threads(2)
try:
    terrio.set_max_threads(1)
except InvalidArgumentError:
    pass
else:
    raise AssertionError("the second startup setting was accepted")
""",
        ],
        check=True,
        timeout=30,
    )


def test_scoped_callbacks_return_values_and_restore_after_exceptions():
    path = Path(__file__).resolve().parents[2] / "crates/terrio/tests/data/float_reads/byte.tif"
    expected = terrio.open_raster(str(path)).read()
    actual = terrio.with_serial_execution(
        lambda: terrio.with_thread_limit(4, lambda: terrio.open_raster(str(path)).read())
    )
    assert (actual == expected).all()

    budget = terrio.ThreadBudget(1)

    def fail():
        raise RuntimeError("callback failed")

    with pytest.raises(RuntimeError, match="callback failed"):
        budget.run(fail)
    assert budget.run(lambda: budget.run(lambda: 17)) == 17


def test_waiting_for_a_shared_budget_releases_the_gil():
    subprocess.run(
        [
            sys.executable,
            "-c",
            """
from concurrent.futures import ThreadPoolExecutor
from threading import Event
import terrio

budget = terrio.ThreadBudget(1)
entered, attempted, release, second = Event(), Event(), Event(), Event()

def hold():
    entered.set()
    assert release.wait(5)

def queued():
    attempted.set()
    budget.run(second.set)

with ThreadPoolExecutor(2) as pool:
    first = pool.submit(budget.run, hold)
    assert entered.wait(5)
    waiting = pool.submit(queued)
    assert attempted.wait(5)
    assert not second.wait(0.05)
    release.set()
    first.result(5)
    waiting.result(5)
    assert second.is_set()
""",
        ],
        check=True,
        timeout=20,
    )
