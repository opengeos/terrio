# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""`open_stac`: STAC items as a lazy xarray Dataset, one variable per asset along (time, y, x)."""

from __future__ import annotations

import contextlib
import contextvars
import itertools
import math
import os
import re
import sys
import threading
import warnings
import weakref
from collections import OrderedDict, deque
from collections.abc import Callable, Iterable, Mapping, Sequence
from concurrent.futures import Future, ThreadPoolExecutor, as_completed
from concurrent.futures import TimeoutError as FutureTimeout
from dataclasses import dataclass, replace
from datetime import datetime, timezone
from functools import partial
from typing import Any

import numpy as np
import xarray
from affine import Affine

from terrio import _terrio, thread_limit
from terrio._cancel import _check_cancelled
from terrio._terrio import _redact_diagnostic_location as _redact
from terrio.rio import warp
from terrio.rio._resample import best_overview
from terrio.rio.crs import CRS
from terrio.rio.dtypes import _gdal_typename
from terrio.rio.enums import Resampling
from terrio.rio.env import Env
from terrio.rio.env import _stack as _env_stack
from terrio.rio.errors import CRSError, TransformError
from terrio.rio.io import _is_remote, _terrio_path
from terrio.rio.warp import _WARP_NAMES, _WINDOW_TYPES, _crs_text
from terrio.xarray._crs import crs_from_user_input
from terrio.xarray._io import _open_source, _RasterPool, _Source, maybe_promote
from terrio.xarray._ops import geometry_input
from terrio.xarray._spatial import convert_str_to_resampling, generate_spatial_coords
from terrio.xarray.exceptions import NoDataInBounds

# The relative tolerance of pixel sizes, and the tolerance (in pixels) of origins off the lattice.
_SIZE_TOLERANCE = 1e-9
_ORIGIN_TOLERANCE = 1e-3
_LIKE_TOLERANCE = 0.1  # of a pixel: float32 coordinates are rounded
_OPEN_THREADS = 16
# The methods that interpolate at a pixel's centre, which is then in the source.
_POINT_METHODS = (
    Resampling.nearest,
    Resampling.bilinear,
    Resampling.cubic,
    Resampling.cubic_spline,
    Resampling.lanczos,
)
# A variable of more chunks warns: dask needs over 1 kB for each before anything is read.
_MANY_CHUNKS = 500_000
# The files one block of several time steps reads at once, and all such blocks together: each
# read holds its source pixels, and dask computes several blocks at once. Past the 16 reads, up to
# 48 more start while these extra ones hold under 512 MiB (`_AssetReader._held`): a remote read
# mostly waits for the network (about 0.45 s before the first byte from a cloud store across an
# ocean), and 16 do not keep a link busy.
_BLOCK_THREADS = 8
_BLOCK_READS = threading.BoundedSemaphore(16)
_EXTRA_READS = 48
_EXTRA_BYTES = 512 << 20
_READ_OVERHEAD = 64 << 10  # what any read holds besides its pixels


class _ExtraReads:
    """The reads started past the 16 of `_BLOCK_READS`, and the bytes of pixels they hold."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.count = 0
        self.nbytes = 0

    def take(self, nbytes: int) -> bool:
        """Starts a read of `nbytes` if one more fits, and says whether it did."""
        with self._lock:
            if self.count >= _EXTRA_READS or self.nbytes + nbytes > _EXTRA_BYTES:
                return False
            self.count += 1
            self.nbytes += nbytes
            return True

    def give(self, nbytes: int) -> None:
        """Ends a read `take` started."""
        with self._lock:
            self.count -= 1
            self.nbytes -= nbytes


_EXTRA = _ExtraReads()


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


def _renew_block_reads() -> None:
    """Frees all the reads in a forked child, which has none of the threads that hold them."""
    global _BLOCK_READS, _EXTRA, _AHEAD, _PLANS_LOCK
    _BLOCK_READS = threading.BoundedSemaphore(16)
    _EXTRA = _ExtraReads()
    _AHEAD = _ReadAhead()
    _PLANS_LOCK = threading.Lock()
    _EXPECTED.clear()
    _BEGUN.clear()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_renew_block_reads)


_Box = tuple[int, int, int, int]  # (top, bottom, left, right), in the cube's pixels


@dataclass
class _Entry:
    """One asset of one item: where it is, and the grid its `proj:*` metadata gives."""

    item: str
    asset: str
    href: str
    crs: CRS | None
    transform: Affine | None
    shape: tuple[int, int] | None  # (rows, cols)
    # The asset's `raster:bands` nodata, scale and offset, when it gives them.
    nodata: float | None = None
    scale: float | None = None
    offset: float | None = None
    source: _Source | None = None  # when the file was opened to read them

    @property
    def known(self) -> bool:
        """Whether the grid is known without opening the file."""
        return self.crs is not None and self.transform is not None and self.shape is not None


@dataclass
class _Item:
    """The parts of a STAC item `open_stac` reads."""

    id: str
    time: np.datetime64
    entries: dict[str, _Entry]


def _holds(dtype: np.dtype[Any], value: float) -> bool:
    """Whether a data type holds a value exactly (NaN in floats only)."""
    if dtype.kind not in "iu":
        return dtype.kind == "f" or not math.isnan(value)
    return float(value).is_integer() and np.iinfo(dtype).min <= value <= np.iinfo(dtype).max


def _nodata(entry: _Entry, dtype: np.dtype[Any], file_nodata: float | None) -> float | None:
    """An item's nodata: its `raster:bands` one if the data type holds it, else `file_nodata`."""
    if entry.nodata is not None and _holds(dtype, entry.nodata):
        return entry.nodata
    if file_nodata is not None and _holds(dtype, file_nodata):
        return file_nodata
    return None


class _AssetReader:
    """The pixels of one asset: a dask block function reading the windows a block covers.

    Pickles as paths, not file handles.
    """

    def __init__(
        self,
        steps: list[list[int]],
        merged: bool,
        parts: list[tuple[_RasterPool, int, int, int, int]],
        dtype: np.dtype[Any],
        fill: Any,
        native: np.dtype[Any],
        masked: bool,
        decode: list[tuple[Any, float, float]],
        warps: list[dict[str, Any] | None],
        ratios: list[tuple[float, float] | None],
        repeats: list[tuple[int, int]],
        chunks: tuple[tuple[int, ...], ...],
    ) -> None:
        """Creates the reader.

        Args:
            steps: Per time step: its items, as indices of the lists below.
            merged: Whether a time step takes the first valid pixel of its items, and `fill` where
                there is none. Else it has one item, whose pixels are kept.
            parts: Per item: the raster's pool, the (row, col) of its first pixel in the cube,
                and its (rows, cols).
            dtype: The data type of the variable.
            fill: The value of pixels no item covers.
            native: The data type of the files.
            masked: Whether nodata is masked with NaN, and the scales and offsets applied.
            decode: Per item: its nodata value, and its scale and offset (1 and 0 when not
                scaled).
            warps: Per item: the arguments of the `RegionWarp` into the cube's grid of an item
                on another grid (whose part is then the box it covers), else None.
            ratios: Per item: how many of its pixels, in x and y, one of the cube's spans, to
                choose the overview it is warped from, or None to warp its full resolution.
            repeats: Per item that is not warped: how many (rows, cols) of the cube each of its
                pixels fills, (1, 1) when they are the cube's.
            chunks: The sizes of the blocks along time, y and x.
        """
        self.edges = [[0, *itertools.accumulate(sizes)] for sizes in chunks]
        self.sequence = _Sequence()
        self.steps = steps
        self.merged = merged
        self.parts = parts
        self.dtype = dtype
        self.fill = fill
        self.native = native
        self.masked = masked
        self.decode = decode
        self.warps = warps
        self.ratios = ratios
        self.repeats = repeats

    def _at_nodata(self, data: np.ndarray[Any, Any], item: int) -> np.ndarray[Any, Any] | None:
        """The pixels at an item's nodata value, None when there is none."""
        nodata = self.decode[item][0]
        if nodata is None:
            return None
        if np.isnan(nodata):
            return np.isnan(data) if data.dtype.kind == "f" else None
        if not _holds(data.dtype, nodata):  # it masks nothing
            return None
        at: np.ndarray[Any, Any] = data == np.array(nodata).astype(data.dtype)
        return at

    def _decoded(
        self, data: np.ndarray[Any, Any], item: int, invalid: np.ndarray[Any, Any] | None
    ) -> np.ndarray[Any, Any]:
        """An item's pixels with the invalid ones masked and the scale and offset applied."""
        _, scale, offset = self.decode[item]
        out = data.astype(self.dtype)
        if invalid is not None:
            np.copyto(out, self.fill, where=invalid)
        # In place, and not at all when it changes nothing, as `open_rasterio` does.
        if scale != 1:
            np.multiply(out, scale, out=out)
        if offset != 0:
            np.add(out, offset, out=out)
        return out

    def __call__(self, block: tuple[int, ...]) -> np.ndarray[Any, Any]:
        """Reads a block.

        Args:
            block: Its place among the blocks along time, y and x.

        Returns:
            numpy.ndarray: The block, `(time, y, x)`.
        """
        self._read_ahead(block)
        (t0, t1), (r0, r1), (c0, c1) = self._bounds(block)
        shape = (t1 - t0, r1 - r0, c1 - c0)
        covering = []  # (time step, its items in the block, each with the part it covers)
        for step in range(t0, t1):
            boxes = []
            for item in self.steps[step]:
                _, row, col, rows, cols = self.parts[item]
                top, bottom = max(r0, row), min(r1, row + rows)
                left, right = max(c0, col), min(c1, col + cols)
                if top < bottom and left < right:
                    boxes.append((item, (top, bottom, left, right)))
            if boxes:
                covering.append((step, boxes))
        if shape[0] == 1 and not self.merged and covering:
            item, box = covering[0][1][0]
            if box == (r0, r1, c0, c1):  # the item's window is the block: no other to fill
                whole = self._read(item, box)
                if whole is not None:
                    return whole[0]
                covering = []
        out: np.ndarray[Any, Any] = np.full(shape, self.fill, self.dtype)
        stop = threading.Event()  # set by the first error: no other read starts

        def place(step: int, boxes: list[tuple[int, _Box]]) -> None:
            if self.merged:
                self._merge(out[step - t0], boxes, (r0, c0), stop)
                return
            ((item, box),) = boxes
            part = self._read(item, box)
            if part is not None:
                out[step - t0][_slices(box, (r0, c0))] = part[0][0]

        # A read waits for the network most of its time, so several files are read at once, within
        # the threads terrio may use: one, or Pyodide, which cannot start any, takes none.
        limits = (_terrio._scoped_thread_limit(), _terrio.max_threads())
        limit = min((n for n in limits if n is not None), default=None)
        workers = min(limit or _BLOCK_THREADS, _BLOCK_THREADS, len(covering))
        if workers < 2 or sys.platform == "emscripten":
            for step, boxes in covering:
                place(step, boxes)
            return out
        callers = [dict(env.options) for env in _env_stack()]

        def one(step: int, boxes: list[tuple[int, _Box]]) -> None:
            nbytes = sum(self._held(item, box) for item, box in boxes)
            if self.merged:  # `_merge`'s mask of the pixels still missing
                nbytes += (r1 - r0) * (c1 - c0)
            extra = False
            while not _BLOCK_READS.acquire(blocking=False):
                if _EXTRA.take(nbytes):
                    extra = True
                    break
                if _BLOCK_READS.acquire(timeout=0.1):
                    break
                _check_cancelled()
                if stop.is_set():
                    return
            try:
                if stop.is_set():
                    return
                with contextlib.ExitStack() as scope:
                    for options in callers:  # this thread's Envs and limit, in the pool's too
                        scope.enter_context(Env(**options))
                    if limit is not None:
                        scope.enter_context(thread_limit(limit // workers))
                    place(step, boxes)
            except BaseException:
                stop.set()
                raise
            finally:
                if extra:
                    _EXTRA.give(nbytes)
                else:
                    _BLOCK_READS.release()

        pool = ThreadPoolExecutor(workers)
        try:
            # Each read runs in a copy of this context: a `terrio.cancel_scope` in effect applies.
            reads = [
                pool.submit(contextvars.copy_context().run, one, step, boxes)
                for step, boxes in covering
            ]
            for read in as_completed(reads):
                read.result()
        finally:
            stop.set()  # an interrupt too drops the reads not started yet
            pool.shutdown(cancel_futures=True)
        return out

    def _bounds(self, block: tuple[int, ...]) -> Iterable[list[int]]:
        """The first and the last pixel, not included, of a block along time, y and x."""
        return (e[i : i + 2] for e, i in zip(self.edges, block, strict=True))

    def _read_ahead(self, block: tuple[int, ...]) -> None:
        """Starts to fetch the bytes of the blocks to come, when each is of one time step."""
        limits = (_terrio._scoped_thread_limit(), _terrio.max_threads())
        most = min((n for n in limits if n is not None), default=_AHEAD_BLOCKS)
        if sys.platform == "emscripten" or most == 1:
            return
        windows = self._to_fetch(block)
        if windows:
            for key, _, _ in windows:
                _begin_plans(key)
            planned = any(_AHEAD.is_planned(key) for key, _, _ in windows)
        else:  # nothing to fetch for it, but the plan may hold those that follow
            planned = bool(_EXPECTED or _BEGUN)
        if planned:
            return
        blocks = self.sequence.next(block, tuple(len(e) - 1 for e in self.edges))[:most]
        for window in itertools.islice((w for at in blocks for w in self._to_fetch(at)), most):
            if not _AHEAD.start(*window):
                return

    def _to_fetch(self, block: tuple[int, ...]) -> list[_Fetch]:
        """The windows of remote TIFFs that a block of one time step is sure to read.

        Of a merged day, the items that no earlier one overlaps there: which part of another is
        read depends on the pixels of those before it.
        """
        (t0, t1), (r0, r1), (c0, c1) = self._bounds(block)
        if t1 - t0 != 1:  # it reads its files together
            return []
        fetches: list[_Fetch] = []
        before: list[_Box] = []
        for item in self.steps[t0]:
            _, row, col, rows, cols = self.parts[item]
            top, bottom, left, right = box = (
                max(r0, row), min(r1, row + rows), max(c0, col), min(c1, col + cols)
            )  # fmt: skip
            if top >= bottom or left >= right:
                continue
            if not any(top < b and a < bottom and left < d and c < right for a, b, c, d in before):
                fetch = self._fetch(item, box)
                if fetch is not None:
                    fetches.append(fetch)
            before.append(box)
        return fetches

    def _fetch(self, item: int, box: _Box) -> _Fetch | None:
        """The fetch of an item's pixels under a box, None when it is not of a remote TIFF."""
        pool = self.parts[item][0]
        if not _is_remote(pool.path):
            return None
        # Only a TIFF's window is fetched alone: opening another file can be reading it whole.
        if not pool.path.partition("?")[0].lower().endswith((".tif", ".tiff")):
            return None
        region = (box[2], box[0], box[3] - box[2], box[1] - box[0])
        warper, window = self._source(item, box)
        if not (window[2] and window[3]):
            return None
        nbytes = window[2] * window[3] * self.native.itemsize
        on_level, ratio = None, self.ratios[item]
        if ratio is not None:
            # The overview read has up to twice the cube's pixels along the finer of x and y.
            nbytes = min(nbytes, math.ceil(4 * nbytes / min(ratio) ** 2))
            on_level = partial(self._on_overview, item, region, warper, window)
        callers = [dict(env.options) for env in _env_stack()]
        fetch = partial(_opened_ahead, pool.path, window, callers, on_level, nbytes)
        return _ahead_key(pool.path, window, warper and region), nbytes, fetch

    def _source(self, item: int, box: _Box) -> tuple[Any, tuple[int, int, int, int]]:
        """What warps an item, None when it is on the grid, and its own pixels under a box."""
        grid = self.warps[item]
        if grid is None:
            return None, self._window(item, box)[0]
        warper = _terrio.RegionWarp(**grid)
        top, bottom, left, right = box
        return warper, warper.source_window((left, top, right - left, bottom - top)) or (0, 0, 0, 0)

    def _on_overview(
        self,
        item: int,
        region: tuple[int, int, int, int],
        warper: Any,
        window: tuple[int, int, int, int],
        raster: Any,
    ) -> tuple[Any, tuple[int, int, int, int], int | None]:
        """What warps an item from the overview for the cube's pixels, its window and which it is.

        Without one that fits: `warper` and `window` as they were given, and None.
        """
        grid, ratio = self.warps[item], self.ratios[item]
        if grid is None or ratio is None:
            return warper, window, None
        (w, h), sizes = grid["src_size"], raster.overviews
        # As `gdalwarp` does, whatever the method.
        level = best_overview(sizes, w, h, w, h, w / ratio[0], h / ratio[1], False)
        if level is None:
            return warper, window, None
        warper = _terrio.RegionWarp(**_on_level(grid, sizes[level]))
        return warper, warper.source_window(region) or (0, 0, 0, 0), level

    def _window(self, item: int, box: _Box) -> tuple[tuple[int, int, int, int], int, int]:
        """An item's own pixels under a box, and the box's first pixel in them once repeated."""
        row, col = self.parts[item][1:3]
        top, bottom, left, right = box
        down, across = self.repeats[item]
        (y, skip_y), (x, skip_x) = divmod(top - row, down), divmod(left - col, across)
        window = (x, y, -(-(right - col) // across) - x, -(-(bottom - row) // down) - y)
        return window, skip_y, skip_x

    def _held(self, item: int, box: _Box) -> int:
        """At most the bytes a read of an item's pixels in a box holds, for the reads' budget.

        Per pixel of the box: the pixels as read, and in the variable's data type when masked
        (both live while converted); the masks of which are valid (masked, reprojected, or of a
        merged day with those `_merge` makes); and when enlarged, the copies `take` makes. A
        reprojected or resampled item also holds its source window at full resolution (an
        overview's is smaller), and each read `_READ_OVERHEAD`.
        """
        top, bottom, left, right = box
        grid = self.warps[item]
        masks = 4 if self.merged else 2 if grid is not None else 1 if self.masked else 0
        per = self.native.itemsize + masks
        if self.masked:
            per += self.dtype.itemsize
        if self.repeats[item] != (1, 1):
            per += 2 * self.dtype.itemsize + masks
        held = (bottom - top) * (right - left) * per + _READ_OVERHEAD
        if grid is not None:
            window = self._source(item, box)[1]
            held += window[2] * window[3] * (self.native.itemsize + 1)
        return held

    def _merge(
        self,
        out: np.ndarray[Any, Any],
        boxes: list[tuple[int, _Box]],
        origin: tuple[int, int],
        stop: threading.Event,
    ) -> None:
        """Writes the items of one time step into a block: at each pixel, the first valid one.

        Args:
            out: The block's pixels of the time step, filled.
            boxes: The items, each with the part of the block it covers.
            origin: The (row, col) of the block's first pixel in the cube.
            stop: Set when another time step of the block failed: no other item is read.
        """
        missing = np.ones(out.shape, bool)
        for item, box in boxes:
            # Read only around the pixels that the items before left out.
            todo = missing[_slices(box, origin)]
            rows, cols = np.flatnonzero(todo.any(axis=1)), np.flatnonzero(todo.any(axis=0))
            if not rows.size:
                continue
            if stop.is_set():
                return
            top, left = box[0], box[2]
            box = (
                top + int(rows[0]),
                top + int(rows[-1]) + 1,
                left + int(cols[0]),
                left + int(cols[-1]) + 1,
            )
            read = self._read(item, box, merged=True)
            if read is None:
                continue
            data, invalid = read
            part = _slices(box, origin)
            new = missing[part] if invalid is None else missing[part] & ~invalid[0]
            np.copyto(out[part], data[0], where=new)
            if self.native.kind == "f":  # a NaN that is not nodata gives way to the next item
                new = new & ~np.isnan(data[0])
            missing[part] &= ~new

    def _read(
        self, item: int, box: _Box, merged: bool = False
    ) -> tuple[np.ndarray[Any, Any], np.ndarray[Any, Any] | None] | None:
        """The pixels of an item, in the variable's data type.

        Args:
            item: The item.
            box: The pixels of the cube to read, in the item's part.
            merged: Whether the invalid pixels are wanted, even when they are not masked.

        Returns:
            tuple | None: The pixels, `(1, y, x)`, and which are invalid (None when none is, or
            they are not wanted); or None when the item has no pixel there.
        """
        pool = self.parts[item][0]
        top, bottom, left, right = box
        grid = self.warps[item]
        region = (left, top, right - left, bottom - top)
        down, across = self.repeats[item]
        _, skip_y, skip_x = self._window(item, box)
        warper, window = self._source(item, box)
        if not (window[2] and window[3]):
            return None
        invalid = None
        ahead = _AHEAD.take(_ahead_key(pool.path, window, warper and region))
        opened = pool.acquire() if ahead is None else contextlib.nullcontext(ahead)
        with _read_options(), opened as raster:
            if raster.count != 1:
                raise ValueError(
                    f"{_redact(pool.path)} has {raster.count} bands: open_stac reads "
                    "single-band assets"
                )
            if np.dtype(raster.dtype) != self.native:
                raise ValueError(
                    f"{_redact(pool.path)} has data type {raster.dtype}, but the cube's variable "
                    f"is {self.native} (that of the first item's file)"
                )
            if grid is None:
                data = raster.read([1], window=window, overview=None)
            else:
                warper, window, level = self._on_overview(item, region, warper, window, raster)
                if not (window[2] and window[3]):
                    return None
                init = grid["dst_nodata"] or 0.0
                data, valid = warper._warp_from(raster, level, region, window, [1], init)
                invalid = ~valid[None]
        del raster, ahead, opened  # its cached bytes go now, not after the next read
        data = np.asarray(data)
        if grid is None and (self.masked or merged):
            invalid = self._at_nodata(data, item)
        if self.masked:
            data = self._decoded(data, item, invalid)
        if (down, across) != (1, 1):
            rows = (skip_y + np.arange(region[3])) // down
            cols = (skip_x + np.arange(region[2])) // across
            data = data.take(cols, axis=2).take(rows, axis=1)
            if invalid is not None:
                invalid = invalid.take(cols, axis=2).take(rows, axis=1)
        return data, invalid


# The readers of remote cubes in use.
_READERS: weakref.WeakSet[_AssetReader] = weakref.WeakSet()
# The windows that the computations under way read, by computation, until its first read.
_EXPECTED: dict[int, dict[Any, _Fetch]] = {}
_BEGUN: dict[int, list[Any]] = {}  # and from then on, what `_AHEAD.forget` takes
_PLANS_LOCK = threading.Lock()  # a computation that fails ends while its other tasks still run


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


def _ahead_key(
    path: str, window: tuple[int, ...], region: tuple[int, ...] | None = None
) -> tuple[Any, ...]:
    """What a file opened ahead is kept under: its window, and the options of the `Env`s in effect.

    A read with other options, such as another user's credentials, opens the file itself. Of an
    item that is warped, also the `region` of the cube: several can have the same window.
    """
    options = [sorted((k, repr(v)) for k, v in env.options.items()) for env in _env_stack()]
    return path, window, repr(options), region


def _opened_ahead(
    path: str,
    window: tuple[int, int, int, int],
    callers: list[dict[str, Any]],
    on_level: Callable[[Any], tuple[Any, tuple[int, int, int, int], int | None]] | None = None,
    nbytes: int = 0,
) -> Any:
    """A file with the bytes of a window fetched, None when it is not read lazily.

    Args:
        path: The file.
        window: The window, (x, y, width, height).
        callers: The options of the `Env`s the read was asked for in.
        on_level: `_AssetReader._on_overview`, when it is an overview's window that is read.
        nbytes: The bytes of the pixels it was given room for.
    """
    with contextlib.ExitStack() as scope:
        for options in callers:
            scope.enter_context(Env(**options))
        scope.enter_context(_read_options())
        raster = _terrio.open_raster(path, lazy=True)
        if not raster.is_lazy:
            return None
        level = None
        if on_level is not None:
            _, window, level = on_level(raster)
            # No overview near: the read fetches what it needs itself.
            size = np.dtype(raster.dtype).itemsize
            if not window[2] * window[3] or window[2] * window[3] * size > 2 * nbytes:
                return raster
        raster._prefetch_window(window, level)
        return raster


def _on_level(grid: dict[str, Any], size: tuple[int, int]) -> dict[str, Any]:
    """The arguments of a file's `RegionWarp` for one of its overviews, of `size` pixels."""
    sx, sy = (full / level for full, level in zip(grid["src_size"], size, strict=True))
    x, a, b, y, d, e = grid["src_transform"]
    return {**grid, "src_size": size, "src_transform": (x, a * sx, b * sy, y, d * sx, e * sy)}


def _slices(box: _Box, origin: tuple[int, int]) -> tuple[slice, slice]:
    """A box of the cube as slices of a block whose first pixel is `origin`."""
    (top, bottom, left, right), (row, col) = box, origin
    return slice(top - row, bottom - row), slice(left - col, right - col)


def _read_options() -> contextlib.AbstractContextManager[Any]:
    """The options a cube's files are opened and read with.

    A window read is one dask task, and tasks already run in parallel: splitting each run of
    tiles into pieces of at least 1 MiB fetched at once by threads of their own (the default)
    costs requests and threads, and with them memory, so the runs are requested one after
    another. And each item's window is read once, so the HTTP cache is held to 16 MiB (from
    64 MiB, which only re-reads use): measured on Sentinel-2, it takes 46 MB off the peak with
    the same requests. A choice made in the environment (`TERRIO_HTTP_MULTIRANGE`,
    `GDAL_HTTP_MULTIRANGE`, `TERRIO_HTTP_CACHE_SIZE`, `CPL_VSIL_CURL_CACHE_SIZE`) is kept.
    """
    # The `Env`s of this thread count too (a read in the caller's thread: dask's sync scheduler).
    active: dict[str, Any] = {}
    for env in _env_stack():
        active.update(env.options)

    def chosen(*names: str) -> bool:
        return any(os.environ.get(n) or active.get(n) is not None for n in names)

    options: dict[str, Any] = {}
    if not chosen("TERRIO_HTTP_MULTIRANGE", "GDAL_HTTP_MULTIRANGE"):
        options["TERRIO_HTTP_MULTIRANGE"] = "SERIAL"
    if not chosen("TERRIO_HTTP_CACHE_SIZE", "CPL_VSIL_CURL_CACHE_SIZE"):
        options["TERRIO_HTTP_CACHE_SIZE"] = str(16 << 20)
    return Env(**options) if options else contextlib.nullcontext()


def _close_all(pools: list[_RasterPool]) -> None:
    """Closes the pools of a cube's rasters."""
    for pool in pools:
        pool.close()


def _item_dicts(items: Any) -> list[Mapping[str, Any]]:
    """STAC item dicts from pystac Items, an ItemCollection, a FeatureCollection or dicts.

    Args:
        items: The items.

    Returns:
        list: The item dicts.

    Raises:
        TypeError: If `items` is a string (a search URL is not supported) or holds other
            objects.
    """
    if isinstance(items, str):
        raise TypeError("open_stac takes items, not a URL or path (a search URL is not supported)")
    if isinstance(items, Mapping):
        if items.get("type") == "FeatureCollection":
            return _item_dicts(items["features"])
        return [items]
    if hasattr(items, "to_dict"):  # a pystac Item or ItemCollection
        return _item_dicts(items.to_dict())
    if not isinstance(items, Iterable):
        raise TypeError(f"items must be STAC items, not {type(items).__name__}")
    out: list[Mapping[str, Any]] = []
    for item in items:
        if isinstance(item, Mapping):
            out.append(item)
        elif hasattr(item, "to_dict"):
            out.append(item.to_dict())
        else:
            raise TypeError(f"items must be STAC items, not {type(item).__name__}")
    return out


def _datetime(item: Mapping[str, Any]) -> np.datetime64:
    """The datetime of an item (`datetime`, else `start_datetime`), in UTC.

    Args:
        item: The item dict.

    Returns:
        numpy.datetime64: The time, in nanoseconds.

    Raises:
        ValueError: If the item has no datetime.
    """
    props = item.get("properties") or {}
    text = props.get("datetime") or props.get("start_datetime")
    if not text:
        raise ValueError(f"item {item.get('id')!r} has no datetime")
    text = str(text)
    # The fraction is added in nanoseconds: Python 3.10's fromisoformat takes 3 or 6 digits only.
    fraction = re.search(r"\.(\d+)", text)
    nanoseconds = int(fraction.group(1)[:9].ljust(9, "0")) if fraction else 0
    whole = re.sub(r"\.\d+", "", text, count=1)
    whole = whole[:-1] + "+00:00" if whole[-1:] in "Zz" else whole
    try:
        parsed = datetime.fromisoformat(whole)
    except ValueError:
        raise ValueError(f"item {item.get('id')!r} has an invalid datetime {text!r}") from None
    try:
        if parsed.tzinfo is not None:
            parsed = parsed.astimezone(timezone.utc).replace(tzinfo=None)
    except OverflowError:
        parsed = datetime.min  # out of range, as the next check says
    if not 1678 <= parsed.year <= 2261:  # datetime64[ns] would wrap
        raise ValueError(f"item {item.get('id')!r}: datetime {text!r} is out of range")
    return np.datetime64(parsed, "ns") + np.timedelta64(nanoseconds, "ns")


def _href(item: Mapping[str, Any], name: str, asset: Mapping[str, Any]) -> str:
    """An asset's href, or an error naming the item."""
    if "href" not in asset:
        raise ValueError(f"item {item.get('id')!r}, asset {name!r} has no href")
    return str(asset["href"])


def _entry(item: Mapping[str, Any], name: str, asset: Mapping[str, Any]) -> _Entry:
    """An asset's href and its `proj:*` grid (the asset's own fields override the item's).

    Args:
        item: The item dict.
        name: The asset's key.
        asset: The asset dict.

    Returns:
        _Entry: The asset.
    """
    props = item.get("properties") or {}

    bands = asset.get("raster:bands") or [{}]
    band = bands[0] if isinstance(bands[0], Mapping) else {}

    def number(key: str) -> float | None:
        value = band.get(key)
        return None if value is None else float(value)

    # An asset with any CRS key of its own (even null: no CRS) takes none of its item's grid,
    # whose transform and shape are in the item's CRS.
    keys = ("proj:code", "proj:epsg", "proj:wkt2")
    owner = asset if any(k in asset for k in keys) else props
    code = next((owner[k] for k in keys if owner.get(k)), None)
    grid = {} if owner is asset else props
    transform = asset.get("proj:transform") or grid.get("proj:transform")
    shape = asset.get("proj:shape") or grid.get("proj:shape")
    return _Entry(
        item=str(item.get("id")),
        asset=name,
        href=_href(item, name, asset),
        crs=crs_from_user_input(code) if code else None,
        transform=Affine(*[float(v) for v in transform[:6]]) if transform else None,
        shape=(int(shape[0]), int(shape[1])) if shape else None,
        nodata=number("nodata"),
        scale=number("scale"),
        offset=number("offset"),
    )


def _asset_names(
    items: Sequence[Mapping[str, Any]], assets: Sequence[str] | str | None
) -> list[str]:
    """The assets to read: those given, else the GeoTIFF assets with the `data` role.

    Args:
        items: The item dicts.
        assets: The asset keys, or None.

    Returns:
        list[str]: The keys.

    Raises:
        ValueError: If an item lacks an asset, or no asset is a data GeoTIFF.
    """
    if isinstance(assets, str):
        assets = [assets]
    if assets is None:

        def is_data(a: Mapping[str, Any]) -> bool:
            return "tiff" in str(a.get("type", "")).lower() and "data" in (a.get("roles") or [])

        common = [k for k, a in (items[0].get("assets") or {}).items() if is_data(a)]
        names = [k for k in common if all(k in (i.get("assets") or {}) for i in items)]
        if not names:
            raise ValueError(
                "no GeoTIFF asset with the `data` role is in every item: pass `assets`"
            )
        return names
    if not assets:
        raise ValueError("assets is empty")
    for item in items:
        for name in assets:
            if name not in (item.get("assets") or {}):
                raise ValueError(f"item {item.get('id')!r} has no asset {name!r}")
    return list(assets)


def _region(geometry: Any, crs: Any) -> Any:
    """The area as a terrio Layer with a CRS (EPSG:4326 when it has none and `crs` is None).

    Args:
        geometry: Any input of `clip`.
        crs: The CRS of a geometry that has none.

    Returns:
        terrio.Layer: The area.
    """
    wkt = crs_from_user_input(crs if crs is not None else "EPSG:4326").to_wkt()
    layer = geometry_input(geometry, wkt)
    if not isinstance(layer, _terrio.Layer):
        layer = _terrio.Layer.from_geojson(
            {
                "type": "FeatureCollection",
                "features": [
                    {
                        "type": "Feature",
                        "properties": {},
                        "geometry": getattr(g, "__geo_interface__", g),
                    }
                    for g in layer
                ],
            },
            crs=wkt,
        )
    elif layer.crs_wkt is None:
        layer = _terrio.Layer.from_geojson(layer.to_geojson(), crs=wkt)
    if layer.bounds is None:
        raise ValueError("geometry has no coordinates")
    return layer


def _footprint_hits(bbox: Sequence[float] | None, area: tuple[float, float, float, float]) -> bool:
    """Whether an item's footprint (`bbox`, EPSG:4326) can touch an area (EPSG:4326).

    Footprints without a usable bbox, or across the antimeridian, are kept. Longitudes a full turn
    apart are the same place: an area at 181 degrees touches a footprint at -179.
    """
    if bbox is None or len(bbox) not in (4, 6):
        return True
    west, south, east, north = (bbox[0], bbox[1], bbox[-3], bbox[-2]) if len(bbox) == 6 else bbox
    if west > east or area[0] > area[2]:
        return True
    if north < area[1] or south > area[3]:
        return False
    return any(east >= area[0] + turn and west <= area[2] + turn for turn in (-360, 0, 360))


def _open_all(entries: list[_Entry]) -> None:
    """Opens the files of entries without a known grid, in parallel, and reads their grids."""
    if not entries:
        return
    with ThreadPoolExecutor(min(_OPEN_THREADS, len(entries))) as pool:
        # The options are those of the reads: a raster keeps the ones it was opened with.
        callers = [dict(env.options) for env in _env_stack()]

        def open_one(entry: _Entry) -> _Source:
            with contextlib.ExitStack() as scope:
                for options in callers:  # the caller's Envs, in this pool thread too
                    scope.enter_context(Env(**options))
                scope.enter_context(_read_options())
                src = _open_source(entry.href, None)
            # Lazily read files keep no raster (nor its cached bytes, nor a file handle while the
            # others open) between chunks, nor until the first: the file is opened again when read.
            src.pool.retain = False
            if src.pool._shared is None:
                src.pool.close()
            return src

        sources = list(pool.map(open_one, entries))
    for entry, src in zip(entries, sources, strict=True):
        if src.crs is None:
            raise ValueError(f"item {entry.item!r}, asset {entry.asset!r} has no CRS")
        entry.source = src
        entry.crs, entry.transform, entry.shape = src.crs, src.transform, (src.height, src.width)


def _open_all_for_metadata(entries: Mapping[str, _Entry]) -> None:
    """Opens the files of entries not yet opened, and checks them against their `proj:*` grid.

    Raises:
        ValueError: If a file's grid differs from the item's `proj:*` metadata.
    """
    todo = [e for e in entries.values() if e.source is None]
    known = [(e, e.crs, e.transform, e.shape) for e in todo]
    _open_all(todo)
    for entry, crs, transform, shape in known:
        src = entry.source
        assert src is not None and transform is not None
        if (crs, shape) != (src.crs, (src.height, src.width)) or any(
            not math.isclose(a, b, rel_tol=1e-9, abs_tol=1e-9)
            for a, b in zip(transform[:6], src.transform[:6], strict=True)
        ):
            raise ValueError(
                f"item {entry.item!r}, asset {entry.asset!r}: the file's grid ({src.crs}, "
                f"{src.height} x {src.width}, {tuple(src.transform)[:6]}) differs from its "
                f"proj:* metadata ({crs}, {shape}, {tuple(transform)[:6]})"
            )


def _check_crs(ref: _Entry, entry: _Entry) -> None:
    """Raises a ValueError if an entry is in another CRS than the reference."""
    assert ref.crs is not None and entry.crs is not None
    if entry.crs != ref.crs:
        raise ValueError(
            f"item {entry.item!r}, asset {entry.asset!r} is in {entry.crs.to_string()}, but item "
            f"{ref.item!r} is in {ref.crs.to_string()}: pass dst_crs, the one to reproject the "
            "others to"
        )


def _size(entry: _Entry) -> tuple[float, float]:
    """An entry's pixel (width, height), without their signs."""
    assert entry.transform is not None
    return abs(entry.transform.a), abs(entry.transform.e)


def _same_size(a: tuple[float, float], b: tuple[float, float]) -> bool:
    """Whether two pixel sizes are one, but for rounding."""
    return all(math.isclose(x, y, rel_tol=_SIZE_TOLERANCE) for x, y in zip(a, b, strict=True))


def _finest(entries: Iterable[_Entry], crs: CRS) -> _Entry | None:
    """The first of the entries in a CRS with the smallest pixels, None when none is in it."""
    same = [e for e in entries if e.transform is not None and e.crs == crs]
    if not same:
        return None
    # By area, then width: pixels of one area and other shapes do not depend on the order.
    least = min((_size(e) for e in same), key=lambda size: (math.prod(size), size))
    return next(e for e in same if _same_size(_size(e), least))


def _lattice(ref: _Entry, entry: _Entry) -> _Box:
    """The (row0, row1, col0, col1) of an entry on the reference entry's pixel lattice.

    Args:
        ref: The entry whose grid is the cube's.
        entry: The entry.

    Returns:
        tuple: The box, in pixels.

    Raises:
        ValueError: If the entry is in another CRS, is rotated or turned, or is off the lattice.
    """
    _check_crs(ref, entry)
    assert ref.transform is not None and entry.transform is not None and entry.shape is not None
    where = f"item {entry.item!r}, asset {entry.asset!r}"
    r, t = ref.transform, entry.transform
    same_size = all(
        math.isclose(x, y, rel_tol=_SIZE_TOLERANCE, abs_tol=0.0)
        for x, y in ((r.a, t.a), (r.e, t.e))
    )
    if not same_size or t.b != 0 or t.d != 0 or r.b != 0 or r.d != 0:
        raise ValueError(
            f"{where} has pixels of {t.a} x {t.e} (rotation {t.b}, {t.d}), but {ref.asset!r} "
            f"of item {ref.item!r} has {r.a} x {r.e}: items on other pixel grids "
            "(a rotation or another orientation) are not supported"
        )
    col, row = (t.c - r.c) / r.a, (t.f - r.f) / r.e
    if abs(col - round(col)) > _ORIGIN_TOLERANCE or abs(row - round(row)) > _ORIGIN_TOLERANCE:
        raise ValueError(
            f"{where} is off the pixel lattice of item {ref.item!r} by "
            f"{col - round(col):.3f} x {row - round(row):.3f} pixels: items "
            "of one CRS must share one pixel lattice"
        )
    return round(row), round(row) + entry.shape[0], round(col), round(col) + entry.shape[1]


def _on_lattice(ref: _Entry, entry: _Entry) -> bool:
    """Whether an entry of the reference's CRS and pixel size is on its lattice."""
    try:
        _lattice(ref, entry)
    except ValueError:
        return False
    return True


def _repeats(ref: _Entry, entry: _Entry) -> tuple[int, int] | None:
    """How many (rows, cols) of the reference's lattice each pixel of an entry in its CRS fills.

    None when it is not a whole number of them, each way.
    """
    assert ref.transform is not None and entry.transform is not None and entry.shape is not None
    r, t = ref.transform, entry.transform
    down, across = round(t.e / r.e), round(t.a / r.a)
    if down < 1 or across < 1 or t.b != 0 or t.d != 0:
        return None
    fine = replace(
        entry,
        transform=Affine(t.a / across, 0.0, t.c, 0.0, t.e / down, t.f),
        shape=(entry.shape[0] * down, entry.shape[1] * across),
    )
    if not _same_size(_size(ref), _size(fine)) or not _on_lattice(ref, fine):
        return None
    # Slightly off the lattice, the box an entry is read for starts or ends a pixel further.
    return (down, across) if _lattice(ref, fine) == _resampled_box(ref, entry) else None


def _resampled_box(ref: _Entry, entry: _Entry) -> _Box:
    """The (row0, row1, col0, col1) an entry of another pixel size covers on that lattice.

    Raises:
        ValueError: If the entry is in another CRS or rotated.
    """
    _check_crs(ref, entry)
    assert ref.transform is not None and entry.transform is not None
    r, t = ref.transform, entry.transform
    if t.b != 0 or t.d != 0:
        raise ValueError(
            f"item {entry.item!r}, asset {entry.asset!r} has a rotated grid, which is not supported"
        )
    box = _extent(entry)
    rows = sorted(round((y - r.f) / r.e, 6) for y in (box[1], box[3]))
    cols = sorted(round((x - r.c) / r.a, 6) for x in (box[0], box[2]))
    return math.floor(rows[0]), math.ceil(rows[1]), math.floor(cols[0]), math.ceil(cols[1])


def _extent(entry: _Entry, reach: float = 0.0) -> tuple[float, float, float, float]:
    """The (left, bottom, right, top) of an entry, in its CRS, `reach` larger on each side."""
    assert entry.transform is not None and entry.shape is not None
    t = entry.transform
    corners = [(c, w) for c in (0, entry.shape[1]) for w in (0, entry.shape[0])]
    xs = [t.a * c + t.b * w + t.c for c, w in corners]
    ys = [t.d * c + t.e * w + t.f for c, w in corners]
    return min(xs) - reach, min(ys) - reach, max(xs) + reach, max(ys) + reach


def _steps(ref: _Entry, entry: _Entry) -> tuple[np.ndarray[Any, Any], np.ndarray[Any, Any]] | None:
    """The width and height of the reference's pixels in an entry's CRS, at points all over it.

    None where the entry has no box in the reference's CRS.
    """
    assert ref.transform is not None
    left, bottom, right, top = _extent(entry)
    xs, ys = (
        a.ravel() for a in np.meshgrid(np.linspace(left, right, 5), np.linspace(bottom, top, 5))
    )
    dx, dy = ref.transform.a, ref.transform.e
    try:
        px, py = (np.asarray(v) for v in warp.transform(entry.crs, ref.crs, xs, ys))
        (x0, y0), *moved = [
            tuple(np.asarray(v) for v in warp.transform(ref.crs, entry.crs, px + sx, py + sy))
            for sx, sy in ((0.0, 0.0), (dx, 0.0), (-dx, 0.0), (0.0, dy), (0.0, -dy))
        ]
    except (TransformError, CRSError):
        return None
    east, west, down, up = (np.hypot(x - x0, y - y0) for x, y in moved)
    # The shorter of two opposite steps: at the antimeridian one comes back a world away.
    return np.minimum(east, west), np.minimum(down, up)


def _reach(ref: _Entry, entry: _Entry) -> float:
    """How far from an entry, in its CRS, a pixel of the reference's lattice can still take from it.

    The methods that gather the source pixels under a pixel (average, mode, max...) take those of
    the box around its footprint on the entry's grid: two footprints hold it, however turned.
    """
    steps = _steps(ref, entry)
    return 0.0 if steps is None else 2 * float(steps[0].max() + steps[1].max())


def _ratios(ref: _Entry, entry: _Entry) -> tuple[float, float] | None:
    """How many of an entry's pixels, in x and y, a pixel of the reference's lattice spans.

    None when unknown: a point of it has no position in the other CRS.
    """
    assert entry.transform is not None
    steps, t = _steps(ref, entry), entry.transform
    if steps is None or not all(0 < v.min() < math.inf for v in steps):  # NaN too
        return None
    return (
        float(steps[0].min()) / math.hypot(t.a, t.d),
        float(steps[1].min()) / math.hypot(t.b, t.e),
    )


def _bounds_in(
    src_crs: Any, dst_crs: Any, bounds: tuple[float, float, float, float]
) -> tuple[float, float, float, float] | None:
    """Bounds in another CRS, or None when their edges do not bound them there.

    The edges of a world image, or of one around a pole, can be inside it in another CRS, or
    partly outside of the CRS's domain. An image across the antimeridian is on both sides of a
    world CRS, up to edges that no point need be near. Its inner points tell.
    """
    xs, ys = np.meshgrid(np.linspace(*bounds[::2], 21), np.linspace(*bounds[1::2], 21))
    try:
        px, py = warp.transform(src_crs, dst_crs, xs.ravel(), ys.ravel())
        box = warp.transform_bounds(src_crs, dst_crs, *bounds, densify_pts=101)
    except (TransformError, CRSError):  # a point outside of the domain
        return None
    width, height = box[2] - box[0], box[3] - box[1]
    slack = 1e-6 * max(width, height)
    inside = (
        box[0] - slack <= min(px)
        and max(px) <= box[2] + slack
        and box[1] - slack <= min(py)
        and max(py) <= box[3] + slack
    )
    # A step of the 20 across over half of the box, and back from the others, is a jump to the
    # other side (one that goes on the same way is stretched, as near the poles in Mercator).
    for points, size in ((px, width), (py, height)):
        for axis in (0, 1):
            steps = np.diff(np.asarray(points).reshape(21, 21), axis=axis)
            turns = (steps.min(axis=axis) < 0) & (steps.max(axis=axis) > 0)
            inside = inside and not np.any(turns & (np.abs(steps).max(axis=axis) > size / 2))
    return box if inside else None


def _past_edge(crs: Any, bounds: tuple[float, float, float, float]) -> bool:
    """Whether bounds go over the antimeridian in a world CRS, as a grid from 0 to 360 degrees.

    What is there also has other coordinates, those that a transform gives: boxes cannot tell.
    """
    if crs.is_geographic:
        return bounds[0] < -180 or bounds[2] > 180
    xs, ys = (a.ravel() for a in np.meshgrid(bounds[::2], bounds[1::2]))
    try:
        back, _ = warp.transform("EPSG:4326", crs, *warp.transform(crs, "EPSG:4326", xs, ys))
    except (TransformError, CRSError):  # a corner outside of the domain: it may
        return True
    return not np.abs(np.asarray(back) - xs).max() <= 0.01 * (bounds[2] - bounds[0])


def _warped_box(ref: _Entry, entry: _Entry, reach: float = 0.0) -> tuple[int, int, int, int] | None:
    """The (row0, row1, col0, col1) an entry in another CRS covers on the reference's lattice.

    `reach` (`_reach`) and a pixel larger on each side: its edges curve in the reference's CRS.
    None when it has no such box (`_bounds_in`).
    """
    assert ref.transform is not None
    r = ref.transform
    box = _bounds_in(entry.crs, ref.crs, _extent(entry, reach))
    if box is None:
        return None
    cols = sorted((x - r.c) / r.a for x in (box[0], box[2]))
    rows = sorted((y - r.f) / r.e for y in (box[1], box[3]))
    return (
        math.floor(rows[0]) - 1,
        math.ceil(rows[1]) + 1,
        math.floor(cols[0]) - 1,
        math.ceil(cols[1]) + 1,
    )


def _meets(
    entry: _Entry, crs: CRS, bounds: tuple[float, float, float, float], reach: float
) -> bool:
    """Whether an entry's extent can meet bounds in another CRS, seen from the entry's CRS.

    With the same test in the other CRS, it leaves out the bounds in an empty corner of the box
    of an entry whose grid is turned there.
    """
    left, bottom, right, top = _extent(entry, reach)
    b = _bounds_in(crs, entry.crs, bounds)
    return b is None or (b[0] < right and b[2] > left and b[1] < top and b[3] > bottom)


def _shifted(sizes: tuple[int, ...], origin: int, tile: int) -> tuple[int, ...]:
    """Chunk sizes with boundaries on tile boundaries, for a cube `origin` pixels into the tiles.

    A short first chunk, then the chunk size of `sizes`.
    """
    first = (-origin) % tile
    total = sum(sizes)
    if first == 0 or first >= total:
        return sizes
    full, rest = divmod(total - first, sizes[0])
    return (first, *([sizes[0]] * full), *([rest] if rest else []))


def _normalized_chunks(
    chunks: Any,
    shape: tuple[int, int, int],
    dtype: np.dtype[Any],
    block: tuple[int, int],
    origin: tuple[int, int],
) -> tuple[tuple[int, ...], ...]:
    """Dask chunks of a (time, y, x) variable.

    For `True`, whole multiples of the source tiles, with boundaries on the tiles of an item at
    the lattice's origin (a short first chunk when the cube starts inside a tile).

    Args:
        chunks: `True`, `"auto"`, an int, a tuple or a dict of dimensions.
        shape: The variable's shape.
        dtype: Its data type.
        block: The source's tile (rows, cols).
        origin: The (row, col) of the cube's first pixel from the first pixel of the item whose
            tiles the chunks follow.

    Returns:
        tuple: The chunk sizes per dimension.
    """
    from dask.array.core import normalize_chunks

    if isinstance(chunks, Mapping):
        chunks = tuple(chunks.get(d, -1) for d in ("time", "y", "x"))
    if chunks is True or chunks == "auto":
        norm = normalize_chunks(  # type: ignore[no-untyped-call]
            (1, "auto", "auto"), shape, dtype=dtype, previous_chunks=(1, *block)
        )
        norm = (
            norm[0],
            _shifted(norm[1], origin[0], block[0]),
            _shifted(norm[2], origin[1], block[1]),
        )
    else:
        norm = normalize_chunks(chunks, shape, dtype=dtype)  # type: ignore[no-untyped-call]
        if norm[1][0] < min(block[0], shape[1]) or norm[2][0] < min(block[1], shape[2]):
            warnings.warn(
                f"chunks of {norm[1][0]} x {norm[2][0]} pixels are smaller than the source's "
                f"tiles of {block[0]} x {block[1]}: each chunk decodes whole tiles, so tiles "
                "shared by chunks are decoded again",
                stacklevel=3,
            )
    count = math.prod(len(sizes) for sizes in norm)
    if count > _MANY_CHUNKS:
        warnings.warn(
            f"the cube is {shape[1]} x {shape[2]} pixels and {shape[0]} time steps, {count} "
            "chunks per asset, and dask's list of them takes over 1 kB each: pass geometry to "
            "cover an area only, or larger chunks",
            stacklevel=3,
        )
    return tuple(norm)


def _cube_like(like: xarray.DataArray | xarray.Dataset) -> tuple[_Entry, Any, Any]:
    """The grid of an array as an entry, and its x and y coordinates.

    Raises:
        ValueError: If it has no CRS, no evenly spaced x and y coordinates, an unknown pixel size,
            or a rotated grid.
    """
    grid = like.terrio
    if grid.crs is None:
        raise ValueError("like has no CRS: set it with .terrio.write_crs")
    written = grid._cached_transform()
    if written is not None and (written.b != 0 or written.d != 0):
        raise ValueError("like has a rotated grid, which is not supported")
    axes = []
    for dim, size in ((grid.x_dim, written and written.a), (grid.y_dim, written and written.e)):
        if dim not in like.coords:  # xarray would make them up
            raise ValueError("like needs x and y coordinates")
        values = like[dim].values
        at = values.astype("float64")
        # From the coordinates: the written transform is that of the array before any selection.
        step = float(at[-1] - at[0]) / (at.size - 1) if at.size > 1 else size
        if step is None:
            raise ValueError(
                "like is one pixel wide or high: pass its transform to .terrio.write_transform"
            )
        off = np.abs(at - (at[0] + step * np.arange(at.size)))
        if step == 0 or not (off <= _LIKE_TOLERANCE * abs(step)).all():  # NaN too
            raise ValueError("like needs evenly spaced x and y coordinates")
        axes.append((values, step, float(at[0]) - step / 2))
    (x, dx, left), (y, dy, top) = axes
    transform = Affine(dx, 0.0, left, 0.0, dy, top)
    return _Entry("like", "like", "", grid.crs, transform, (y.size, x.size)), x, y


def _method(resampling: Resampling | str) -> Resampling:
    """A resampling method from its name or value.

    Raises:
        ValueError: If `terrio.rio.warp` does not support it.
    """
    if isinstance(resampling, str):
        resampling = convert_str_to_resampling(resampling)
    method = Resampling(resampling)
    if method not in _WARP_NAMES:
        raise ValueError(f"resampling {method.name!r} is not supported")
    return method


def _pixel_size(resolution: Any) -> tuple[float, float]:
    """A resolution as a pixel's (width, height).

    Raises:
        ValueError: If it is not a positive number, or two.
    """
    try:
        flat = np.atleast_1d(np.asarray(resolution, dtype=float))
    except (TypeError, ValueError):
        flat = np.array([np.nan])
    values = tuple(float(v) for v in flat.ravel()) * (2 if flat.size == 1 else 1)
    if flat.ndim != 1 or len(values) != 2 or not all(0 < v < math.inf for v in values):
        raise ValueError(f"resolution {resolution} is not a positive pixel size, or two")
    return values[0], values[1]


def open_stac(
    items: Any,
    assets: Sequence[str] | str | None = None,
    *,
    geometry: Any = None,
    crs: Any = None,
    dst_crs: Any = None,
    resolution: float | Sequence[float] | None = None,
    like: xarray.DataArray | xarray.Dataset | None = None,
    resampling: Resampling | str | Mapping[str, Resampling | str] = Resampling.nearest,
    merge_days: bool = False,
    chunks: Any = True,
    masked: bool = False,
    mask_and_scale: bool = False,
) -> xarray.Dataset:
    """Opens STAC items as a lazy Dataset, one variable per asset along (time, y, x).

    The items must share one CRS, and those of an asset one pixel lattice (the same pixel size,
    origins a whole number of pixels apart), as the tiles of a Sentinel-2 UTM zone do; with
    `dst_crs`, items in other CRSs (the tiles of the next zone) are reprojected onto it. Assets of
    larger pixels are enlarged to the finest ones (Sentinel-2's 20 m `scl` next to its 10 m
    bands), or all are resampled to `resolution`, a coarser one from their overviews. Each item is
    one time step, unless `merge_days` makes one of the tiles of a day. Pixels are read when
    computed: one dask task per variable and chunk reads the windows of the items covering the
    chunk, with the tiles it needs only, from local files or remote COGs.

    The earliest item kept (the first item, below; with `dst_crs`, the earliest one in it, if
    any) sets each asset's data type, nodata value and chunk alignment (when every item kept is
    reprojected, the chunks start at the cube's first pixel). The data type is that of
    its file (an item with another data type raises an error when read); the nodata value
    (`_FillValue`) is its `raster:bands` nodata, else its file's (another value in a later item is
    not detected); pixels no item covers are filled with it (0 without nodata). Only the first
    item's file is checked against its `proj:*` metadata: the others are trusted. The items' hrefs
    are opened as given (local paths and any URL; a relative href is relative to the current
    directory), so items should come from a trusted catalog. Files are read in dask's threads, so
    their credentials and options come from the process environment, or from a `terrio.rio.Env`
    around `open_stac`, which reaches the opens only, not the threaded reads.

    Args:
        items: pystac Items or an ItemCollection (pystac is not needed otherwise), a STAC
            FeatureCollection dict, or item dicts.
        assets: The asset keys to read (one variable each), else the GeoTIFF assets with the
            `data` role that every item has. Assets must have a single band.
        geometry: The area, as `clip` takes it (bounds, GeoJSON, WKT, a Shapely geometry, a
            GeoDataFrame, a vector file...). Items whose footprint (`bbox`) misses it are dropped
            before any file is opened, and the cube covers its bounds, aligned to the pixel
            lattice (without it: the union of the items). Pixels outside the geometry itself are
            not masked: use `clip` for that.
        crs: The CRS of a geometry that has none (default: EPSG:4326).
        dst_crs: The cube's CRS, which must be that of one item at least: their pixel lattice is
            the cube's, and their pixels are read as they are (but at another `resolution`). The
            items in other CRSs are
            reprojected when computed, each chunk from the window it needs, with the pixels
            `terrio.rio.warp.reproject` gives for the whole file (with its default sampling: they
            do not depend on the chunks, whatever `TERRIO_WARP_GRID`).
        resolution: The pixel size in the cube's CRS, a number or `(x, y)`: by default the finest
            of the assets (of the items in `dst_crs`, when it is given), whose files are then read
            as they are. With another one, the cube's pixel edges are at whole multiples
            of it, and each file is resampled from its coarsest overview whose pixels are not
            larger (by over a tenth of a full-resolution pixel: `gdalwarp`'s rule), or from its
            full resolution when it has none.
        like: A DataArray or Dataset with a CRS, whose grid the cube takes: its CRS, pixels and
            extent, with the same `x` and `y` coordinates, to compute on both together (Landsat
            on a cube of Sentinel-2). Instead of `geometry`, `crs`, `dst_crs` and `resolution`; no
            item has to be in its CRS. The items with its pixels are read as they are, the others
            are resampled as with a `resolution`.
        resampling: How items in other CRSs, assets of larger pixels, and all at another
            `resolution`, are resampled (a name or a `terrio.rio.enums.Resampling`), or a dict of
            one per asset, with `"*"` for the others (default: nearest): `{"scl": "nearest", "*":
            "bilinear"}` keeps the classes of `scl`. `sum` reads no overview.
        merge_days: Make one time step of the items of each day, such as the tiles of one
            satellite pass: the solar day at the cube's centre, which a pass near midnight UTC
            does not split. Each pixel is the first valid one, from the items in the cube's CRS,
            then from the reprojected ones, in time order; an item is read only where the ones
            before left pixels out. A pixel valid in none of them is as one no item covers. The
            step has the `time` of its earliest item, and their ids joined with commas as `id`.
        chunks: `True` or `"auto"` for whole multiples of the source tiles, aligned with the
            first item's tiles, one time step per chunk; or an int, a tuple or a dict of `time`,
            `y` and `x` as dask takes them.
        masked: Mask nodata pixels, and pixels no item covers, with NaN: integers of up to 16
            bits become float32, larger ones float64, as with `open_rasterio`. Only nodata values
            are masked (not alpha bands or internal masks). An item's nodata is its asset's
            `raster:bands` one, else the first item's file's; the nodata value goes to the
            encoding.
        mask_and_scale: Mask, and apply each item's scale and offset: its asset's
            `raster:bands` ones, else those of the first item's file (items of one collection
            can differ, as Sentinel-2's offsets do since 2022).

    Returns:
        xarray.Dataset: The cube, with the coordinates `time` (the items' datetimes, UTC, sorted;
        one per day with `merge_days`), `id` (the item ids along `time`), `y`, `x` and the CRS as
        `spatial_ref`.

    Raises:
        ValueError: If an item is in another CRS and `dst_crs` is not given, no item is in
            `dst_crs`, an item is off the pixel lattice, the items of an asset have several pixel
            sizes and `resolution` is not given, an asset has several bands, an item
            lacks an asset or a datetime, `resampling` is not one `terrio.rio.warp` supports, or
            `like` has no CRS, no evenly spaced coordinates or a rotated grid, or is given with
            another grid option, or an asset to resample is not of 8 to 64 bit integers, float32
            or float64.
        NoDataInBounds: If no item touches `geometry`.
        TypeError: If `items` is not STAC items.
    """
    if chunks in (None, 0):  # False too
        raise ValueError("open_stac is lazy and needs chunks (dask)")
    import dask.array  # noqa: F401 (before any file is opened)
    from dask.base import tokenize

    masked = masked or mask_and_scale
    given = resampling if isinstance(resampling, Mapping) else {"*": resampling}
    by_key = {key: _method(value) for key, value in given.items()}
    cube: _Entry | None = None
    if like is not None:
        if any(v is not None for v in (geometry, crs, dst_crs, resolution)):
            raise ValueError("like sets the grid: pass no geometry, crs, dst_crs or resolution")
        cube, like_x, like_y = _cube_like(like)
        geometry, crs = _extent(cube), cube.crs
        dst_crs = crs
    if dst_crs is not None:
        dst_crs = crs_from_user_input(dst_crs)
    dicts = _item_dicts(items)
    if not dicts:
        raise ValueError("no items")
    area = None
    missed: list[Mapping[str, Any]] = []
    if geometry is not None:
        area = _region(geometry, crs)
        lonlat = warp.transform_bounds(area.crs_wkt, "EPSG:4326", *area.bounds)
        hits = [_footprint_hits(d.get("bbox"), lonlat) for d in dicts]
        missed = [d for d, hit in zip(dicts, hits, strict=True) if not hit]
        dicts = [d for d, hit in zip(dicts, hits, strict=True) if hit]
        if not dicts:
            raise NoDataInBounds("no item's footprint touches the geometry")
    # Of the items kept: a dropped item needs no asset.
    names = _asset_names(dicts, assets)
    if unknown := sorted(by_key.keys() - {*names, "*"}, key=str):
        raise ValueError(f"resampling is given for assets that are not read: {unknown}")
    rest = by_key.get("*", Resampling.nearest)
    methods = {name: by_key.get(name, rest) for name in names}
    records = [
        _Item(
            id=str(d.get("id")),
            time=_datetime(d),
            entries={n: _entry(d, n, d["assets"][n]) for n in names},
        )
        for d in dicts
    ]
    _open_all([e for r in records for e in r.entries.values() if not e.known])
    entries = [e for r in records for e in r.entries.values()]
    first_crs = entries[0].crs
    assert first_crs is not None
    ref = cube if cube is not None else _finest(entries, first_crs)
    if cube is None and dst_crs is not None:
        same = _finest(entries, dst_crs)
        if same is None:  # an item the area misses sets the grid too, opened only if it must be
            others = [
                _entry(d, n, d["assets"][n]) for d in missed for n in names if n in d["assets"]
            ]
            same = _finest((e for e in others if e.known), dst_crs)
            if same is None:
                _open_all([e for e in others if not e.known and e.crs in (None, dst_crs)])
                same = _finest(others, dst_crs)
            entries += others
        if same is None:
            found = sorted({e.crs.to_string() for e in entries if e.crs is not None})
            raise ValueError(
                f"no item is in dst_crs ({dst_crs.to_string()}), whose pixel lattice the cube "
                f"takes: the items are in {', '.join(found)}"
            )
        ref = same
    assert ref is not None and ref.transform is not None
    # Those in the cube's CRS (the others, when `dst_crs` is given, are reprojected).
    aligned = {
        (i, name): entry
        for i, rec in enumerate(records)
        for name, entry in rec.entries.items()
        if dst_crs is None or entry.crs == ref.crs
    }
    if cube is None and resolution is None:  # one finer item does not make the whole cube finer
        firsts: dict[str, _Entry] = {}
        for (_, name), e in aligned.items():
            one = firsts.setdefault(name, e)
            if e.crs == one.crs and not _same_size(_size(e), _size(one)):
                raise ValueError(
                    f"item {e.item!r}, asset {name!r} has pixels of {_size(e)}, but those of item "
                    f"{one.item!r} are of {_size(one)}: pass resolution, the cube's pixel size"
                )
    size = _size(ref) if resolution is None else _pixel_size(resolution)
    resampled = not _same_size(size, _size(ref))
    if resampled:  # the lattice of that pixel size from the CRS's origin, whatever the items
        step = math.copysign(size[0], ref.transform.a), math.copysign(size[1], ref.transform.e)
        coarse = replace(ref, transform=Affine(step[0], 0.0, 0.0, 0.0, step[1], 0.0))
        _resampled_box(coarse, ref)  # checked too when it is not among the items kept
        ref = coarse
    # Read as they are: the files with the cube's pixels, which are those of the finest.
    stored = {k for k, e in aligned.items() if not resampled and _same_size(size, _size(e))}
    if cube is not None:  # a file between its pixels is resampled
        stored = {k for k in stored if _on_lattice(cube, aligned[k])}
    # (item index, asset) -> its box on that lattice.
    lattice = {k: (_lattice if k in stored else _resampled_box)(ref, e) for k, e in aligned.items()}
    assert ref.transform is not None and ref.crs is not None

    grid_crs, ref_wkt = ref.crs, ref.crs.to_wkt()
    t0 = ref.transform

    # How far around each reprojected entry the method takes pixels from it.
    reach = {
        (i, name): _reach(ref, entry) if methods[name] not in _POINT_METHODS else 0.0
        for i, rec in enumerate(records)
        for name, entry in rec.entries.items()
        if (i, name) not in lattice
    }

    def pixel_box(i: int, name: str) -> tuple[int, int, int, int] | None:
        """(row0, row1, col0, col1) of an item's asset on the lattice, None when unknown."""
        if (i, name) not in lattice:
            return _warped_box(ref, records[i].entries[name], reach[i, name])
        return lattice[i, name]

    def cube_bounds() -> tuple[float, float, float, float]:
        xs = sorted(t0.c + c * t0.a for c in (col0, col1))
        ys = sorted(t0.f + r * t0.e for r in (row0, row1))
        return xs[0], ys[0], xs[1], ys[1]

    if area is not None:
        xmin, ymin, xmax, ymax = warp.transform_bounds(area.crs_wkt, ref_wkt, *area.bounds)
        # Outward to whole pixels (rounded first, so an edge on a pixel boundary adds none).
        cols = sorted(((x - t0.c) / t0.a) for x in (xmin, xmax))
        rows = sorted(((y - t0.f) / t0.e) for y in (ymin, ymax))
        row0, row1 = math.floor(round(rows[0], 6)), math.ceil(round(rows[1], 6))
        col0, col1 = math.floor(round(cols[0], 6)), math.ceil(round(cols[1], 6))
        row1, col1 = max(row1, row0 + 1), max(col1, col0 + 1)
        if cube is not None and cube.shape is not None:
            (row1, col1), row0, col0 = cube.shape, 0, 0
        bounds = cube_bounds()
        past = _past_edge(grid_crs, bounds)

        def in_area(i: int, name: str) -> bool:
            entry = records[i].entries[name]
            if (i, name) not in lattice and (past or _past_edge(entry.crs, _extent(entry))):
                return True
            b = pixel_box(i, name)
            if b is not None and not (b[0] < row1 and b[1] > row0 and b[2] < col1 and b[3] > col0):
                return False
            return (i, name) in lattice or _meets(entry, grid_crs, bounds, reach[i, name])

        keep = [i for i in range(len(records)) if any(in_area(i, n) for n in names)]
        if not keep:
            raise NoDataInBounds("no item's pixels are in the geometry's bounds")
    else:
        keep = list(range(len(records)))
        boxes = []
        for i, name in ((i, n) for i in keep for n in names):
            box = pixel_box(i, name)
            if box is None:
                raise ValueError(
                    f"item {records[i].id!r} has no bounds in {grid_crs.to_string()} (it is too "
                    "large for it, or across its edge): pass geometry, the area the cube covers"
                )
            boxes.append(box)
        row0, row1 = min(b[0] for b in boxes), max(b[1] for b in boxes)
        col0, col1 = min(b[2] for b in boxes), max(b[3] for b in boxes)
        past = len(lattice) < len(boxes) and _past_edge(grid_crs, cube_bounds())
    keep.sort(key=lambda i: (records[i].time, records[i].id))
    transform = Affine(t0.a, 0.0, t0.c + col0 * t0.a, 0.0, t0.e, t0.f + row0 * t0.e)

    steps = [[k] for k in range(len(keep))]  # the items of each time step, as indices of `keep`
    if merge_days:
        x, y = t0.c + (col0 + col1) / 2 * t0.a, t0.f + (row0 + row1) / 2 * t0.e
        (lon,), _ = warp.transform(ref_wkt, "EPSG:4326", [x], [y])
        ahead = np.timedelta64(round(lon / 15 * 3600e9), "ns")  # the solar time there, from UTC
        days: dict[Any, list[int]] = {}
        for k, i in enumerate(keep):
            days.setdefault((records[i].time + ahead).astype("datetime64[D]"), []).append(k)
        steps = list(days.values())
    times = [records[keep[step[0]]].time for step in steps]
    ids = [",".join(records[keep[k]].id for k in step) for step in steps]
    shape = (len(steps), row1 - row0, col1 - col0)

    # One file per asset is opened for its type, nodata and tiles (a header read): the earliest
    # item's in the cube's CRS, when there is one.
    lead = {n: next((i for i in keep if (i, n) in lattice), keep[0]) for n in names}
    first = {n: records[i].entries[n] for n, i in lead.items()}
    _open_all_for_metadata(first)

    pools: list[_RasterPool] = []
    data_vars: dict[str, Any] = {}
    for name in names:
        src = first[name].source
        assert src is not None
        if src.count != 1:
            raise ValueError(
                f"asset {name!r} of item {first[name].item!r} has {src.count} bands: open_stac "
                "reads single-band assets"
            )
        dtype = np.dtype(src.dtypes[0])
        nodata0 = _nodata(first[name], dtype, src.nodata)
        fill = nodata0 if nodata0 is not None else 0
        decode: list[tuple[Any, float, float]] = []
        for i in keep:
            e = records[i].entries[name]
            nodata = _nodata(e, dtype, src.nodata)
            scale = e.scale if e.scale is not None else float(src.scales[0])
            offset = e.offset if e.offset is not None else float(src.offsets[0])
            decode.append((nodata, scale, offset) if mask_and_scale else (nodata, 1.0, 0.0))
        # Packed back into the native type only when one nodata, scale and offset fit every item;
        # otherwise (or without nodata for the NaNs) the floats are written.
        packed = masked and nodata0 is not None and len(set(decode)) == 1
        parts = []
        warps: list[dict[str, Any] | None] = []
        ratios: list[tuple[float, float] | None] = []
        repeats: list[tuple[int, int]] = []
        for i in keep:
            entry = records[i].entries[name]
            pool = (
                entry.source.pool
                if entry.source is not None
                else _RasterPool(_terrio_path(entry.href), retain=False)
            )
            pools.append(pool)
            # An item without a known box may be anywhere: each chunk's source window tells.
            box = None if past and (i, name) not in lattice else pixel_box(i, name)
            top, bottom, left, right = box or (row0, row1, col0, col1)
            parts.append((pool, top - row0, left - col0, bottom - top, right - left))
            # A sum counts every pixel: it takes none from an overview.
            choose = (resampled or cube is not None) and methods[name] != Resampling.sum
            ratios.append(_ratios(ref, entry) if choose else None)
            repeat = (1, 1) if (i, name) in stored else None
            nodata = _nodata(entry, dtype, src.nodata)
            # Nearest copies larger pixels, if missing ones have the cube's nodata or are masked.
            if (
                repeat is None
                and methods[name] == Resampling.nearest
                and (i, name) in lattice
                and (masked or nodata == nodata0)
            ):
                repeat = _repeats(ref, entry)
            repeats.append(repeat or (1, 1))
            if repeat is not None:
                warps.append(None)
                continue
            if dtype.name not in _WINDOW_TYPES:
                raise ValueError(
                    f"item {entry.item!r}, asset {name!r}: {dtype} pixels are not resampled"
                )
            assert entry.transform is not None and entry.shape is not None
            grid: dict[str, Any] = dict(
                src_size=(entry.shape[1], entry.shape[0]),
                src_transform=entry.transform.to_gdal(),
                src_crs=_crs_text(entry.crs),
                dst_crs=_crs_text(ref.crs),
                dst_transform=transform.to_gdal(),
                resampling=_WARP_NAMES[methods[name]],
                error_threshold=0.125,
                dtype=_gdal_typename(dtype.name),
                # As the pixels have it: a float32 one rounded, which the warp finds only if exact.
                src_nodata=(None if nodata is None else float(np.asarray(nodata).astype(dtype)),),
                # No valid pixel takes the nodata value the cube has, or is written with.
                dst_nodata=None if nodata0 is None or (masked and not packed) else float(nodata0),
                # Set here, not where the chunks are computed, as `.terrio.reproject` does.
                kernel_version=_terrio.gdal_compat(),
                grid_invariant=True,
                resolve_working_type=True,
            )
            warps.append(grid)

        # On the tiles of that first item, whose block size this is.
        first_row, _, first_col, _ = lattice.get((lead[name], name), (row0, row1, col0, col1))
        out_dtype = dtype
        if masked:
            out_dtype, fill = maybe_promote(dtype)
        # Sized for the blocks computed: a masked uint8 asset's are float32, 4 times larger.
        block = src.block_shapes[0]
        if (lead[name], name) in lattice:  # a tile of larger pixels covers more of the cube's
            width, height = _size(first[name])
            block = (
                round(block[0] * max(1.0, height / abs(t0.e))),
                round(block[1] * max(1.0, width / abs(t0.a))),
            )
        norm = _normalized_chunks(
            chunks, shape, out_dtype, block, (row0 - first_row, col0 - first_col)
        )
        encoding: dict[str, Any] = {}
        if packed:
            assert nodata0 is not None
            encoding["dtype"] = dtype
            encoding["_FillValue"] = dtype.type(nodata0)
            scale, offset = decode[0][1:]
            if scale != 1:
                encoding["scale_factor"] = scale
            if offset != 0:
                encoding["add_offset"] = offset
        # In a time step, the items in the cube's CRS come first.
        other = [(i, name) not in lattice for i in keep]
        order = [sorted(step, key=other.__getitem__) for step in steps]
        token = tokenize(
            order,
            merge_days,
            [p[0].path for p in parts],
            [p[1:] for p in parts],
            norm,
            masked,
            decode,
            str(out_dtype),
            fill,
            str(dtype),
            warps,
            ratios,
            repeats,
        )
        reader = _AssetReader(
            order,
            merge_days,
            parts,
            out_dtype,
            fill,
            dtype,
            masked,
            decode,
            warps,
            ratios,
            repeats,
            norm,
        )
        array = _cube_array(reader, f"open_stac-{name}-{token}", norm)
        if any(_is_remote(part[0].path) for part in parts):
            _READERS.add(reader)
            _follow_computations()
        attrs: dict[str, Any] = {}
        if nodata0 is not None and not masked:
            attrs["_FillValue"] = dtype.type(nodata0)
        title = (dicts[keep[0]]["assets"][name]).get("title")
        if title:
            attrs["long_name"] = title
        data_vars[name] = xarray.Variable(("time", "y", "x"), array, attrs, encoding)
    coords: dict[Any, Any] = {
        "time": ("time", np.array(times, dtype="datetime64[ns]")),
        "id": ("time", ids),
        **generate_spatial_coords(affine=transform, width=shape[2], height=shape[1]),
    }
    if like is not None:  # those of `like` to the last bit, for xarray to align them
        coords.update(x=("x", like_x, coords["x"].attrs), y=("y", like_y, coords["y"].attrs))
    ds = xarray.Dataset(data_vars, coords)
    ds.terrio.write_crs(ref.crs, inplace=True)
    ds.terrio.write_transform(transform, inplace=True)
    ds.set_close(partial(_close_all, pools))
    return ds
