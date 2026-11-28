# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Lazy xarray BackendArray adapter for :class:`terrio.SpectralCube`."""

from __future__ import annotations

from typing import Any, Literal

import numpy as np
from numpy.typing import NDArray
from xarray.backends.common import BackendArray
from xarray.core import indexing

from terrio._terrio import SpectralCube


class SpectralCubeBackendArray(BackendArray):
    """Lazy xarray BackendArray backed by a :class:`terrio.SpectralCube`."""

    def __init__(self, inner: SpectralCube, dim_order: Literal["yxw", "wyx", "yx"]) -> None:
        """Create a lazy backend array for ``inner`` with the given dimension order."""
        self._cube = inner
        self._dim_order = dim_order
        b, r, c = inner.shape
        if dim_order == "yx":
            self.shape: tuple[int, ...] = (r, c)
        elif dim_order == "yxw":
            self.shape = (r, c, b)
        else:
            self.shape = (b, r, c)
        self.dtype = np.dtype("float32")

    def _raw_indexing_method(self, key: tuple[Any, ...]) -> NDArray[np.float32]:
        if self._dim_order == "yx":
            y_key, x_key = key
            w_key: Any = 0
            w_scalar = True
        elif self._dim_order == "yxw":
            y_key, x_key, w_key = key
            w_scalar = isinstance(w_key, (int, np.integer))
        else:
            w_key, y_key, x_key = key
            w_scalar = isinstance(w_key, (int, np.integer))

        b_total, r_total, c_total = self._cube.shape

        # Resolve band indices lazily so only requested wavelengths are read/orthorectified.
        if w_scalar:
            w_idx = int(w_key)
            if w_idx < 0:
                w_idx += b_total
            band_indices = [w_idx]
        elif isinstance(w_key, slice):
            band_indices = list(range(*w_key.indices(b_total)))
        else:
            band_indices = [
                int(i) + (b_total if int(i) < 0 else 0) for i in np.asarray(w_key).ravel()
            ]

        if not band_indices:
            empty_shape: list[int] = []
            if self._dim_order in ("yxw", "yx"):
                for dim_len, k in ((r_total, y_key), (c_total, x_key)):
                    if not isinstance(k, (int, np.integer)):
                        empty_shape.append(len(np.arange(dim_len)[k]))
                if not w_scalar:
                    empty_shape.append(0)
            else:
                if not w_scalar:
                    empty_shape.append(0)
                for dim_len, k in ((r_total, y_key), (c_total, x_key)):
                    if not isinstance(k, (int, np.integer)):
                        empty_shape.append(len(np.arange(dim_len)[k]))
            return np.empty(tuple(empty_shape), dtype=np.float32)

        if band_indices == list(range(b_total)):
            sub_cube = self._cube
        else:
            sub_cube = self._cube.select_band_indices(band_indices)

        # Fast path when reading a single pixel.
        if isinstance(y_key, (int, np.integer)) and isinstance(x_key, (int, np.integer)):
            r_idx = int(y_key) + (r_total if int(y_key) < 0 else 0)
            c_idx = int(x_key) + (c_total if int(x_key) < 0 else 0)
            prof = sub_cube.extract_pixel(r_idx, c_idx)
            arr = np.asarray(prof["values"], dtype=np.float32)
            return arr[0] if w_scalar else arr

        # Read selected bands (shape: (b_sel, rows, cols)).
        data = sub_cube.read()
        if self._dim_order == "yx":
            return np.asarray(data[0, y_key, x_key], dtype=np.float32)
        if self._dim_order == "yxw":
            data = np.transpose(data, (1, 2, 0))
            w_post: Any = 0 if w_scalar else slice(None)
            return np.asarray(data[y_key, x_key, w_post], dtype=np.float32)
        w_post = 0 if w_scalar else slice(None)
        return np.asarray(data[w_post, y_key, x_key], dtype=np.float32)

    def __getitem__(self, key: Any) -> NDArray[np.float32]:
        """Support xarray explicit basic indexing."""
        return indexing.explicit_indexing_adapter(
            key,
            self.shape,
            indexing.IndexingSupport.BASIC,
            self._raw_indexing_method,
        )
