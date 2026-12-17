# SPDX-FileCopyrightText: Copyright (c) 2013-2021, Mapbox
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT AND BSD-3-Clause
#
# Derived from (adapted and modified):
#   rasterio 1.5.2:
#     rasterio/sample.py

"""Sampling datasets at points."""

from __future__ import annotations

from collections.abc import Iterable, Iterator
from itertools import islice
from typing import Any

import numpy as np

from terrio.rio.enums import MaskFlags
from terrio.rio.transform import rowcol
from terrio.rio.windows import Window

# The points read together, and the size of a block from which its points are read one by one.
BATCH = 1 << 16
MAX_READ = 16 << 20


def _transform_xy(
    dataset: Any, xy: Iterable[tuple[float, float]]
) -> Iterator[list[tuple[int, int]]]:
    """The rows and columns of points, in batches.

    Args:
        dataset: The dataset.
        xy: Points `(x, y)`.

    Yields:
        list: Their `(row, col)`.
    """
    it = iter(xy)
    while True:
        buf = tuple(islice(it, 0, BATCH))
        if not buf:
            break
        rows, cols = rowcol(dataset.transform, *zip(*buf, strict=False))
        yield list(zip(rows, cols, strict=False))


def sort_xy(xy: Iterable[tuple[float, float]]) -> list[tuple[float, float]]:
    """Sorts points by y, then x.

    Args:
        xy: Points.

    Returns:
        list: The sorted points.
    """
    x, y = tuple(zip(*xy, strict=False))
    return [(x[i], y[i]) for i in np.lexsort([y, x])]


def sample_gen(
    dataset: Any, xy: Iterable[tuple[float, float]], indexes: Any = None, masked: bool = False
) -> Iterator[Any]:
    """Samples a dataset's bands at points.

    The points are read in groups of 65,536, whatever their order: each block once per group, or
    point by point when it takes over 16 MiB. The first value comes once its group is read.

    Args:
        dataset: The dataset.
        xy: Points `(x, y)` in the dataset's CRS.
        indexes: A band, a sequence of bands, or None for all.
        masked: Yield masked arrays.

    Yields:
        numpy.ndarray: The band values at each point (nodata, or 0, outside the dataset).
    """
    if indexes is None:
        indexes = dataset.indexes
    elif isinstance(indexes, int):
        indexes = [indexes]
    nodata: Any = np.full(len(indexes), (dataset.nodata or 0), dtype=dataset.dtypes[0])
    if masked:
        flags = [set(dataset.mask_flag_enums[i - 1]) for i in indexes]
        is_masked = any(
            {MaskFlags.alpha, MaskFlags.per_dataset, MaskFlags.nodata} & f for f in flags
        )
        mask = [not (is_masked and f == {MaskFlags.all_valid}) for f in flags]
        nodata = np.ma.array(nodata, mask=mask)
    height, width = dataset.block_shapes[0] if dataset.block_shapes else (1, 1)
    whole = height * width * len(indexes) * nodata.itemsize <= MAX_READ
    for points in _transform_xy(dataset, xy):
        values = [nodata] * len(points)
        blocks: dict[tuple[int, int], list[int]] = {}
        for i, (row, col) in enumerate(points):
            if 0 <= row < dataset.height and 0 <= col < dataset.width:
                blocks.setdefault((row // height, col // width), []).append(i)
        reads = [inside for _, inside in sorted(blocks.items())]
        if not whole:
            reads = [[i] for inside in reads for i in inside]
        for inside in reads:
            rows, cols = zip(*(points[i] for i in inside), strict=True)
            top, left = min(rows), min(cols)
            window = Window(left, top, max(cols) - left + 1, max(rows) - top + 1)
            data = dataset.read(indexes, window=window, masked=masked)
            for i in inside:
                # A copy, so that a value kept does not keep its block.
                values[i] = data[:, points[i][0] - top, points[i][1] - left].copy()
        yield from values


__all__ = ["sample_gen", "sort_xy"]
