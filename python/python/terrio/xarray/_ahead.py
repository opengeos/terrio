# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""The windows of a remote `open_stac` cube fetched ahead of the reads that need them.

`_ReadAhead` holds the files being fetched. What to fetch comes from dask, which gives the order
of a computation before its first task (`_expect_reads`), or from `zonal_stats` (`_plan_reads`);
without either, `_Sequence` guesses the next blocks from those already read.
"""

from __future__ import annotations

import contextlib
import contextvars
import itertools
import os
import sys
import threading
import weakref
from collections import OrderedDict, deque
from collections.abc import Callable, Iterable, Mapping
from concurrent.futures import Future, ThreadPoolExecutor
from concurrent.futures import TimeoutError as FutureTimeout
from functools import partial
from typing import TYPE_CHECKING, Any

import numpy as np

from terrio import _terrio
from terrio._cancel import _check_cancelled

if TYPE_CHECKING:
    from terrio.xarray._stac import _AssetReader

# A block of one time step is one read, and waits for the network most of its time. When blocks are
# computed in sequence, the bytes of the next ones are fetched meanwhile: up to `_AHEAD_BLOCKS` of a
# variable, and for all of them `_AHEAD_WINDOWS` whose pixels take `_AHEAD_BYTES`.
_AHEAD_BLOCKS = 8
_AHEAD_WINDOWS = 32
_AHEAD_BYTES = 256 << 20
# `zonal_stats` knows the windows it will read (`_plan_reads`), and has more of them fetched: a
# connection to a cloud store across an ocean brings 1 to 2 MB/s, so it takes many to fill a link.
_PLANNED_WINDOWS = 128
_AHEAD_THREADS = 48  # 128 are no faster on Sentinel-2 on S3, and hold about 190 MB more
_AHEAD_SECONDS = 10.0  # without a read, after which what was fetched is let go
_SEQUENCE_BLOCKS = 4096  # how far back the order of a variable's blocks is known


# A window to fetch: its `_ahead_key`, the bytes of its pixels, and what fetches it.
_Fetch = tuple[Any, int, Callable[[], Any]]


class _ReadAhead:
    """Files opened ahead of their read, with the bytes of a window fetched."""

    def __init__(self) -> None:
        self._lock = threading.RLock()  # `plan`, `take` and `forget` call `start` with it held
        self._pool: ThreadPoolExecutor | None = None
        # By `_ahead_key`: the file, the bytes of its pixels, and the reads before it.
        self._files: OrderedDict[Any, tuple[Future[Any], int, int]] = OrderedDict()
        self._nbytes = 0
        self._reads = 0
        self._timer: threading.Timer | None = None
        # The windows known to come: those not started, in order, and all that were not read yet.
        self._to_start: OrderedDict[Any, tuple[int, Callable[[], Any]]] = OrderedDict()
        self._planned: set[Any] = set()
        self._owners: dict[Any, set[Any]] = {}
        # Running fetches dropped before they finished; they keep their budget until done.
        self._draining = 0
        self._draining_bytes = 0
        self._advancing = False

    def plan(self, windows: Iterable[_Fetch], owner: Any = None) -> None:
        """Fetches these windows after those planned before, as room comes."""
        with self._lock:
            for key, nbytes, fetch in windows:
                if nbytes <= _AHEAD_BYTES:
                    if key not in self._files:
                        self._to_start[key] = nbytes, fetch
                    self._owners.setdefault(key, set()).add(owner)
                    self._planned.add(key)
            self._advance()

    def is_planned(self, key: Any) -> bool:
        """Whether a window is one of a plan, and was not read yet."""
        return key in self._planned

    def forget(self, keys: Iterable[Any], owner: Any = None) -> None:
        """Lets go of the windows of a plan that were not read."""
        with self._lock:
            draining: list[tuple[Future[Any], int]] = []
            for key in self._planned.intersection(keys):
                owners = self._owners.get(key)
                if owners is not None:
                    owners.discard(owner)
                    if owners:
                        continue
                    del self._owners[key]
                self._planned.discard(key)
                self._to_start.pop(key, None)
                future, nbytes, _ = self._files.pop(key, (None, 0, 0))
                self._nbytes -= nbytes
                if future is not None and not future.cancel() and not future.done():
                    self._draining += 1
                    self._draining_bytes += nbytes
                    draining.append((future, nbytes))
            for future, nbytes in draining:
                future.add_done_callback(partial(self._drained, nbytes))
            self._advance()

    def _drained(self, nbytes: int, _future: Future[Any]) -> None:
        """Releases the budget held by a dropped fetch once it ends."""
        with self._lock:
            self._draining -= 1
            self._draining_bytes -= nbytes
            self._advance()

    def _advance(self) -> None:
        """Starts the next planned windows there is room for."""
        if self._advancing:
            return
        self._advancing = True
        try:
            while self._to_start:
                key, (nbytes, fetch) = next(iter(self._to_start.items()))
                if not self.start(key, nbytes, fetch, _PLANNED_WINDOWS):
                    return
                del self._to_start[key]
        finally:
            self._advancing = False

    def start(
        self, key: Any, nbytes: int, fetch: Callable[[], Any], most: int = _AHEAD_WINDOWS
    ) -> bool:
        """Runs `fetch`, which opens the file, in the background. False: no room for it."""
        if nbytes > _AHEAD_BYTES:
            return False
        with self._lock:
            if key in self._files:
                return True
            draining: list[tuple[Future[Any], int]] = []
            while self._files and (
                len(self._files) + self._draining >= most
                or self._nbytes + self._draining_bytes + nbytes > _AHEAD_BYTES
            ):
                oldest, (future, size, since) = next(iter(self._files.items()))
                if oldest in self._planned or self._reads - since <= 2 * most:
                    for pending, pending_bytes in draining:
                        pending.add_done_callback(partial(self._drained, pending_bytes))
                    return False
                # The order turned elsewhere: it gives its place.
                del self._files[oldest]
                self._nbytes -= size
                if not future.cancel() and not future.done():
                    self._draining += 1
                    self._draining_bytes += size
                    draining.append((future, size))
            for pending, pending_bytes in draining:
                pending.add_done_callback(partial(self._drained, pending_bytes))
            if (
                len(self._files) + self._draining >= most
                or self._nbytes + self._draining_bytes + nbytes > _AHEAD_BYTES
            ):
                return False
            if self._pool is None:
                self._pool = ThreadPoolExecutor(_AHEAD_THREADS, "terrio-read-ahead")
            # In a copy of this context: a `terrio.cancel_scope` in effect applies.
            try:
                future = self._pool.submit(contextvars.copy_context().run, fetch)
            except RuntimeError:  # no thread to be had, or the interpreter is ending
                return False
            self._files[key] = (future, nbytes, self._reads)
            self._nbytes += nbytes
            if self._timer is None:
                self._watch()
            return True

    def _watch(self) -> None:
        """Lets the files go when none is read for a while: the computation ended or failed."""
        timer = threading.Timer(_AHEAD_SECONDS, self._drop_idle, (self._reads,))
        timer.daemon = True
        with contextlib.suppress(RuntimeError):  # no thread to be had: the next start tries again
            timer.start()
            self._timer = timer

    def _drop_idle(self, reads: int) -> None:
        """Lets every file go if there was no read since `reads`, else looks again later."""
        with self._lock:
            self._timer = None
            if self._reads == reads and not self._planned:  # `forget` ends a plan
                draining: list[tuple[Future[Any], int]] = []
                for future, size, _ in self._files.values():
                    if not future.cancel() and not future.done():
                        self._draining += 1
                        self._draining_bytes += size
                        draining.append((future, size))
                self._files.clear()
                self._nbytes = 0
                for future, size in draining:
                    future.add_done_callback(partial(self._drained, size))
            elif self._files:
                self._watch()

    def take(self, key: Any) -> Any:
        """The file opened for a read, or None to open it: not asked for, not started, failed."""
        with self._lock:
            future, nbytes, _ = self._files.pop(key, (None, 0, 0))
            self._to_start.pop(key, None)
            self._planned.discard(key)
            self._owners.pop(key, None)
            self._nbytes -= nbytes
            self._reads += 1
            self._advance()
        if future is None or future.cancel():
            return None
        while True:
            try:
                return future.result(timeout=0.1)
            except FutureTimeout:
                _check_cancelled()
            except Exception:  # the read meets the error again, and reports it
                return None


class _Sequence:
    """The order in which the blocks of a variable were computed, to tell which come next."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._order: list[tuple[int, ...]] = []
        self._at: dict[tuple[int, ...], int] = {}  # where each block is in `_order`
        self._told: deque[list[tuple[int, ...]]] = deque(maxlen=2 * _AHEAD_BLOCKS)
        self._right: deque[bool] = deque(maxlen=8)  # whether each of the last blocks was told

    def __reduce__(self) -> tuple[Any, ...]:
        return _Sequence, ()

    def next(self, block: tuple[int, ...], grid: tuple[int, ...]) -> list[tuple[int, ...]]:
        """The blocks that should follow `block`.

        Those that followed its neighbour, one step further: the neighbour (next to it along one
        axis, on either side: dask also computes blocks last to first) computed the longest ago,
        whose followers show where the order turned to another line. On the first line, the
        blocks after it along that line. Nothing until 6 of the last 8 blocks came as told: windows
        read in no order, each over a few blocks, fetch nothing they do not use.
        """
        with self._lock:
            if block in self._at:  # computed again: another computation, in its own order
                self._order.clear()
                self._at.clear()
                self._told.clear()
            if len(self._order) >= 2 * _SEQUENCE_BLOCKS:
                self._order = self._order[-_SEQUENCE_BLOCKS:]
                self._at = {b: i for i, b in enumerate(self._order)}

            def moved(b: tuple[int, ...], axis: int, by: int) -> tuple[int, ...]:
                return (*b[:axis], b[axis] + by, *b[axis + 1 :])

            self._right.append(any(block in told for told in self._told))
            before = [
                (at, axis, by)
                for axis in range(len(block))
                for by in (1, -1)
                if (at := self._at.get(moved(block, axis, -by))) is not None
            ]
            self._at[block] = len(self._order)
            self._order.append(block)
            if not before:
                return []
            at, axis, by = min(before)
            # Several blocks are computed at once, in nearly the order they were asked for.
            after = [moved(b, axis, by) for b in self._order[at + 1 : at + 1 + 2 * _AHEAD_BLOCKS]]
            if len(before) == 1:
                after += [moved(block, axis, by * n) for n in range(1, _AHEAD_BLOCKS + 1)]
            new = [
                b for b in dict.fromkeys(after) if 0 <= b[axis] < grid[axis] and b not in self._at
            ]
            new = new[:_AHEAD_BLOCKS]
            self._told.append(new)
            return new[: 4 * max(sum(self._right) - 5, 0)]


_AHEAD = _ReadAhead()


# The readers of remote cubes in use.
_READERS: weakref.WeakSet[_AssetReader] = weakref.WeakSet()
# The windows that the computations under way read, by computation, until its first read.
_EXPECTED: dict[int, dict[Any, _Fetch]] = {}
_BEGUN: dict[int, list[Any]] = {}  # and from then on, what `_AHEAD.forget` takes
_PLANS_LOCK = threading.Lock()  # a computation that fails ends while its other tasks still run


def _renew_plans() -> None:
    """Forgets what is fetched and planned in a forked child, which has none of the threads."""
    global _AHEAD, _PLANS_LOCK
    _AHEAD = _ReadAhead()
    _PLANS_LOCK = threading.Lock()
    _EXPECTED.clear()
    _BEGUN.clear()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_renew_plans)


class _Block:
    """A block of a cube, in the task that reads it: `_blocks_in` finds it once tasks are fused."""

    __slots__ = ("at", "reader")

    def __init__(self, reader: _AssetReader, at: tuple[int, ...]) -> None:
        self.reader = reader
        self.at = at


def _read_block(block: _Block) -> np.ndarray[Any, Any]:
    """The pixels of a block of a cube."""
    return block.reader(block.at)


def _cube_array(reader: _AssetReader, name: str, chunks: tuple[tuple[int, ...], ...]) -> Any:
    """The dask array of a variable, whose tasks each hold their `_Block`."""
    from dask.array.core import Array
    from dask.blockwise import BlockwiseDepDict, blockwise
    from dask.highlevelgraph import HighLevelGraph

    numblocks = tuple(len(sizes) for sizes in chunks)
    blocks = {at: _Block(reader, at) for at in np.ndindex(numblocks)}
    layer = blockwise(
        _read_block, name, "tyx", BlockwiseDepDict(blocks, numblocks), "tyx", numblocks={}
    )
    graph = HighLevelGraph.from_collections(name, layer)
    meta = np.empty((0, 0, 0), reader.dtype)
    return Array(graph, name, chunks, dtype=reader.dtype, meta=meta)


def _blocks_in(task: Any) -> list[_Block]:
    """The blocks of cubes that a task of dask reads, however it was fused."""
    found = []
    stack = [task]
    while stack:
        part = stack.pop()
        if isinstance(part, _Block):
            found.append(part)
        elif isinstance(part, dict):
            stack.extend(part.values())
        elif isinstance(part, (tuple, list)):
            stack.extend(part)
        elif type(part).__module__ == "dask._task_spec":  # the tasks of dask 2024.12 and later
            value = getattr(part, "value", None)
            if isinstance(value, _Block):  # else data, which can be large
                found.append(value)
            stack.extend(getattr(part, "args", ()))
            stack.extend((getattr(part, "kwargs", None) or {}).values())
    return found


def _windows_of(tasks: Iterable[list[_Block]]) -> dict[Any, _Fetch]:
    """What to fetch for the blocks of these tasks, in order, by `_ahead_key`."""
    windows = {}
    for block in itertools.chain.from_iterable(tasks):
        for window in block.reader._to_fetch(block.at):
            windows[window[0]] = window
    return windows


def _expect_reads(dsk: Any, state: Any) -> None:
    """Lists the windows a computation will read, in order: dask calls it before the first task.

    They are fetched from the first read on (`_begin_plans`): never, when other processes read.
    """
    if not _READERS or sys.platform == "emscripten":
        return
    if _terrio._scoped_thread_limit() is not None or _terrio.max_threads() is not None:
        return  # many files are fetched at once
    # It rests on what dask keeps in `state`. Failing that, the reads are only slower.
    with contextlib.suppress(Exception):
        blocks = {key: found for key, task in dsk.items() if (found := _blocks_in(task))}
        if not blocks:
            return
        # dask runs the last task of `ready`, then puts there those that only waited for it.
        ready = list(state["ready"])
        waiting = {key: len(needs) for key, needs in state["waiting"].items()}
        order = []
        while ready:
            key = ready.pop()
            if key in blocks:
                order.append(blocks[key])
            for after in state["dependents"][key]:
                waiting[after] -= 1
                if not waiting[after]:
                    ready.append(after)
        if windows := _windows_of(order):
            with _PLANS_LOCK:
                _EXPECTED[id(state)] = windows


def _begin_plans(key: Any) -> None:
    """Has the windows of the computations that expect this one fetched ahead."""
    if not _EXPECTED:
        return
    with _PLANS_LOCK:
        for owner in [owner for owner, windows in _EXPECTED.items() if key in windows]:
            windows = _EXPECTED[owner]
            _BEGUN[owner] = list(windows)
            _AHEAD.plan(windows.values(), owner=owner)
            del _EXPECTED[owner]  # last: until then the other reads wait for the lock


def _forget_reads(dsk: Any, state: Any, failed: bool) -> None:
    """Lets go of what a computation did not read: dask calls it at its end."""
    with _PLANS_LOCK:
        _EXPECTED.pop(id(state), None)
        if begun := _BEGUN.pop(id(state), None):
            _AHEAD.forget(begun, owner=id(state))


def _follow_computations() -> None:
    """Has dask tell of each computation of this process. Again does nothing."""
    from dask.callbacks import Callback

    Callback.active.add((None, _expect_reads, None, None, _forget_reads))


class _NotRun(Exception):
    """Carries the graph of a computation that `_scheduled_graph` stops."""


def _scheduled_graph(arrays: list[Any]) -> dict[Any, Any]:
    """The graph dask's scheduler gets to compute these arrays, optimized and with its last step."""
    import dask

    def stop(graph: Any, keys: Any, **kwargs: Any) -> Any:
        raise _NotRun(graph)

    try:
        dask.compute(*arrays, scheduler=stop)
    except _NotRun as stopped:
        graph = stopped.args[0]
    return dict(graph if isinstance(graph, Mapping) else graph.__dask_graph__())


def _plan_reads(arrays: Iterable[Any], owner: Any = None) -> list[Any]:
    """Has the windows of remote cubes that computing dask arrays reads fetched ahead, in order.

    Without it, `_Sequence` guesses the next blocks from those read, and loses track where the
    order turns to another line or another computation starts.

    Returns:
        list: What `_AHEAD.forget` takes to let go of those not read.
    """
    import dask.local
    import dask.threaded
    from dask.base import get_scheduler
    from dask.order import order

    if not _READERS or sys.platform == "emscripten":  # no thread to fetch with
        return []
    arrays = [a for a in arrays if dask.is_dask_collection(a)]
    if not arrays:
        return []
    # A process or a cluster reads elsewhere.
    if get_scheduler(collections=arrays) not in (dask.threaded.get, dask.local.get_sync):
        return []
    graph = _scheduled_graph(arrays)
    rank = order(graph)
    windows = _windows_of(_blocks_in(graph[key]) for key in sorted(graph, key=rank.__getitem__))
    _AHEAD.plan(windows.values(), owner=owner)
    return list(windows)
