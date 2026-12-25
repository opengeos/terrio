# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""GeoDataFrames handed to terrio as Arrow data."""

import sys
from typing import Any

from terrio import errors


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
        UnsupportedError: Without `any_type`, if a column holds times, durations or periods, for
            which terrio has no field type.
    """
    geopandas = sys.modules.get("geopandas")
    if geopandas is None or not isinstance(data, geopandas.GeoDataFrame):
        return None
    geometries = [str(name) for name, t in data.dtypes.items() if str(t) == "geometry"]
    if len(geometries) > 1:
        names = ", ".join(geometries)
        raise errors.InvalidArgumentError(f"several geometry columns ({names}): keep one")
    import pandas as pd  # type: ignore[import-untyped, import-not-found, unused-ignore]

    index = data.index
    levels: list[int] = []
    if list(index.names) != [None] or not pd.api.types.is_integer_dtype(index.dtype):
        for i, name in enumerate(index.names):
            if name is None or name not in data:
                levels.append(i)
            # The same values are there once, as `set_index(name, drop=False)` leaves them.
            elif not pd.Index(data[name]).equals(index.get_level_values(i)):
                raise errors.InvalidArgumentError(
                    f"the index and a column are both named '{name}', with other values: rename one"
                )
    try:
        import pyarrow as pa  # type: ignore[import-untyped, import-not-found, unused-ignore]

        data = data.reset_index(level=levels) if levels else data
        if not all(isinstance(name, str) for name in data.columns):
            data = data.rename(columns=str)  # Arrow warns of the others.
        table = pa.table(data.to_arrow(index=False))
    except (AttributeError, ImportError, NotImplementedError, TypeError, ValueError):
        return None
    if any_type:
        return table
    for field in table.schema:
        t = field.type
        period = getattr(t, "extension_name", "") == "pandas.period"
        if period or pa.types.is_time(t) or pa.types.is_duration(t):
            raise errors.UnsupportedError(
                f"column '{field.name}' holds {t}, which no terrio field type holds: "
                "convert it to text or to numbers"
            )
    if any(pa.types.is_struct(field.type) for field in table.schema):
        return None
    return table
