# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Lazy xarray Dataset reader backed by `terrio.open_multidim`."""

from __future__ import annotations

from typing import Any

import numpy as np
import xarray as xr
from xarray.backends.common import BackendArray
from xarray.core import indexing

import terrio

_DTYPE_MAP: dict[str, np.dtype[Any]] = {
    "Byte": np.dtype("uint8"),
    "Int8": np.dtype("int8"),
    "UInt16": np.dtype("uint16"),
    "Int16": np.dtype("int16"),
    "UInt32": np.dtype("uint32"),
    "Int32": np.dtype("int32"),
    "UInt64": np.dtype("uint64"),
    "Int64": np.dtype("int64"),
    "Float32": np.dtype("float32"),
    "Float64": np.dtype("float64"),
}


class _MultidimBackendArray(BackendArray):
    """Lazy xarray BackendArray backed by a `terrio.MultidimArray` view."""

    def __init__(
        self,
        array: Any,
        *,
        mask_and_scale: bool = True,
    ) -> None:
        self._array = array
        self.shape = tuple(array.shape)
        self._raw_dtype = _DTYPE_MAP.get(array.dtype) or np.dtype(array.dtype)
        self._mask_and_scale = mask_and_scale
        attrs = array.attributes or {}
        self._fill_value = attrs.get("_FillValue", attrs.get("missing_value"))
        self._scale = attrs.get("scale_factor")
        self._offset = attrs.get("add_offset")
        self._needs_float = bool(
            mask_and_scale
            and (
                self._fill_value is not None or self._scale is not None or self._offset is not None
            )
            and self._raw_dtype.kind in ("i", "u")
        )
        if self._needs_float:
            self.dtype = np.dtype("float64" if self._raw_dtype.itemsize >= 4 else "float32")
        else:
            self.dtype = self._raw_dtype

    def _raw_indexing_method(self, key: tuple[Any, ...]) -> np.ndarray[Any, Any]:
        view = self._array
        axis_idx = 0
        post_index: list[Any] = []
        needs_post = False
        for dim_len, k in zip(self.shape, key, strict=True):
            if isinstance(k, (int, np.integer)):
                idx = int(k)
                if idx < 0:
                    idx += dim_len
                view = view.isel_axis(axis_idx, idx)
            elif isinstance(k, slice):
                start, stop, step = k.indices(dim_len)
                if step > 0:
                    count = max(0, (stop - start + step - 1) // step)
                    view = view.slice_axis(axis_idx, start, count, step)
                    post_index.append(slice(None))
                    axis_idx += 1
                else:
                    # Negative stride: read bounding positive slice, then reverse in NumPy.
                    post_index.append(k)
                    needs_post = True
                    axis_idx += 1
            else:
                post_index.append(k)
                needs_post = True
                axis_idx += 1

        data = np.asarray(view.read())
        if needs_post:
            data = data[tuple(post_index)]
        return self._apply_mask_and_scale(data)

    def _apply_mask_and_scale(self, data: np.ndarray[Any, Any]) -> np.ndarray[Any, Any]:
        if not self._mask_and_scale:
            return data
        has_fill = self._fill_value is not None
        has_scale = self._scale is not None or self._offset is not None
        if not has_fill and not has_scale:
            return data
        out = data.astype(self.dtype, copy=True) if data.dtype != self.dtype else data.copy()
        mask = None
        if self._fill_value is not None:
            try:
                fv = float(self._fill_value)
                mask = np.isnan(data) if np.isnan(fv) else (data == self._fill_value)
            except (TypeError, ValueError):
                mask = None
        if self._scale is not None:
            try:
                out = out * float(self._scale)
            except (TypeError, ValueError):
                pass
        if self._offset is not None:
            try:
                out = out + float(self._offset)
            except (TypeError, ValueError):
                pass
        if mask is not None and out.dtype.kind == "f":
            out = np.where(mask, np.nan, out)
        return out

    def __getitem__(self, key: Any) -> Any:
        return indexing.explicit_indexing_adapter(
            key,
            self.shape,
            indexing.IndexingSupport.BASIC,
            self._raw_indexing_method,
        )


def _find_group_info(root: dict[str, Any], group: str | None) -> dict[str, Any]:
    target = "/" if not group or not group.strip("/") else "/" + group.strip("/")

    def walk(node: dict[str, Any]) -> dict[str, Any] | None:
        if node.get("path") == target:
            return node
        for child in node.get("groups", ()):
            found = walk(child)
            if found is not None:
                return found
        return None

    found = walk(root)
    if found is None:
        raise KeyError(f"Group {group!r} not found in multidimensional dataset.")
    return found


def open_multidim(
    source: Any,
    group: str | None = None,
    *,
    mask_and_scale: bool = True,
    decode_coords: str = "all",
) -> xr.Dataset:
    """Open a group of a NetCDF, HDF5, or Zarr dataset lazily as an `xarray.Dataset`.

    Reads metadata eagerly and fetches array chunks/hyperslabs on demand through
    `terrio.open_multidim` (pure Rust, no `h5py`, `h5netcdf`, or `netcdf4` required).

    Args:
        source: Local path, remote URL (`https://`, `s3://`, `gs://`, `az://`), bytes,
            Zarr key/bytes mapping, or an existing `terrio.MultidimDataset`.
        group: Group path to open (for example `"sensor_band_parameters"` or
            `"/navigation_data"`). Defaults to the root group `"/"`.
        mask_and_scale: Apply CF `_FillValue` masking and `scale_factor` / `add_offset`
            unpacking when reading array values.
        decode_coords: When `"all"` (default), 1-D dimension indexing variables and
            referenced CF coordinates become Dataset coordinates.

    Returns:
        xarray.Dataset: Lazy xarray Dataset for the requested group.
    """
    md = source if isinstance(source, terrio.MultidimDataset) else terrio.open_multidim(source)
    info = md.info()
    ginfo = _find_group_info(info["root"], group)

    dim_names = {d["name"] for d in ginfo.get("dimensions", ())}
    coord_paths: set[str] = set()
    for arr_info in ginfo.get("arrays", ()):
        for c in arr_info.get("coordinates", ()):
            coord_paths.add(c)

    data_vars: dict[str, xr.Variable] = {}
    coords: dict[str, xr.Variable] = {}
    for arr_info in ginfo.get("arrays", ()):
        name = arr_info["name"]
        arr_path = arr_info["path"]
        dims = tuple(d["name"] for d in arr_info.get("dimensions", ()))
        attrs = dict(arr_info.get("attributes") or {})
        md_arr = md.array(arr_path)
        backend = _MultidimBackendArray(md_arr, mask_and_scale=mask_and_scale)
        var = xr.Variable(dims, indexing.LazilyIndexedArray(backend), attrs=attrs)
        is_coord = decode_coords == "all" and (
            (len(dims) == 1 and dims[0] == name and name in dim_names) or arr_path in coord_paths
        )
        if is_coord:
            coords[name] = var
        else:
            data_vars[name] = var

    # Also surface 0-D / 1-D string datasets in the group when readable.
    for unsup in ginfo.get("unsupported_arrays", ()):
        u_path = unsup["path"]
        u_name = u_path.rsplit("/", 1)[-1]
        u_shape = tuple(unsup.get("shape", ()))
        if len(u_shape) > 1 or u_name in data_vars or u_name in coords:
            continue
        try:
            strings = md.read_strings(u_path)
        except (terrio.errors.UnsupportedError, terrio.errors.InvalidDataError):
            continue
        if len(u_shape) == 0 and len(strings) == 1:
            data_vars[u_name] = xr.Variable((), np.asarray(strings[0]))
        elif len(u_shape) == 1 and len(strings) == u_shape[0]:
            dim_name = f"{u_name}_dim0"
            data_vars[u_name] = xr.Variable((dim_name,), np.asarray(strings))

    group_attrs = dict(ginfo.get("attributes") or {})
    return xr.Dataset(data_vars=data_vars, coords=coords, attrs=group_attrs)


__all__ = ["open_multidim"]
