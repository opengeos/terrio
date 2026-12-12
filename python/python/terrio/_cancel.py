"""Cooperative cancellation scopes and progress helpers for terrio and terrio.rio."""

from __future__ import annotations

import math
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from typing import Any

from terrio._terrio import CancelToken, _CancelScope
from terrio.errors import CancelledError, InvalidArgumentError

_CANCEL_STATE: ContextVar[_CancelScope | None] = ContextVar("_terrio_cancel_scope", default=None)


@contextmanager
def cancel_scope(
    token: CancelToken | None = None,
    *,
    timeout: float | None = None,
    deadline: float | None = None,
) -> Iterator[CancelToken]:
    """Sets a cooperative cancellation scope for the current execution context.

    Operations in `terrio` and `terrio.rio` (`WarpedVRT` reads, `reproject`, resampled
    `DatasetReader.read`, and `terrio.warp`) check the active scope across chunks and output rows
    and raise `terrio.errors.CancelledError` when a token is cancelled or a deadline expires.

    Because the scope is held in a `contextvars.ContextVar`, it propagates automatically into
    worker threads started with `asyncio.to_thread` or `contextvars.copy_context().run` without
    changing rasterio-compatible callers. Nested scopes compose: cancellation occurs if either
    the inner or an outer scope is cancelled or reaches its deadline, and exiting restores the
    enclosing scope.

    Args:
        token: A `CancelToken` that another thread can cancel at any time. If omitted, a new
            token is created and yielded.
        timeout: Relative time limit in seconds from entering the scope (monotonic clock).
            Mutually exclusive with `deadline`.
        deadline: Absolute monotonic timestamp (`time.monotonic()`) after which operations
            cancel. Mutually exclusive with `timeout`.

    Yields:
        CancelToken: The token for this scope (the supplied `token` or a newly created one).

    Raises:
        TypeError: If `token` is not a `CancelToken` or `timeout`/`deadline` is not a real number.
        InvalidArgumentError: If both `timeout` and `deadline` are given, if `timeout` is
            negative or non-finite, or if `deadline` is non-finite.
    """
    if token is not None and not isinstance(token, CancelToken):
        raise TypeError(f"token must be a CancelToken, not {type(token).__name__}")
    if timeout is not None and deadline is not None:
        raise InvalidArgumentError("timeout and deadline cannot both be set")
    timeout_f: float | None = None
    deadline_f: float | None = None
    if timeout is not None:
        if isinstance(timeout, bool) or not isinstance(timeout, (int, float)):
            raise TypeError(f"timeout must be a real number, not {type(timeout).__name__}")
        timeout_f = float(timeout)
        if not math.isfinite(timeout_f) or timeout_f < 0.0:
            raise InvalidArgumentError("timeout must be a finite non-negative number")
    elif deadline is not None:
        if isinstance(deadline, bool) or not isinstance(deadline, (int, float)):
            raise TypeError(f"deadline must be a real number, not {type(deadline).__name__}")
        deadline_f = float(deadline)
        if not math.isfinite(deadline_f):
            raise InvalidArgumentError("deadline must be a finite number")

    own_token = CancelToken() if token is None else token
    parent = _CANCEL_STATE.get()
    scope = _CancelScope(own_token, timeout_f, deadline_f, parent)
    reset = _CANCEL_STATE.set(scope)
    try:
        yield own_token
    finally:
        _CANCEL_STATE.reset(reset)


def _check_cancelled() -> None:
    """Raises `CancelledError` when the active cancellation scope is cancelled or expired."""
    scope = _CANCEL_STATE.get()
    if scope is not None and scope.is_cancelled():
        raise CancelledError("the operation was cancelled")


def _validate_progress(progress: Any) -> Callable[[float], Any] | None:
    """Validates an optional progress callback."""
    if progress is None:
        return None
    if not callable(progress):
        raise TypeError(f"progress must be callable, not {type(progress).__name__}")
    return progress


class _ProgressTracker:
    """Tracks monotonic `[0.0, 1.0]` progress and maps sub-region updates for `RegionWarp`."""

    __slots__ = ("_callback", "_last", "_started")

    def __init__(self, callback: Callable[[float], Any]) -> None:
        self._callback = callback
        self._last = 0.0
        self._started = False

    def _invoke(self, fraction: float) -> bool:
        fraction = max(0.0, min(1.0, float(fraction)))
        if self._started and fraction < self._last:
            fraction = self._last
        self._last = fraction
        self._started = True
        result = self._callback(fraction)
        return result is None or bool(result)

    def report(self, fraction: float) -> None:
        """Reports `fraction` (monotonic in `[0.0, 1.0]`), raising `CancelledError` on cancel."""
        _check_cancelled()
        if not self._invoke(fraction):
            raise CancelledError("the operation was cancelled")
        _check_cancelled()

    def report_intermediate(self, fraction: float) -> None:
        """Reports an intermediate fraction strictly below `1.0`."""
        if fraction >= 1.0:
            fraction = math.nextafter(1.0, 0.0)
        self.report(fraction)

    def sub_callback(self, start: float, end: float) -> Callable[[float], bool]:
        """Builds a callback mapping a sub-operation's `[0.0, 1.0]` progress into `[start, end]`."""
        span = max(0.0, end - start)

        def _cb(local: float) -> bool:
            frac = start + span * max(0.0, min(1.0, float(local)))
            if frac >= 1.0:
                frac = math.nextafter(1.0, 0.0)
            if not self._invoke(frac):
                return False
            scope = _CANCEL_STATE.get()
            return scope is None or not scope.is_cancelled()

        return _cb


__all__ = ["CancelToken", "cancel_scope"]
