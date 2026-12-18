# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Write the same rasters as GeoZarr multiscale pyramids with terrio and its peers, and compare them.

Each writer converts one plain Zarr v3 store (a real Copernicus DEM mosaic, or four Sentinel-2 L2A
bands) into a pyramid, in a fresh process, with the same chunk shape, codec (Blosc with Zstandard
level 3), resampling and level count where it allows them. The report gives wall time, CPU time and
peak memory of the whole process tree, store size and object count, and, once per writer and case,
what the store holds: the layout, the base level against the input value for value, every overview
against its own level above resampled here, and a read of the base and the coarsest level by terrio,
GDAL and xarray.

    python scripts/benchmark_geozarr_pyramids.py fixtures --dir DIR --case dem --size 16384
    python scripts/benchmark_geozarr_pyramids.py run --dir DIR --case dem --size 16384 --rounds 8
    python scripts/benchmark_geozarr_pyramids.py report DIR/results.jsonl

Writers (a missing one is skipped with the reason, never an error):

    terrio          `terrio convert` to Zarr v3 with GEOREFERENCING_CONVENTION=SPATIAL_PROJ and the
                    levels as OVERVIEW_LEVELS (GDAL's `ovr_<N>x` layout); `terrio-shard` with
                    SHARD_SIZE=4096; `terrio-levels` with MULTISCALES_LAYOUT=LEVEL_GROUPS (every
                    level in its own group, the layout of terrazarr and eopf-geozarr); `terrio-base`
                    without overviews, which gives the cost of the levels as a difference of medians
    gdal            `gdal_translate -of Zarr`, then `gdaladdo` (the two phases timed apart)
    terrazarr       `terrazarr` command line (Dask worker processes); `terrazarr-shard` with --sharding
    topozarr        topozarr's `create_pyramid`; `topozarr-shard` with chunks_per_shard
    eopf-geozarr    `create_geozarr_dataset`, the generic path of eopf-geozarr's converter
    xarray-base     `Dataset.to_zarr` of the base level alone (a reference for what a plain write costs)

Needs NumPy and zarr-python 3 for the checks, GDAL's command-line tools (`--gdal-bin DIR` or the
PATH; GDAL's Zarr driver and `gdaladdo`) and terrio's command-line binary (`--terrio`, or
TERRIO_BIN, or target/release/terrio). The peers and xarray are imported in the interpreter given by
`--python` (default: this one); a writer whose package is missing is skipped. `fixtures` also needs
rioxarray. Linux only: memory is the sum of the proportional set size (Pss) of the process tree,
sampled every 0.1 s, so a peak shorter than that can be missed, and memory shared by worker
processes is counted once. `--memory-limit 12G` runs each writer in a systemd scope with that cap
(`systemd-run --user`): a writer that reaches it is reported as such, not retried.

Data and results stay in --dir, out of the repository. docs/benchmarks.md describes the method.
"""

from __future__ import annotations

import argparse
import concurrent.futures as cf
import functools
import itertools
import json
import math
import os
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import warnings
from pathlib import Path

import numpy as np

HERE = Path(__file__).resolve().parent
DEM_URL = "https://copernicus-dem-30m.s3.amazonaws.com/Copernicus_DSM_COG_10_{n}_00_{e}_00_DEM/Copernicus_DSM_COG_10_{n}_00_{e}_00_DEM.tif"
# One Sentinel-2 L2A scene (tile 31TCJ, 12 August 2025, 235 MB a band) from Earth Search's public bucket.
S2_URL = "https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/31/T/CJ/2025/8/S2C_31TCJ_20250812_0_L2A/{band}.tif"
S2_BANDS = ["B02", "B03", "B04", "B08"]
DEM_TILE = 3600  # pixels of a Copernicus DEM 30 m tile below 50 degrees of latitude
DEM_LAT0, DEM_LON0 = 48, 6  # the mosaic starts at the north-west corner of tile N48 E006
INPUT_CHUNK = 1024
CHUNK = 512  # the chunk every writer is asked for
SHARD = 4096
MIN_LEVEL = 256  # the coarsest level is the last one with a side of at least this many pixels
CASES = ("dem", "s2")
DEFAULT_SIZE = {"dem": 16384, "s2": 10980}  # a Sentinel-2 10 m band has 10980 pixels a side
WRITERS = (
    "terrio", "terrio-shard", "terrio-levels", "terrio-base", "gdal", "terrazarr", "terrazarr-shard",
    "topozarr", "topozarr-shard", "eopf-geozarr", "xarray-base",
)
WINDOW = 2048  # side of the window read back from the base level


# =============================================================================================
# Pure helpers: level list, order, summary, store layout, reference resampling.


def level_factors(shape: tuple[int, int], min_side: int = MIN_LEVEL) -> list[int]:
    """The decimation factors of a pyramid: 2, 4, 8... while the larger side stays at least `min_side`.

    Args:
        shape: The raster's rows and columns.
        min_side: The smallest larger side a level may have.

    Returns:
        The factors, without the base level's 1.
    """
    out = []
    while math.ceil(max(shape) / 2 ** (len(out) + 1)) >= min_side:
        out.append(2 ** (len(out) + 1))
    return out


def turned(items: list[str], i: int) -> list[str]:
    """The items in the order of round `i`: the list rotated by `i`, so each goes first in turn.

    Args:
        items: The writers.
        i: The round, from 0.

    Returns:
        The rotated list.
    """
    k = i % len(items) if items else 0
    return items[k:] + items[:k]


SETUP = ("size", "dtype", "threads", "resampling")  # what a run's rows share; runs of different setups are never merged


def setup_of(row: dict) -> tuple:
    """The setup of a row of `run`: raster size, DEM type, threads and resampling.

    Args:
        row: A row of `run`; rows of older files lack these fields and give None for them.

    Returns:
        The values, in the order of `SETUP`.
    """
    return tuple(row.get(k) for k in SETUP)


def setup_fields(case: "Case", args: argparse.Namespace) -> dict:
    """The `SETUP` fields of a case's rows.

    Args:
        case: The input; its type is the stored one (UInt16 for Sentinel-2), not `--dtype`, which is the DEM's.
        args: The parsed command line.

    Returns:
        `size`, `dtype`, `threads` and `resampling`.
    """
    return {"size": case.shape[-1], "dtype": case.dtype, "threads": args.threads, "resampling": args.resampling}


def summarize(rows: list[dict]) -> list[dict]:
    """Medians of the timed rows of each case, setup and writer, in the order the writers first appear.

    Args:
        rows: Rows of `run`: `kind` "run" with `case`, `writer`, `wall_s`, `cpu_s`, `peak_mib`,
            `size_mib`, `objects`, `rc`.

    Returns:
        One dict a case, setup and writer (`setup`: see `setup_of`): `n` runs that ended well, `failed` runs, medians and range of
        the wall time, medians of CPU, peak memory, size and objects.
    """
    groups: dict[tuple, list[dict]] = {}
    for r in rows:
        if r.get("kind") == "run":
            groups.setdefault((r["case"], setup_of(r), r["writer"]), []).append(r)
    out = []
    for (case, setup, writer), g in groups.items():
        ok = [r for r in g if r["rc"] == 0]
        bad = [r for r in g if r["rc"] != 0]
        d = {"case": case, "setup": setup, "writer": writer, "n": len(ok), "failed": len(bad), "error": bad[-1].get("error", "") if bad else ""}
        if ok:
            walls = [r["wall_s"] for r in ok]
            d |= {"wall_s": statistics.median(walls), "wall_min": min(walls), "wall_max": max(walls)}
            for k in ("cpu_s", "peak_mib", "size_mib", "objects"):
                d[k] = statistics.median(r[k] for r in ok)
            if "phase_s" in ok[0]:
                d["phase_s"] = [statistics.median(r["phase_s"][i] for r in ok) for i in range(len(ok[0]["phase_s"]))]
        out.append(d)
    return out


def print_report(rows: list[dict], file=None) -> None:
    """Print the timings of `summarize` and the checks of each store as tables.

    Args:
        rows: Rows of `run`, as `summarize` takes them, with the `kind` "check" rows.
        file: Where to print, standard output by default.
    """
    out = file or sys.stdout
    for e in (r for r in rows if r.get("kind") == "env"):
        print("versions: " + ", ".join(f"{k} {v}" for k, v in e.items() if k != "kind"), file=out)
    for case, setup in dict.fromkeys((r["case"], setup_of(r)) for r in rows if "case" in r):
        s = [d for d in summarize(rows) if d["case"] == case and d["setup"] == setup]
        label = ", ".join(f"{k} {v}" for k, v in zip(SETUP, setup, strict=True) if v is not None)
        best = {}
        for d in s:
            if d["n"] and not d["writer"].endswith("-base"):
                g = d["writer"].endswith("-shard")
                best[g] = min(best.get(g, d["wall_s"]), d["wall_s"])
        print(f"\n{case}{f' ({label})' if label else ''}: medians of fresh runs, order turned each round\n", file=out)
        print("| writer | runs | wall s (min-max) | vs best of its kind | CPU s | peak MiB | size MiB | objects |", file=out)
        print("|---|---|---|---|---|---|---|---|", file=out)
        for d in s:
            if not d["n"]:
                print(f"| {d['writer']} | 0 of {d['failed']} | {d['error'][:80]} | | | | | |", file=out)
                continue
            ratio = "" if d["writer"].endswith("-base") else f"{d['wall_s'] / best[d['writer'].endswith('-shard')]:.2f}"
            ph = " (" + " + ".join(f"{p:.1f}" for p in d["phase_s"]) + ")" if len(d.get("phase_s", [])) > 1 else ""
            print(f"| {d['writer']} | {d['n']}{'+' + str(d['failed']) + ' failed' if d['failed'] else ''} | {d['wall_s']:.2f}{ph} ({d['wall_min']:.2f}-{d['wall_max']:.2f}) | {ratio} | "
                  f"{d['cpu_s']:.1f} | {d['peak_mib']:.0f} | {d['size_mib']:.0f} | {d['objects']:.0f} |", file=out)
        base = {d["writer"]: d for d in s if d["n"]}
        if "terrio" in base and "terrio-base" in base:
            print(f"\nterrio's levels, as a difference of medians: {base['terrio']['wall_s'] - base['terrio-base']['wall_s']:.2f} s", file=out)
        checks = [r for r in rows if r.get("kind") == "check" and r["case"] == case and setup_of(r) == setup]
        if checks:
            print("\n| writer | levels | chunk | shard | codec | base level | overviews against the level above | readers | attributes |", file=out)
            print("|---|---|---|---|---|---|---|---|---|", file=out)
            for c in checks:
                print(f"| {c['writer']} | {c.get('levels', '')} | {c.get('chunk', '')} | {c.get('shard', '')} | {c.get('codec', '')} | {c.get('base', '')} | "
                      f"{c.get('overviews', '')} | {c.get('readers', '')} | {c.get('attrs', '')} |", file=out)


def read_nodes(root: Path) -> tuple[list[dict], list[dict]]:
    """The arrays and groups of a Zarr v3 store, found by walking its `zarr.json` files.

    Args:
        root: The store's directory.

    Returns:
        The arrays (`path`, `shape`, `dtype`, `chunk`, `shard`, `codec`, `dims`, `fill`, `attrs`) and the groups (`path`, `attrs`),
        paths relative to the store, `""` for its root.
    """
    arrays, groups = [], []
    for meta in sorted(root.rglob("zarr.json")):
        d = json.loads(meta.read_text())
        rel = meta.parent.relative_to(root).as_posix()
        rel = "" if rel == "." else rel
        if d.get("node_type") == "group":
            groups.append({"path": rel, "attrs": d.get("attributes", {})})
            continue
        codecs = d.get("codecs", [])
        chunk = d["chunk_grid"]["configuration"]["chunk_shape"]
        shard = None
        for c in codecs:
            if c["name"] == "sharding_indexed":
                shard, chunk, codecs = chunk, c["configuration"]["chunk_shape"], c["configuration"]["codecs"]
                break
        arrays.append({"path": rel, "shape": d["shape"], "dtype": d["data_type"], "chunk": chunk, "shard": shard, "codec": codec_name(codecs),
                       "dims": d.get("dimension_names"), "fill": d.get("fill_value"), "attrs": d.get("attributes", {})})
    return arrays, groups


def codec_name(codecs: list[dict]) -> str:
    """A short name for an array's codec chain, such as `blosc(zstd,3,shuffle)`.

    Args:
        codecs: The `codecs` of a `zarr.json`, without the array-to-bytes codec.

    Returns:
        The names of the compressing codecs, with their level when they have one.
    """
    names = []
    for c in codecs:
        cfg = c.get("configuration", {})
        if c["name"] == "blosc":
            names.append(f"blosc({cfg.get('cname')},{cfg.get('clevel')},{cfg.get('shuffle')})")
        elif c["name"] in ("zstd", "gzip"):
            names.append(f"{c['name']}({cfg.get('level')})")
        elif c["name"] not in ("bytes", "crc32c", "transpose"):
            names.append(c["name"])
    return "+".join(names) or "none"


def pyramid_levels(arrays: list[dict], ndim: int) -> list[dict]:
    """The levels of a store: its arrays of `ndim` dimensions or more, the largest first.

    Args:
        arrays: Arrays from `read_nodes`.
        ndim: The input array's number of dimensions.

    Returns:
        The arrays, the base level first. Coordinate and grid-mapping arrays are not levels.
    """
    levels = [a for a in arrays if len(a["shape"]) >= ndim]
    return sorted(levels, key=lambda a: -math.prod(a["shape"][-2:]))


def geometry_problems(shapes: list[list[int]], expected: int) -> list[str]:
    """Where a store's levels are not the halving chain asked for.

    Args:
        shapes: The rows and columns of each level, the base first.
        expected: The number of levels asked for (the base included).

    Returns:
        What is wrong: a missing or extra level, a level that is not half of the one above (rounded up or down, as the writers do).
    """
    out = [f"{len(shapes)} levels, {expected} asked for"] if len(shapes) != expected else []
    for i, (a, b) in enumerate(zip(shapes, shapes[1:], strict=False), 1):
        if not all(d in (s // 2, -(-s // 2)) for s, d in zip(a, b, strict=True)):
            out.append(f"level {i} is {b[1]}x{b[0]}, not half of {a[1]}x{a[0]}")
    return out


def attribute_summary(arrays: list[dict], groups: list[dict]) -> str:
    """Which GeoZarr conventions a store's attributes carry.

    Args:
        arrays: Arrays from `read_nodes`.
        groups: Groups from `read_nodes`.

    Returns:
        A short text listing `multiscales`, `proj:`, `spatial:`, `zarr_conventions` and `spatial_ref`, or `none`.
    """
    text = json.dumps([g["attrs"] for g in groups] + [a["attrs"] for a in arrays])
    found = [k for k in ("multiscales", "proj:", "spatial:", "zarr_conventions", "grid_mapping", "crs_wkt") if k in text]
    return ", ".join(found) or "none"


def _step(src: int, dst: int) -> float:
    """The input samples under one output sample: 2, or `src / dst` when a writer rounds an odd size up.

    Args:
        src: The samples of the level above.
        dst: The samples of the overview.

    Returns:
        The step.
    """
    return 2.0 if src in (2 * dst, 2 * dst + 1) else src / dst


def axis_weights(src: int, dst: int) -> tuple[np.ndarray, np.ndarray]:
    """The area weights that shrink `src` samples to `dst`, as GDAL's average does, as a band.

    An output sample covers `src / dst` input samples and takes each in proportion to its overlap, so it
    reads at most `ceil(src / dst) + 1` of them from `start`. When `dst` is half of `src` (rounded down: the
    writers that drop the odd last row and column) the windows are the aligned pairs and the odd last sample is left out.

    Args:
        src: The samples of the level above.
        dst: The samples of the overview.

    Returns:
        The first input sample of each output sample, and a `(dst, k)` array of the weights of the `k` samples from there (each row sums to 1).
    """
    step = _step(src, dst)
    k = math.ceil(step) + 1
    start = np.minimum((np.arange(dst) * step).astype(int), src - 1)
    j = start[:, None] + np.arange(k)
    lo = (np.arange(dst) * step)[:, None]
    hi = np.minimum(lo + step, src)
    w = np.clip(np.minimum(j + 1, hi) - np.maximum(j, lo), 0, None) * (j < src)
    return start, w / w.sum(axis=1, keepdims=True)


def _reduce(a: np.ndarray, start: np.ndarray, w: np.ndarray, axis: int) -> np.ndarray:
    """Weighted sums of the samples under each output sample, along one axis.

    Args:
        a: The values.
        start: The first sample of each output sample, from `axis_weights`.
        w: The weights, from `axis_weights`.
        axis: The axis to shrink (0 or 1 of a 2-D array).

    Returns:
        The array with that axis shrunk to `len(start)`.
    """
    shape = [1, 1]
    shape[axis] = -1
    out = 0.0
    for k in range(w.shape[1]):
        out = out + np.take(a, np.minimum(start + k, a.shape[axis] - 1), axis=axis) * w[:, k].reshape(shape)
    return out


def reference_level(prev: np.ndarray, shape: tuple[int, int], method: str, nodata: float | None) -> np.ndarray:
    """The overview a 2x resampling of the level above should hold, as a reference for a writer's (a strip at a time).

    `average` is the mean of the valid pixels under each output pixel, weighted by the area each input
    pixel covers (`axis_weights`), rounded to the nearest for integers, and nodata (0 without one) where
    none is valid (0 for integers without one, NaN for floats). `nearest` gives the pixel at the top left of each
    2x2 window and `nearest_br` the one at the bottom right; where a writer rounds an odd size up, the pixel
    `floor(0.5 + i * src / dst)` of the level above, and the one after it for `nearest_br`, as GDAL and terrio take it.

    Args:
        prev: The level above, `(..., rows, columns)`.
        shape: The overview's rows and columns.
        method: `average`, `nearest` or `nearest_br`.
        nodata: The nodata value, or None.

    Returns:
        The reference, of the overview's shape and `prev`'s dtype.
    """
    rows, cols = shape
    out = np.empty((*prev.shape[:-2], rows, cols), prev.dtype)
    if method in ("nearest", "nearest_br"):
        step = 1 if method == "nearest_br" else 0
        ri = np.minimum(np.floor(0.5 + np.arange(rows) * _step(prev.shape[-2], rows)).astype(int) + step, prev.shape[-2] - 1)
        ci = np.minimum(np.floor(0.5 + np.arange(cols) * _step(prev.shape[-1], cols)).astype(int) + step, prev.shape[-1] - 1)
        return prev[..., ri, :][..., :, ci]
    is_int = np.issubdtype(prev.dtype, np.integer)
    rs, rw = axis_weights(prev.shape[-2], rows)
    cs, cw = axis_weights(prev.shape[-1], cols)
    fill = 0 if (is_int and nodata is None) else nodata if nodata is not None else np.nan
    for band in np.ndindex(prev.shape[:-2]):
        for r0 in range(0, rows, 256):
            r1 = min(r0 + 256, rows)
            lo, hi = rs[r0], min(rs[r1 - 1] + rw.shape[1], prev.shape[-2])
            a = prev[band][lo:hi].astype(np.float64)
            valid = ~np.isnan(a) if nodata is None else ~(np.isnan(a) | (a == nodata))
            r_start, r_w = rs[r0:r1] - lo, rw[r0:r1]
            num = _reduce(_reduce(np.where(valid, a, 0.0), r_start, r_w, 0), cs, cw, 1)
            den = _reduce(_reduce(valid.astype(np.float64), r_start, r_w, 0), cs, cw, 1)
            with np.errstate(all="ignore"):
                m = num / den
            m = np.where(den > 1e-9, np.rint(m) if is_int else m, fill)
            out[band][r0:r1] = m.astype(prev.dtype)
    return out


def compare(got: np.ndarray, want: np.ndarray, tol: float, strip: int = 256) -> dict:
    """How two arrays differ, counted a strip of rows at a time so that no full-size temporary is made.

    Args:
        got: What a writer stored.
        want: The reference.
        tol: The difference that still counts as the same value (1 for integer means, a relative 1e-5 for floats).
        strip: Rows compared at once.

    Returns:
        `shape_ok`, `equal` (the fraction of identical values), `within` (the fraction within the
        tolerance) and `max_abs` (the largest difference).
    """
    if got.shape != want.shape:
        return {"shape_ok": False, "equal": 0.0, "within": 0.0, "max_abs": None}
    relative = np.issubdtype(want.dtype, np.floating)
    n = same_n = within_n = 0
    max_abs = 0.0
    for r0 in range(0, got.shape[-2], strip):
        g = got[..., r0:r0 + strip, :].astype(np.float64)
        w = want[..., r0:r0 + strip, :].astype(np.float64)
        same = (g == w) | (np.isnan(g) & np.isnan(w))
        diff = np.abs(g - w)
        scale = np.maximum(np.abs(w), 1.0) if relative else 1.0
        n += same.size
        same_n += int(same.sum())
        within_n += int((same | (diff <= tol * scale)).sum())
        finite = diff[~np.isnan(diff)]
        if finite.size:
            max_abs = max(max_abs, float(finite.max()))
    return {"shape_ok": True, "equal": same_n / n, "within": within_n / n, "max_abs": max_abs}


# =============================================================================================
# Running a command: wall time, CPU and the memory of its whole process tree.


def _children_pss(root: int) -> int:
    """The proportional set size, in bytes, of a process and its descendants.

    Args:
        root: The process id.

    Returns:
        The sum of `Pss` from each process's `smaps_rollup`, 0 for one that ended.
    """
    parent = {}
    for p in Path("/proc").iterdir():
        if p.name.isdigit():
            try:
                parent[int(p.name)] = int((p / "stat").read_text().rpartition(")")[2].split()[1])
            except (OSError, ValueError, IndexError):
                pass
    tree, todo = {root}, [root]
    while todo:
        cur = todo.pop()
        for pid, ppid in parent.items():
            if ppid == cur and pid not in tree:
                tree.add(pid)
                todo.append(pid)
    total = 0
    for pid in tree:
        try:
            for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
                if line.startswith("Pss:"):
                    total += int(line.split()[1]) * 1024
                    break
        except OSError:
            pass
    return total


_RUNS = itertools.count()


@functools.cache
def no_expansion() -> list[str]:
    """The option that stops `systemd-run` changing `$` in the command's arguments (systemd 254 and later).

    Returns:
        `--expand-environment=no`, or nothing, with a warning, when this systemd does not know it.
    """
    try:
        help_text = subprocess.run(["systemd-run", "--help"], capture_output=True, text=True).stdout
    except OSError:
        return []
    if "--expand-environment" in help_text:
        return ["--expand-environment=no"]
    print("warning: this systemd-run (older than 254) expands `$` in arguments: a path with `$` is changed under --memory-limit", file=sys.stderr)
    return []


def run_tree(cmd: list[str], env: dict, cpus: str | None, memory_limit: str | None) -> dict:
    """Run a command to its end and measure it.

    Args:
        cmd: The command and its arguments.
        env: Extra environment variables.
        cpus: A CPU list for `taskset`, such as `0-3`; None leaves the command unpinned.
        memory_limit: A cap for the whole tree, such as `12G`, enforced by a systemd scope; None for none.

    Returns:
        `wall_s`, `cpu_s` (user and system time of the command and the children it waited for), `peak_bytes`
        (the largest sum of Pss of the tree), `rc` (127 when the program cannot start), `stderr`'s end and `oom_killed`
        (the journal says the kernel killed the scope's process for its memory cap).
    """
    unit = f"geozarr_bench_{os.getpid()}_{next(_RUNS)}"
    full = list(cmd)
    if cpus:
        full = ["taskset", "-c", cpus, *full]
    if memory_limit:
        full = ["systemd-run", "--user", "--scope", "-q", f"--unit={unit}", *no_expansion(), "-p", f"MemoryMax={memory_limit}", "-p", "MemorySwapMax=0", "--", *full]
    t0, c0 = time.perf_counter(), os.times()
    fd, name = tempfile.mkstemp(prefix="geozarr_bench_", suffix=".log")
    log = Path(name)
    end, done, peak = [], threading.Event(), 0
    try:
        with os.fdopen(fd, "w") as f:
            p = subprocess.Popen(full, env={**os.environ, **env}, stdout=f, stderr=subprocess.STDOUT)

            def wait() -> None:
                p.wait()
                end.append(time.perf_counter())  # the time the process ended, not the next sample
                done.set()

            threading.Thread(target=wait, daemon=True).start()
            while not done.wait(0.1):
                peak = max(peak, _children_pss(p.pid))
    except OSError as e:  # a program that cannot start (taskset, systemd-run, the writer): a failed run, not the end of the benchmark
        log.unlink(missing_ok=True)
        return {"wall_s": 0.0, "cpu_s": 0.0, "peak_bytes": 0, "rc": 127, "stderr": f"{full[0]}: {e}", "oom_killed": False}
    wall, c1 = end[0] - t0, os.times()
    tail = log.read_text(errors="replace")[-600:]
    log.unlink(missing_ok=True)
    cpu = c1.children_user + c1.children_system - c0.children_user - c0.children_system
    return {"wall_s": wall, "cpu_s": cpu, "peak_bytes": peak, "rc": p.returncode, "stderr": tail, "oom_killed": bool(memory_limit) and p.returncode in (-9, 137) and oom_killed(unit + ".scope")}


OOM_LINES = ("killed by the OOM killer", "OOM killer killed", "result 'oom-kill'")  # systemd 257 and 262 word it differently


def oom_in_journal(text: str) -> bool:
    """Whether a unit's journal says the kernel killed it for its memory cap.

    Args:
        text: The unit's journal lines.

    Returns:
        True when a line of any systemd wording reports an OOM kill.
    """
    return any(m in text for m in OOM_LINES)


def oom_killed(unit: str) -> bool:
    """Whether systemd's journal says the kernel killed a process of a scope for its memory cap.

    The scope's `memory.events` goes with the scope when it ends, so the journal's line is what is left to read.

    Args:
        unit: The scope's name, such as `geozarr_bench_12_3.scope`.

    Returns:
        True when the journal holds an OOM kill line (`oom_in_journal`) for the unit; False when it does not or cannot be read.
    """
    for _ in range(10):  # the journal can be a moment behind the exit
        try:
            r = subprocess.run(["journalctl", "--user", "-u", unit, "--no-pager", "-o", "cat"], capture_output=True, text=True, timeout=10)
        except (OSError, subprocess.TimeoutExpired):
            return False
        if oom_in_journal(r.stdout):
            return True
        time.sleep(0.1)
    return False


def store_stats(path: Path) -> tuple[float, int]:
    """The size and the object count of a store.

    Args:
        path: The store's directory.

    Returns:
        The total size of its files in MiB, and the number of files.
    """
    files = [f for f in path.rglob("*") if f.is_file()]
    return sum(f.stat().st_size for f in files) / 2**20, len(files)


# =============================================================================================
# Inputs.


def fetch(url: str, dest: Path) -> bool:
    """Download a file once, to `dest`.

    Args:
        url: The address.
        dest: Where to keep it; an existing file is kept.

    Returns:
        False when the server has no such object (a tile over the sea), else True.
    """
    if dest.exists():
        return True
    tmp = dest.with_suffix(".part")
    try:
        with urllib.request.urlopen(url, timeout=120) as r, open(tmp, "wb") as f:
            shutil.copyfileobj(r, f, 1 << 20)
    except urllib.error.HTTPError as e:
        if e.code in (403, 404):
            return False
        raise
    tmp.rename(dest)
    return True


def gdal_tool(name: str, gdal_bin: str | None) -> str:
    """The path of one of GDAL's programs.

    Args:
        name: The program, such as `gdal_translate`.
        gdal_bin: A directory holding GDAL's programs, or None for the PATH.

    Returns:
        The program's path.
    """
    found = shutil.which(name, path=gdal_bin) if gdal_bin else shutil.which(name)
    if not found:
        raise FileNotFoundError(f"{name} not found: put GDAL's programs on the PATH or give --gdal-bin")
    return found


def case_size(case: str, size: int | None) -> int:
    """The side of a case's raster: the case's default, or `--size` (at most 10980 for Sentinel-2).

    Args:
        case: `dem` or `s2`.
        size: `--size`, or None for the case's default.

    Returns:
        The side in pixels.
    """
    if size is None:
        return DEFAULT_SIZE[case]
    if case == "s2" and size > DEFAULT_SIZE["s2"]:
        print(f"s2: --size {size} is more than a Sentinel-2 band holds, using {DEFAULT_SIZE['s2']}")
        return DEFAULT_SIZE["s2"]
    return size


def input_name(case: str, size: int, dtype: str) -> str:
    """The directory name of a case's input store.

    Args:
        case: `dem` or `s2`.
        size: The side in pixels.
        dtype: `float32` or `float64` for the DEM, ignored for Sentinel-2 (UInt16).

    Returns:
        The store's name inside --dir.
    """
    return f"{case}_{size}_{dtype if case == 'dem' else 'uint16'}.zarr"


def fetch_s2_bands(downloads: Path) -> list[Path]:
    """Download the Sentinel-2 bands, all of them or none.

    Args:
        downloads: Where the downloads are kept.

    Returns:
        The band files, in the order of `S2_BANDS`. A band the server does not have stops the program, naming it:
        a stack with fewer bands would be another input.
    """
    paths = [downloads / f"s2_{b}.tif" for b in S2_BANDS]
    with cf.ThreadPoolExecutor(4) as ex:
        got = list(ex.map(lambda bp: fetch(S2_URL.format(band=bp[0]), bp[1]), zip(S2_BANDS, paths, strict=True)))
    gone = [S2_URL.format(band=b) for b, ok in zip(S2_BANDS, got, strict=True) if not ok]
    if gone:
        sys.exit("Sentinel-2 bands not found (403 or 404), no fixture written: " + ", ".join(gone))
    return paths


def make_fixtures(args: argparse.Namespace) -> None:
    """Download the public data and write each case's input store.

    Args:
        args: The parsed command line.
    """
    import rioxarray
    from zarr.codecs import ZstdCodec

    d = Path(args.dir)
    (d / "downloads").mkdir(parents=True, exist_ok=True)
    try:
        translate, buildvrt = gdal_tool("gdal_translate", args.gdal_bin), gdal_tool("gdalbuildvrt", args.gdal_bin)
    except FileNotFoundError as e:
        sys.exit(str(e))
    for case in args.case:
        size = case_size(case, args.size)
        store = d / input_name(case, size, args.dtype)
        if store.exists():
            print(f"{store} exists")
            continue
        tif = d / "downloads" / f"{case}_{size}_{args.dtype}.tif"
        if case == "dem":
            n = math.ceil(size / DEM_TILE)
            jobs = {}
            for i in range(n):
                for j in range(n):
                    name = f"N{DEM_LAT0 - i}_00_E{DEM_LON0 + j:03d}_00"
                    jobs[d / "downloads" / f"dem_{name}.tif"] = DEM_URL.format(n=f"N{DEM_LAT0 - i}", e=f"E{DEM_LON0 + j:03d}")
            with cf.ThreadPoolExecutor(6) as ex:
                got = list(ex.map(lambda kv: fetch(kv[1], kv[0]), jobs.items()))
            have = [p for p, ok in zip(jobs, got, strict=True) if ok]
            missing = [u for (p, u), ok in zip(jobs.items(), got, strict=True) if not ok]
            print(f"{len(have)} of {len(jobs)} DEM tiles; {len(missing)} answered 403 or 404 and stay 0 in the mosaic (open sea has no tile, but a changed URL would look the same):")
            for u in missing:
                print(f"  {u}")
            vrt = d / "downloads" / f"dem_{size}.vrt"
            subprocess.run([buildvrt, "-q", str(vrt), *map(str, have)], check=True)
            ot = ["-ot", "Float64"] if args.dtype == "float64" else []
        else:
            paths = fetch_s2_bands(d / "downloads")
            vrt = d / "downloads" / "s2_stack.vrt"
            subprocess.run([buildvrt, "-q", "-separate", str(vrt), *map(str, paths)], check=True)
            ot = []
        subprocess.run([translate, "-q", "-srcwin", "0", "0", str(size), str(size), *ot, "-of", "GTiff", "-co", "TILED=YES", "-co", "COMPRESS=ZSTD", "-co", "BIGTIFF=YES", str(vrt), str(tif)], check=True)
        da = rioxarray.open_rasterio(tif, chunks={"band": 1, "y": INPUT_CHUNK, "x": INPUT_CHUNK}, masked=False)
        nodata = da.rio.nodata
        if case == "dem":
            da = da.squeeze("band", drop=True)
        da = da.rename("data")
        da.attrs = {"grid_mapping": "spatial_ref"}  # links the CRS to the array, as CF readers (terrio, GDAL) look for it
        da.encoding = {}
        ds = da.to_dataset()
        chunks = (INPUT_CHUNK, INPUT_CHUNK) if case == "dem" else (1, INPUT_CHUNK, INPUT_CHUNK)
        enc = {"chunks": chunks, "compressors": ZstdCodec(level=1)}
        if nodata is not None:
            enc["_FillValue"] = da.dtype.type(nodata)
        partial = store.with_name(store.name + ".partial")  # published by the rename below, once every chunk is written
        shutil.rmtree(partial, ignore_errors=True)
        ds.to_zarr(partial, mode="w", zarr_format=3, consolidated=False, encoding={"data": enc})
        partial.rename(store)
        print(f"wrote {store}: {da.shape} {da.dtype}, nodata {nodata}, CRS {da.rio.crs}")


# =============================================================================================
# Writers.


class Case:
    """An input store and what the writers need to know about it."""

    def __init__(self, path: Path, args: argparse.Namespace):
        """Read the input store's `data` array.

        Args:
            path: The input store.
            args: The parsed command line (resampling, threads).
        """
        arrays, _ = read_nodes(path)
        a = next(x for x in arrays if x["path"] == "data")
        self.path, self.name = path, path.name.split("_")[0]
        self.shape, self.dtype, self.dims = a["shape"], a["dtype"], a["dims"]
        self.nodata = None if a["fill"] in (None, "NaN") else a["fill"]
        self.itemsize = np.dtype(self.dtype).itemsize
        self.factors = level_factors(tuple(self.shape[-2:]))
        self.resampling = args.resampling


PEERS = ("terrazarr", "topozarr", "eopf_geozarr", "xarray", "zarr", "dask")


def environment(args: argparse.Namespace) -> dict:
    """The versions of what a run times: terrio, GDAL and the Python packages of `--python`.

    Args:
        args: The parsed command line.

    Returns:
        A row of kind `env` with a version text for each, `not installed` when it is missing.
    """
    def first(cmd: list[str]) -> str:
        lines = out_lines(cmd, args)
        return lines[0] if lines else "not installed"

    code = "import importlib.metadata as m\nfor n in %r:\n    try: print(n, m.version(n.replace('_', '-')))\n    except m.PackageNotFoundError: print(n, 'not installed')" % (PEERS,)
    py = {}
    for line in out_lines([*shlex.split(args.python), "-c", code], args):
        name, _, v = line.partition(" ")
        py[name] = v
    return {"kind": "env", "terrio": first([args.terrio, "--version"]), "gdal": first([shutil.which("gdal_translate", path=args.gdal_bin) or "gdal_translate", "--version"]),
            **{n: py.get(n, "not installed") for n in PEERS}}


def record_environment(results: Path, env: dict) -> dict:
    """Append the versions row to a results file, once: not again when the file already holds the same row.

    Args:
        results: The results file.
        env: The row of `environment`.

    Returns:
        The row.
    """
    held = [json.loads(x) for x in results.read_text().splitlines() if x.strip()] if results.exists() else []
    if env not in held:
        with open(results, "a") as f:
            f.write(json.dumps(env) + "\n")
    return env


def out_lines(cmd: list[str], args: argparse.Namespace) -> list[str]:
    """The output lines of a command, none when it cannot run.

    Args:
        cmd: The command.
        args: The parsed command line.

    Returns:
        The lines of its standard output.
    """
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=60, env={**os.environ, **tool_env(args)})
    except (OSError, subprocess.TimeoutExpired):
        return []
    return r.stdout.splitlines() if r.returncode == 0 else []


def tool_env(args: argparse.Namespace) -> dict:
    """Environment variables that pin every writer to the same thread count.

    Args:
        args: The parsed command line.

    Returns:
        The variables for Rayon, GDAL and the BLAS and Blosc libraries.
    """
    t = str(args.threads)
    env = {"RAYON_NUM_THREADS": t, "GDAL_NUM_THREADS": t, "OMP_NUM_THREADS": "1", "OPENBLAS_NUM_THREADS": "1", "BLOSC_NTHREADS": "1", "PYTHONNOUSERSITE": "1", "PYTHONWARNINGS": "ignore"}
    if args.gdal_bin:
        root = Path(args.gdal_bin).resolve().parent
        env |= {"PATH": f"{args.gdal_bin}:{os.environ['PATH']}", "GDAL_DATA": str(root / "share/gdal"), "PROJ_DATA": str(root / "share/proj"), "GDAL_DRIVER_PATH": str(root / "lib/gdalplugins")}
    return env


def writer_phases(writer: str, case: Case, out: Path, args: argparse.Namespace) -> list[list[str]] | str:
    """The commands that make a writer's store, or why it cannot run.

    Args:
        writer: One of `WRITERS`.
        case: The input.
        out: The store to write.
        args: The parsed command line.

    Returns:
        The commands to run in order (their times are the writer's phases), or the reason for skipping it.
    """
    py = shlex.split(args.python)
    band = len(case.shape) == 3
    if writer.startswith("terrio"):
        if not args.terrio or not Path(args.terrio).exists():
            return "terrio's command-line binary not found (--terrio or TERRIO_BIN)"
        co = {"FORMAT": "ZARR_V3", "COMPRESS": "BLOSC", "BLOSC_CNAME": "zstd", "BLOSC_CLEVEL": "3", "BLOCKSIZE": ("1," if band else "") + f"{CHUNK},{CHUNK}",
              "GEOREFERENCING_CONVENTION": "SPATIAL_PROJ"}
        if writer != "terrio-base":
            co |= {"OVERVIEW_LEVELS": ",".join(map(str, case.factors)), "OVERVIEW_RESAMPLING": case.resampling}
        if writer == "terrio-shard":
            co["SHARD_SIZE"] = str(SHARD)
        if writer == "terrio-levels":
            co["MULTISCALES_LAYOUT"] = "LEVEL_GROUPS"
        return [[args.terrio, "convert", f"{case.path}/data", str(out), "-f", "Zarr", "--threads", str(args.threads), *[a for k, v in co.items() for a in ("--co", f"{k}={v}")]]]
    if writer == "gdal":
        try:
            translate, addo = gdal_tool("gdal_translate", args.gdal_bin), gdal_tool("gdaladdo", args.gdal_bin)
        except FileNotFoundError as e:
            return str(e)
        co = {"FORMAT": "ZARR_V3", "COMPRESS": "BLOSC", "BLOSC_CNAME": "zstd", "BLOSC_CLEVEL": "3", "BLOCKSIZE": ("1," if band else "") + f"{CHUNK},{CHUNK}"}
        return [[translate, "-q", "-of", "ZARR", *[a for k, v in co.items() for a in ("-co", f"{k}={v}")], f'ZARR:"{case.path}":/data', str(out)],
                [addo, "-q", "-r", "average" if case.resampling == "average" else "nearest", str(out), *map(str, case.factors)]]
    peer = writer.split("-")[0]
    missing = [m for m in WORKER_MODULES.get(peer, ()) if not probe(py, m)]
    if missing:
        return f"{', '.join(missing)} not importable by {args.python}"
    if writer.startswith("terrazarr"):
        interpreter = shutil.which(py[0])  # a bare name is looked up on the PATH, never in the current directory
        exe = (shutil.which("terrazarr", path=str(Path(interpreter).parent)) if interpreter else None) or shutil.which("terrazarr")
        if not exe:
            return "terrazarr's command line not found next to --python"
        chunk = f"y={CHUNK},x={CHUNK},band=1" if band else str(CHUNK)
        cmd = [exe, "--input", str(case.path), "--output", str(out), "--variables", "data", "--chunk-size", chunk, "--shard-size", f"y={SHARD},x={SHARD},band=1" if band else str(SHARD),
               "--method", "mean" if case.resampling == "average" else "nearest", "--compressor", "zstd", "--clevel", "3", "--workers", str(args.threads), "--threads-per-worker", "1", "--memory-limit", "4GB"]
        if case.nodata is not None:
            cmd += ["--nodata", str(case.nodata)]
        return [cmd + (["--sharding"] if writer.endswith("-shard") else [])]
    return [[*py, str(Path(__file__).resolve()), "worker", writer, str(case.path), str(out), "--threads", str(args.threads), "--levels", str(len(case.factors) + 1),
             "--resampling", case.resampling, "--chunk", str(CHUNK), "--shard", str(SHARD)]]


_PROBED: dict[tuple[str, str], bool] = {}
# What `worker` imports for each Python writer (and terrazarr's own program): a missing one skips the writer
WORKER_MODULES = {"terrazarr": ("terrazarr",), "topozarr": ("xarray", "dask", "zarr", "rioxarray", "xproj", "topozarr"),
                  "eopf": ("xarray", "dask", "zarr", "rioxarray", "eopf_geozarr"), "xarray": ("xarray", "dask", "zarr")}


def probe(py: list[str], module: str) -> bool:
    """Whether an interpreter can import a module.

    Args:
        py: The interpreter and its arguments.
        module: The module name.

    Returns:
        True when `import module` works.
    """
    key = (" ".join(py), module)
    if key not in _PROBED:
        try:
            _PROBED[key] = subprocess.run([*py, "-c", f"import {module}"], capture_output=True, env={**os.environ, "PYTHONNOUSERSITE": "1"}).returncode == 0
        except OSError:  # no such interpreter
            _PROBED[key] = False
    return _PROBED[key]


def worker(args: argparse.Namespace) -> None:
    """Write one pyramid with a Python writer (a fresh process, started by `run`).

    Args:
        args: The parsed command line: the writer, the input and output stores and the settings.
    """
    warnings.filterwarnings("ignore")
    import xarray as xr

    method = "mean" if args.resampling == "average" else "nearest"
    # Raw values keep the input's type; a NaN fill value is dropped, as xarray would write it as the invalid JSON `NaN`.
    block = args.shard if args.writer.endswith("-shard") else args.chunk * 2  # a shard is written from one Dask block
    ds = xr.open_zarr(args.src, chunks={"y": block, "x": block}, consolidated=False, mask_and_scale=args.writer == "eopf-geozarr")
    nbands = ds["data"].ndim == 3
    fv = ds["data"].attrs.get("_FillValue")
    if isinstance(fv, float) and math.isnan(fv):
        del ds["data"].attrs["_FillValue"]
    itemsize = ds["data"].dtype.itemsize
    import dask

    dask.config.set(num_workers=args.threads)
    from zarr.codecs import BloscCodec

    codec = BloscCodec(cname="zstd", clevel=3, shuffle="shuffle", typesize=itemsize)
    if args.writer == "xarray-base":
        enc = {"data": {"chunks": ((1,) if nbands else ()) + (args.chunk, args.chunk), "compressors": codec}}
        ds.drop_vars("spatial_ref", errors="ignore").to_zarr(args.out, mode="w", zarr_format=3, consolidated=False, encoding=enc)
    elif args.writer.startswith("topozarr"):
        import rioxarray  # noqa: F401
        import xproj  # noqa: F401
        from topozarr import create_pyramid

        crs = ds.rio.crs
        ds = ds.drop_vars("spatial_ref").proj.assign_crs(spatial_ref=crs.to_string())
        p = create_pyramid(ds, levels=args.levels, method=method, target_chunk_bytes=args.chunk * args.chunk * itemsize, chunks_per_shard=args.shard // args.chunk if args.writer.endswith("-shard") else None)
        for enc in p.encoding.values():
            if "data" in enc:
                enc["data"]["compressors"] = (codec,)
        p.write(args.out, max_workers=args.threads)
    elif args.writer == "eopf-geozarr":
        import rioxarray  # noqa: F401
        from eopf_geozarr import create_geozarr_dataset

        # eopf-geozarr has no codec or method argument (its built-in codec is Blosc zstd 3 shuffle, as asked) and is run unsharded.
        dt = xr.DataTree.from_dict({"/measurements": ds.drop_vars("spatial_ref", errors="ignore").rio.write_crs(ds.rio.crs)})
        create_geozarr_dataset(dt, groups=["/measurements"], output_path=args.out, spatial_chunk=args.chunk, min_dimension=MIN_LEVEL, enable_sharding=False)
    else:
        sys.exit(f"unknown writer {args.writer}")


def main_worker(argv: list[str]) -> None:
    """Parse and run `worker`, whose arguments are not the benchmark's.

    Args:
        argv: The arguments after `worker`.
    """
    p = argparse.ArgumentParser()
    p.add_argument("writer")
    p.add_argument("src")
    p.add_argument("out")
    p.add_argument("--threads", type=int, default=4)
    p.add_argument("--levels", type=int, default=7)
    p.add_argument("--resampling", default="average")
    p.add_argument("--chunk", type=int, default=CHUNK)
    p.add_argument("--shard", type=int, default=SHARD)
    worker(p.parse_args(argv))


# =============================================================================================
# Checks of a written store.


def check_store(writer: str, case: Case, out: Path, args: argparse.Namespace) -> dict:
    """Read a store back and compare it with the input and with its own levels.

    Args:
        writer: The writer's name.
        case: The input.
        out: The store the writer wrote.
        args: The parsed command line.

    Returns:
        A row of kind `check`: layout (levels, chunks, shard, codec, attributes), the base level against the input,
        each overview against its level above resampled here, and what terrio, GDAL and xarray read.
    """
    row = {"kind": "check", "case": case.name, "writer": writer, **setup_fields(case, args)}
    arrays, groups = read_nodes(out)
    levels = pyramid_levels(arrays, len(case.shape))
    if not levels:
        return row | {"base": "no array of the input's shape found", "levels": 0}
    base = levels[0]
    expected = 1 if writer.endswith("-base") else len(case.factors) + 1
    problems = geometry_problems([lv["shape"][-2:] for lv in levels], expected)
    row |= {"levels": f"{len(levels)}: " + ", ".join("x".join(map(str, lv["shape"][-2:])) for lv in levels) + (f" (!) {'; '.join(problems)}" if problems else ""), "chunk": "x".join(map(str, base["chunk"])),
            "shard": "x".join(map(str, base["shard"])) if base["shard"] else "none", "codec": base["codec"], "attrs": attribute_summary(arrays, groups)}
    work = Path(tempfile.mkdtemp(prefix="readback_", dir=args.dir))  # this check's own scratch directory
    try:
        return _check_levels(row, writer, case, out, args, levels, work)
    except Exception as e:  # a store nothing can read is a finding, not the end of the run
        return row | {"base": f"check failed: {str(e).splitlines()[0][:200] if str(e) else type(e).__name__}"}
    finally:
        shutil.rmtree(work, ignore_errors=True)


def _check_levels(row: dict, writer: str, case: Case, out: Path, args: argparse.Namespace, levels: list[dict], work: Path) -> dict:
    """The values part of `check_store`: base level, overviews and readers.

    Args:
        row: The row so far.
        writer: The writer's name.
        case: The input.
        out: The store.
        args: The parsed command line.
        levels: The store's levels, the base first.
        work: A scratch directory for the check.

    Returns:
        The row with `base`, `overviews` and `readers`.
    """
    import zarr

    base = levels[0]
    b = zarr.open_array(case.path / "data", mode="r")[...]
    a, how = load_level(out, base, args, work)
    c = compare(a, b, 0.0)
    row["base"] = ("exact" if c["equal"] == 1.0 and a.dtype == b.dtype else f"{c['equal'] * 100:.4f}% equal, dtype {a.dtype} (input {b.dtype})") if c["shape_ok"] else f"shape {a.shape}"
    row["base"] += how
    del b
    tol = 1.0 if np.issubdtype(a.dtype, np.integer) else 1e-5
    detail, prev, coarse = [], a, None
    fixed = writer == "eopf-geozarr" and case.resampling == "nearest"  # eopf-geozarr takes no method: it averages
    convention = None  # nearest: the pixel position (top left or bottom right) that the first overview follows, then held for the others
    for i, lv in enumerate(levels[1:], 1):
        cur, _ = load_level(out, lv, args, work)
        if case.resampling == "nearest" and not fixed:
            if convention is None:
                convention, c = pick_convention(prev, cur, case.nodata)
            else:
                c = compare(cur, reference_level(prev, cur.shape[-2:], convention, case.nodata), 0.0)
        else:
            c = compare(cur, reference_level(prev, cur.shape[-2:], "average", case.nodata), tol)
        detail.append({"level": i, "shape": list(cur.shape[-2:]), **c})
        prev, coarse = cur, (lv, cur)
    row["overview_levels"] = detail
    bad = [d for d in detail if not d["shape_ok"]]
    if detail and not bad:
        row["overviews"] = (f"{len(detail)} levels: {min(d['equal'] for d in detail) * 100:.1f}% equal at worst, "
                            f"{max(1 - d['within'] for d in detail) * 100:.3g}% beyond {tol:g}, largest difference {max(d['max_abs'] for d in detail):.3g}")
    else:
        row["overviews"] = "none" if not detail else f"level {bad[0]['level']} has another shape"
    if convention:
        row["overviews"] += f" (pixel taken at the {'bottom right' if convention == 'nearest_br' else 'top left'} of each window, as at the first level)"
    if fixed:
        row["overviews"] += " (against the average: eopf-geozarr's method cannot be set)"
    row["readers"] = read_back(out, levels, a, coarse, args, work)
    return row


def pick_convention(prev: np.ndarray, cur: np.ndarray, nodata: float | None) -> tuple[str, dict]:
    """The nearest-neighbour pixel position (top left or bottom right of each window) a level follows.

    Args:
        prev: The level above.
        cur: The overview.
        nodata: The nodata value, or None.

    Returns:
        The method name for `reference_level` that matches more pixels, and its `compare` result.
    """
    tl = compare(cur, reference_level(prev, cur.shape[-2:], "nearest", nodata), 0.0)
    br = compare(cur, reference_level(prev, cur.shape[-2:], "nearest_br", nodata), 0.0)
    return ("nearest", tl) if tl["equal"] >= br["equal"] else ("nearest_br", br)


def load_level(out: Path, level: dict, args: argparse.Namespace, work: Path) -> tuple[np.ndarray, str]:
    """The stored values of one level.

    zarr-python opens the array. It refuses some of GDAL's (a `fill_value` of null on an integer array is not
    valid Zarr v3), and then GDAL reads the array, which the report notes.

    Args:
        out: The store.
        level: An array from `read_nodes`.
        args: The parsed command line.
        work: A scratch directory for the check.

    Returns:
        The values and a note, empty when zarr-python read them.
    """
    import zarr

    try:
        return zarr.open_array(out / level["path"], mode="r")[...], ""
    except Exception as e:
        got = _translate([shutil.which("gdal_translate", path=args.gdal_bin) or "gdal_translate", "-q", "-of", "ENVI", "-co", "INTERLEAVE=BSQ", f'ZARR:"{out}":/{level["path"]}', str(work / "l.envi")],
                         work / "l.envi", tuple(level["shape"]), np.dtype(level["dtype"]), tool_env(args))
        if not isinstance(got, np.ndarray):
            raise RuntimeError(f"neither zarr-python ({e}) nor GDAL ({got}) reads {level['path']}") from e
        return got, f" (zarr-python cannot open it: {str(e).splitlines()[0][:70]}; read by GDAL)"


def read_back(out: Path, levels: list[dict], base: np.ndarray, coarse: tuple[dict, np.ndarray] | None, args: argparse.Namespace, work: Path) -> str:
    """What terrio, GDAL and xarray read from a store: a window of the base level and the coarsest level.

    Args:
        out: The store.
        levels: Its levels, the base first.
        base: The base level's values read with zarr-python.
        coarse: The coarsest level's array description and values, or None without overviews.
        args: The parsed command line.
        work: A scratch directory for the check.

    Returns:
        One text, `terrio ok, GDAL ok, xarray ok`, or what failed and why.
    """
    h, w = base.shape[-2:]
    y0, x0, n = h // 3, w // 3, min(WINDOW, h // 2, w // 2)
    window = base[..., y0:y0 + n, x0:x0 + n]
    res = []
    for name, mk in (("terrio", _terrio_read), ("GDAL", _gdal_read)):
        problems = []
        for what, ovr, win, ref in [("base", None, (x0, y0, n, n), window)] + ([("coarsest", len(levels) - 2, None, coarse[1])] if coarse else []):
            got = None
            for src in ([out, out / levels[0]["path"]] if levels[0]["path"] else [out]):
                got = mk(src, ovr, win, ref.shape, ref.dtype, work, args)
                if isinstance(got, np.ndarray):
                    break
            if not isinstance(got, np.ndarray):
                problems.append(f"{what} {got}")
            elif not np.array_equal(got.reshape(ref.shape), ref, equal_nan=np.issubdtype(ref.dtype, np.floating)):
                problems.append(f"{what} values differ")
        res.append(f"{name} " + ("ok" if not problems else "; ".join(problems)))
    res.append("xarray " + _xarray_read(out, levels, window, (y0, x0, n), coarse, args, work))
    return ", ".join(res)


def _read_envi(path: Path, shape: tuple, dtype: np.dtype) -> np.ndarray | None:
    """Read the raw data file an ENVI translate wrote (band-sequential), if its size is right.

    Args:
        path: The data file.
        shape: The expected shape.
        dtype: The expected type.

    Returns:
        The values, or None when the file does not hold exactly `shape`.
    """
    if not path.exists() or path.stat().st_size != math.prod(shape) * dtype.itemsize:
        return None
    return np.fromfile(path, dtype).reshape(shape)


def _translate(cmd: list[str], dst: Path, shape: tuple, dtype: np.dtype, env: dict) -> np.ndarray | str:
    """Run a translate to ENVI and read the result.

    Args:
        cmd: The command, ending with the output path `dst`.
        dst: The ENVI data file the command writes.
        shape: The expected shape.
        dtype: The expected type.
        env: Environment variables.

    Returns:
        The values, or a short reason for the failure.
    """
    dst.unlink(missing_ok=True)
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, env={**os.environ, **env})
    except OSError as e:  # the program cannot start: a failed read, not the end of the benchmark
        return f"failed: {e}"
    if r.returncode:
        return "failed: " + (r.stderr.strip().splitlines() or ["error"])[-1][:100]
    got = _read_envi(dst, shape, dtype)
    return got if got is not None else "gave another size or type (no such level)"


def _terrio_read(src: Path, ovr: int | None, win: tuple | None, shape: tuple, dtype: np.dtype, work: Path, args: argparse.Namespace):
    """A window or an overview read by `terrio translate`.

    Args:
        src: The store, or one of its groups.
        ovr: The overview to read (0 is the largest), None for the base.
        win: `(x, y, width, height)` of a window of the base level, or None for the whole level.
        shape: The expected shape.
        dtype: The expected type.
        work: A scratch directory.
        args: The parsed command line.

    Returns:
        The values, or the reason for the failure.
    """
    cmd = [args.terrio, "translate", str(src), str(work / "t.envi"), "-f", "ENVI", "--threads", str(args.threads)]
    if win:
        cmd += ["--srcwin", *map(str, win)]
    if ovr is not None:
        cmd += ["--overview", str(ovr)]
    return _translate(cmd, work / "t.envi", shape, dtype, tool_env(args))


def _gdal_read(src: Path, ovr: int | None, win: tuple | None, shape: tuple, dtype: np.dtype, work: Path, args: argparse.Namespace):
    """A window or an overview read by `gdal_translate`.

    Args:
        src: The store, or one of its groups.
        ovr: The overview to read (0 is the largest), None for the base.
        win: `(x, y, width, height)` of a window of the base level, or None for the whole level.
        shape: The expected shape.
        dtype: The expected type.
        work: A scratch directory.
        args: The parsed command line.

    Returns:
        The values, or the reason for the failure.
    """
    try:
        cmd = [gdal_tool("gdal_translate", args.gdal_bin), "-q", "-of", "ENVI", "-co", "INTERLEAVE=BSQ"]
    except FileNotFoundError as e:
        return str(e)
    if win:
        cmd += ["-srcwin", *map(str, win)]
    if ovr is not None:
        cmd += ["-ovr", str(ovr)]
    return _translate([*cmd, str(src), str(work / "g.envi")], work / "g.envi", shape, dtype, tool_env(args))


def _xarray_read(out: Path, levels: list[dict], window: np.ndarray, pos: tuple, coarse: tuple | None, args: argparse.Namespace, work: Path) -> str:
    """Open the base and the coarsest level with xarray, raw, and compare them with what zarr-python read.

    Args:
        out: The store.
        levels: Its levels.
        window: The window of the base level read with zarr-python.
        pos: `(y0, x0, n)` of the window.
        coarse: The coarsest level's description and values, or None.
        args: The parsed command line.
        work: A scratch directory.

    Returns:
        `ok`, or what failed.
    """
    code = (
        "import sys,json,numpy as np,xarray as xr\n"
        "out,work,y0,x0,n,*lv=sys.argv[1:]\n"
        "res=[]\n"
        "for i,p in enumerate(lv):\n"
        "    g,_,name=p.rpartition('/')\n"
        "    ds=xr.open_zarr(out+('/'+g if g else ''),consolidated=False,mask_and_scale=False,chunks=None)\n"
        "    a=ds[name]\n"
        "    if i==0: a=a.isel({a.dims[-2]:slice(int(y0),int(y0)+int(n)),a.dims[-1]:slice(int(x0),int(x0)+int(n))})\n"
        "    np.save(work+f'/xr{i}.npy',a.values)\n"
    )
    paths = [levels[0]["path"]] + ([coarse[0]["path"]] if coarse else [])
    y0, x0, n = pos
    try:
        r = subprocess.run([*shlex.split(args.python), "-c", code, str(out), str(work), str(y0), str(x0), str(n), *paths], capture_output=True, text=True, env={**os.environ, "PYTHONWARNINGS": "ignore"})
    except OSError as e:
        return f"failed: {e}"
    if r.returncode:
        return "failed: " + (r.stderr.strip().splitlines() or ["error"])[-1][:100]
    problems = []
    for i, (name, ref) in enumerate([("base", window)] + ([("coarsest", coarse[1])] if coarse else [])):
        f = work / f"xr{i}.npy"
        got = np.load(f)
        f.unlink()
        if not np.array_equal(got, ref, equal_nan=np.issubdtype(ref.dtype, np.floating)):
            problems.append(f"{name} values differ")
    return "ok" if not problems else "; ".join(problems)


# =============================================================================================
# The benchmark.


def wait_idle(names: list[str]) -> None:
    """Wait until no process has one of these names, so that another job's build does not slow a run.

    Args:
        names: Process names, such as `rustc`.
    """
    def busy() -> bool:
        for p in Path("/proc").iterdir():
            if p.name.isdigit():
                try:
                    if (p / "comm").read_text().strip() in names:
                        return True
                except OSError:  # the process ended meanwhile
                    pass
        return False

    while names and busy():
        time.sleep(5)


MAX_CHECK_BYTES = 2 * 2**30  # the check holds the input and the base level in memory (about 2.5 times the input at its peak)


def check_bytes(case: Case) -> int:
    """The size of the input, which the check holds in memory about 2.5 times.

    Args:
        case: The input.

    Returns:
        Bytes of the whole raster.
    """
    return math.prod(case.shape) * case.itemsize


def run_benchmark(args: argparse.Namespace) -> None:
    """Time every writer on every case, check each store once and print the report.

    Args:
        args: The parsed command line.
    """
    d = Path(args.dir)
    results = Path(args.json or d / "results.jsonl")
    rows: list[dict] = [record_environment(results, environment(args))]
    for case_name in args.case:  # refuse before any timing, so a large input does not cost hours and then the check
        store = d / input_name(case_name, case_size(case_name, args.size), args.dtype)
        if store.exists() and not args.no_check and (raster := check_bytes(Case(store, args))) > MAX_CHECK_BYTES:
            sys.exit(f"{case_name}: the input is {raster / 2**30:.1f} GiB and the check, which holds it in memory outside --memory-limit, "
                     f"needs about {2.5 * raster / 2**30:.0f} GiB; add --no-check (checks are limited to inputs of {MAX_CHECK_BYTES // 2**30} GiB)")
    for case_name in args.case:
        store = d / input_name(case_name, case_size(case_name, args.size), args.dtype)
        if not store.exists():
            sys.exit(f"{store} not found: run `fixtures` first")
        case = Case(store, args)
        runnable = []
        for w in args.writers:
            how = writer_phases(w, case, d / "probe.zarr", args)
            if isinstance(how, str):
                print(f"skip {w}: {how}", flush=True)
            else:
                runnable.append(w)
        if not runnable:
            sys.exit("no writer can run: see the skips above")
        print(f"{case_name}: {case.shape} {case.dtype}, levels {case.factors}, threads {args.threads}, writers {runnable}", flush=True)
        for rnd in range(args.rounds):
            for w in turned(runnable, rnd):
                out = d / f"out_{case_name}_{w}.zarr"
                shutil.rmtree(out, ignore_errors=True)
                wait_idle(args.wait_idle)
                phases = []
                for c in writer_phases(w, case, out, args):
                    phases.append(run_tree(c, tool_env(args), args.cpus or f"0-{args.threads - 1}", args.memory_limit))
                    if phases[-1]["rc"]:
                        break
                bad = next((p for p in phases if p["rc"]), None)
                size, objects = store_stats(out) if out.exists() else (0.0, 0)
                row = {"kind": "run", "case": case_name, "writer": w, "round": rnd, **setup_fields(case, args), "wall_s": sum(p["wall_s"] for p in phases),
                       "phase_s": [p["wall_s"] for p in phases], "cpu_s": sum(p["cpu_s"] for p in phases), "peak_mib": max(p["peak_bytes"] for p in phases) / 2**20,
                       "size_mib": size, "objects": objects, "rc": bad["rc"] if bad else 0, "load": os.getloadavg()[0]}
                if bad:
                    last_line = bad["stderr"].strip().splitlines()[-1][:200] if bad["stderr"].strip() else ""
                    row["error"] = ("hit the memory cap" if bad["oom_killed"] else f"killed ({bad['rc']}), the memory cap not confirmed: {last_line}") if bad["rc"] in (-9, 137) else last_line or f"exit {bad['rc']}"
                rows.append(row)
                with open(results, "a") as f:
                    f.write(json.dumps(row) + "\n")
                print(json.dumps({k: (round(v, 2) if isinstance(v, float) else v) for k, v in row.items() if k != "phase_s"}), flush=True)
                last = rnd == args.rounds - 1
                if last and not bad and not args.no_check:
                    c = check_store(w, case, out, args)
                    rows.append(c)
                    with open(results, "a") as f:
                        f.write(json.dumps(c) + "\n")
                    print(json.dumps(c), flush=True)
                if not (last and args.keep):
                    shutil.rmtree(out, ignore_errors=True)
    print_report(rows)


def main() -> None:
    """Parse the command line and run `fixtures`, `run` or `report`."""
    if len(sys.argv) > 1 and sys.argv[1] == "worker":
        main_worker(sys.argv[2:])
        return
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--dir", default=str(Path.home() / ".cache/terrio-bench/geozarr-pyramids"), help="inputs, downloads and results")
    common.add_argument("--case", nargs="+", choices=CASES, default=list(CASES))
    common.add_argument("--size", type=int, help="side of the square raster, in pixels (default: 16384 for dem, 10980 for s2, which is also its largest)")
    common.add_argument("--dtype", choices=("float32", "float64"), default="float32", help="the DEM's type")
    common.add_argument("--gdal-bin", help="directory of GDAL's programs (default: the PATH)")
    f = sub.add_parser("fixtures", parents=[common], help="download the data and write the input stores")
    f.set_defaults(fn=make_fixtures)
    r = sub.add_parser("run", parents=[common], help="time the writers and check their stores")
    r.add_argument("--writers", nargs="+", choices=WRITERS, default=list(WRITERS))
    r.add_argument("--rounds", type=int, default=8)
    r.add_argument("--threads", type=int, default=4)
    r.add_argument("--cpus", help="CPU list for taskset (default 0 to threads-1)")
    r.add_argument("--resampling", choices=("average", "nearest"), default="average")
    r.add_argument("--terrio", default=os.environ.get("TERRIO_BIN", str(HERE.parent / "target/release/terrio")))
    r.add_argument("--python", default=sys.executable, help="interpreter with xarray, zarr and the peers")
    r.add_argument("--memory-limit", help="cap each writer's process tree (a systemd scope), such as 12G")
    r.add_argument("--wait-idle", nargs="*", default=[], metavar="NAME", help="before each run, wait until no process has this name (rustc)")
    r.add_argument("--json", help="results file (default DIR/results.jsonl)")
    r.add_argument("--no-check", action="store_true", help="time only")
    r.add_argument("--keep", action="store_true", help="keep the last round's stores")
    r.set_defaults(fn=run_benchmark)
    rep = sub.add_parser("report", help="print the report of a results file again")
    rep.add_argument("file")
    rep.set_defaults(fn=lambda a: print_report([json.loads(x) for x in Path(a.file).read_text().splitlines() if x.strip()]))
    args = p.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
