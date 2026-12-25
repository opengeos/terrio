# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""GeoDataFrames handed to terrio as Arrow data."""

import sys
from typing import Any

from terrio import errors

_I64_MAX = (1 << 63) - 1


def _has_struct(t: Any, pa: Any) -> bool:
    """Whether an Arrow type is a struct or nests one inside lists, maps or dictionaries."""
    if pa.types.is_struct(t):
        return True
    if pa.types.is_map(t):
        return _has_struct(t.key_type, pa) or _has_struct(t.item_type, pa)
    if pa.types.is_dictionary(t) or hasattr(t, "value_type"):
        return _has_struct(t.value_type, pa)
    return False


def _same_index_values(col: Any, level: Any, pd: Any) -> bool:
    """Whether a column and an index level hold the same values and null positions."""
    left = pd.Index(col)
    if left.dtype == level.dtype and left.equals(level):
        return True
    if len(left) != len(level):
        return False
    left_na = pd.isna(left)
    right_na = pd.isna(level)
    if not (left_na == right_na).all():
        return False
    for a, b in zip(left[~left_na].tolist(), level[~right_na].tolist(), strict=True):
        if isinstance(a, bool) != isinstance(b, bool):
            return False
        eq = a == b
        if not (isinstance(eq, bool) and eq):
            return False
    return True


def _has_uint64_overflow(col: Any, pa: Any) -> bool:
    """Whether a uint64 (or dictionary of uint64) column holds a value above signed 64-bit max."""
    import pyarrow.compute as pc  # type: ignore[import-untyped, import-not-found, unused-ignore]

    if pa.types.is_dictionary(col.type):
        for chunk in getattr(col, "chunks", (col,)):
            used = chunk.dictionary.take(pc.unique(chunk.indices.drop_null()))
            if len(used) and _has_uint64_overflow(used, pa):
                return True
        return False
    return bool(len(col) and (m := pc.max(col).as_py()) is not None and m > _I64_MAX)


def arrow_table(data: Any, any_type: bool = False) -> Any:
    """A GeoDataFrame as an Arrow table, its index a column when `GeoDataFrame.to_file` writes it.

    Args:
        data: Any object.
        any_type: Take columns no terrio field type holds too, for an output that keeps Arrow types.

    Returns:
        pyarrow.Table | None: The attributes and the geometries, as WKB. None when `data` has to go
            through its `__geo_interface__`: it is not a GeoDataFrame, GeoPandas is older than 1.0,
            pyarrow is not installed, or a column holds values Arrow has no one type for, or
            dicts without `any_type`.

    Raises:
        InvalidArgumentError: If there are several geometry columns, or the index and a column have
            one name and other values.
        UnsupportedError: Without `any_type`, if a column holds times, durations, periods, or
            unsigned 64-bit integers above 2**63 - 1, for which terrio has no field type.
    """
    geopandas = sys.modules.get("geopandas")
    if geopandas is None or not isinstance(data, geopandas.GeoDataFrame):
        return None
    geometries = [str(name) for name, t in data.dtypes.items() if str(t) == "geometry"]
    if len(geometries) > 1:
        names = ", ".join(geometries)
        raise errors.InvalidArgumentError(f"several geometry columns ({names}): keep one")
    if not hasattr(data, "to_arrow"):
        return None
    try:
        import pyarrow as pa  # type: ignore[import-untyped, import-not-found, unused-ignore]
    except ImportError:
        return None
    import pandas as pd  # type: ignore[import-untyped, import-not-found, unused-ignore]

    index = data.index
    levels: list[int] = []
    if list(index.names) != [None] or not pd.api.types.is_integer_dtype(index.dtype):
        for i, name in enumerate(index.names):
            if name is None or name not in data:
                levels.append(i)
            # The same values are there once, as `set_index(name, drop=False)` leaves them.
            elif not _same_index_values(data[name], index.get_level_values(i), pd):
                raise errors.InvalidArgumentError(
                    f"the index and a column are both named '{name}', with other values: rename one"
                )
    try:
        data = data.reset_index(level=levels) if levels else data
        if not all(isinstance(name, str) for name in data.columns):
            data = data.rename(columns=str)  # Arrow warns of the others.
        table = pa.table(data.to_arrow(index=False))
    except (AttributeError, ImportError, NotImplementedError, TypeError, ValueError) as exc:
        if any_type:
            from terrio._warnings import warn_user

            warn_user(
                f"GeoDataFrame could not be exported via Arrow ({exc}); "
                "falling back to __geo_interface__, which does not preserve Arrow column types"
            )
        return None
    if any_type:
        return table
    for i, field in enumerate(table.schema):
        t = field.type
        while pa.types.is_dictionary(t):
            t = t.value_type
        period = getattr(t, "extension_name", "") == "pandas.period"
        if period or pa.types.is_time(t) or pa.types.is_duration(t):
            raise errors.UnsupportedError(
                f"column '{field.name}' holds {t}, which no terrio field type holds: "
                "convert it to text or to numbers"
            )
        if pa.types.is_uint64(t) and _has_uint64_overflow(table.column(i), pa):
            raise errors.UnsupportedError(
                f"column '{field.name}' holds uint64 values above {_I64_MAX}, "
                "which no terrio integer field holds: convert it to text"
            )
    if any(_has_struct(field.type, pa) for field in table.schema):
        return None
    return table
