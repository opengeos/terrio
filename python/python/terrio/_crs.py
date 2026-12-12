# SPDX-FileCopyrightText: Copyright 2007, Mateusz Loskot
# SPDX-FileCopyrightText: Copyright 2008-2024, Even Rouault <even.rouault at spatialys.com>
# SPDX-FileCopyrightText: Copyright (c) 2007, Mateusz Loskot
# SPDX-FileCopyrightText: Copyright (c) 2008-2017, Even Rouault <even dot rouault at spatialys dot com>
# SPDX-FileCopyrightText: Copyright (c) 2020-2024 Brendan C. Ward and pyogrio contributors
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
#
# Derived from (translated to Python and modified):
#   GDAL v3.12.1:
#     ogr/ogrlibjsonutils.cpp
#     ogr/ogrsf_frmts/geojson/ogrgeojsonreader.cpp
#   pyogrio 0.13.0:
#     pyogrio/raw.py

"""CRS validation shared by Python dataframe and Arrow exports."""

# The attribution above follows the normalization helper moved from _read.py.
# Malformed-definition fallback and dynamic datum retention are Terrio policy,
# validated with GDAL 3.13.3 and pyproj, rather than translations of GDAL code.

import json
import re
from typing import Any

from terrio import _terrio
from terrio import errors as _terrio_errors
from terrio._warnings import warn_user

# An `init` value that refers to PROJ's built-in EPSG registry rather than a file.
_EPSG_INIT = re.compile(r"epsg:[0-9]+", re.IGNORECASE)
_WKT_HEAD = re.compile(
    r"^\s*(?:GEOGCS|PROJCS|COMPD_CS|LOCAL_CS|GEOCCS|VERT_CS|FITTED_CS|"
    r"GEOGCRS|GEOGRAPHICCRS|PROJCRS|PROJECTEDCRS|COMPOUNDCRS|BOUNDCRS|"
    r"ENGCRS|ENGINEERINGCRS|VERTCRS|VERTICALCRS|GEODCRS|GEODETICCRS|"
    r"PARAMETRICCRS|TIMECRS|"
    r"DERIVED(?:PROJ|PROJECTED|GEOG|GEOGRAPHIC|GEOD|GEODETIC|"
    r"VERT|VERTICAL|ENG|ENGINEERING|PARAMETRIC|TIME)CRS)\s*\[",
    re.IGNORECASE,
)


def _names_init_file_text(text: str) -> bool:
    """Whether PROJ parameter text holds an `init` that is not an EPSG code.

    Tokenizes PROJ parameters in a single linear pass so long whitespace runs cannot cause
    quadratic backtracking, and skips double-quoted values of non-`init` parameters while still
    checking quoted `init` values. PROJ separates parameters with whitespace or `;`, drops the
    separators around `=`, and opens a quoted value only after `=`; pyproj drops a `+` beside
    `=`.
    """
    n = len(text)
    i = 0
    while i < n:
        while i < n and (text[i].isspace() or text[i] in "+;"):
            i += 1
        if i >= n:
            break
        key_start = i
        while i < n and not text[i].isspace() and text[i] not in "+=;":
            i += 1
        key = text[key_start:i]
        while i < n and (text[i].isspace() or text[i] in "+;"):
            i += 1
        if i < n and text[i] == "=":
            i += 1
            while i < n and (text[i].isspace() or text[i] in "+;"):
                i += 1
            if i < n and text[i] == '"':
                val_start = i + 1
                end_quote = text.find('"', val_start)
                if end_quote == -1:
                    val = text[val_start:]
                    i = n
                else:
                    val = text[val_start:end_quote]
                    i = end_quote + 1
            else:
                val_start = i
                while i < n and not text[i].isspace() and text[i] not in "+;":
                    i += 1
                val = text[val_start:i]
            if key.lower() == "init" and not _EPSG_INIT.fullmatch(val):
                return True
    return False


def _is_wkt(definition: str) -> bool:
    """Whether `definition` is WKT1 or WKT2, which pyproj does not parse as PROJ parameters."""
    stripped = definition.strip()
    return stripped.endswith("]") and _WKT_HEAD.match(stripped) is not None


# Where WKT or PROJJSON holds a PROJ string: a WKT1 PROJ4 extension, a `PROJ CRS string:` remark
# (a PROJ4 extension as WKT2 and PROJJSON keep it), and a PROJ-based method's name.
_EMBEDDED_PROJ = re.compile(
    r"EXTENSION\s*[\[(][^,\[\]()]*PROJ4|PROJ CRS string:|PROJ-based operation method",
    re.IGNORECASE,
)
_EMBEDDED_PROJ_TEXT = re.compile(
    r"PROJ CRS string:|PROJ-based operation method",
    re.IGNORECASE,
)
_WKT_PROJ4_EXT = re.compile(
    r"EXTENSION\s*[\[(][^,\[\]()]*PROJ4[^,\[\]()]*,\s*",
    re.IGNORECASE,
)


def _read_wkt_quoted(text: str, start: int) -> tuple[str, int]:
    """Reads a WKT double-quoted string beginning at `start`, unescaping `""` to `"`."""
    out: list[str] = []
    n = len(text)
    i = start + 1
    while i < n:
        quote = text.find('"', i)
        if quote == -1:
            out.append(text[i:])
            return "".join(out), n
        out.append(text[i:quote])
        if quote + 1 < n and text[quote + 1] == '"':
            out.append('"')
            i = quote + 2
        else:
            return "".join(out), quote + 1
    return "".join(out), n


def _wkt_embedded_names_init_file(wkt: str) -> bool:
    """Whether an embedded PROJ string inside WKT has an `init` that is not an EPSG code.

    Extracts and decodes each embedded WKT string literal before tokenizing so closing WKT
    delimiters (such as `"]]`) are not attached to a terminal `+init=epsg:<code>` value.
    """
    n = len(wkt)
    for ext in _WKT_PROJ4_EXT.finditer(wkt):
        pos = ext.end()
        if pos < n and wkt[pos] == '"':
            val, _ = _read_wkt_quoted(wkt, pos)
        else:
            end = pos
            while end < n and wkt[end] not in ",])":
                end += 1
            val = wkt[pos:end]
        if _names_init_file_text(val):
            return True
    i = 0
    while i < n:
        quote = wkt.find('"', i)
        if quote == -1:
            break
        val, i = _read_wkt_quoted(wkt, quote)
        match = _EMBEDDED_PROJ_TEXT.search(val)
        if match is not None and _names_init_file_text(val[match.start() :]):
            return True
    return False


def _embedded_names_init_file(text: str) -> bool:
    """Whether a PROJ string held in decoded PROJJSON text has an `init` that is not an EPSG code.

    PROJ parses a projected CRS's PROJ4 extension when it reads WKT, and uses a PROJ4 extension
    or a PROJ-based method when it builds an operation from the CRS. The text is tokenized once,
    from its first such PROJ string on.
    """
    match = _EMBEDDED_PROJ.search(text)
    return match is not None and _names_init_file_text(text[match.start() :])


def _json_strings(value: Any) -> list[str]:
    """Every string value in decoded JSON.

    Args:
        value: The decoded JSON.

    Returns:
        list: The strings, nested ones included.
    """
    strings: list[str] = []
    stack = [value]
    while stack:
        item = stack.pop()
        if isinstance(item, str):
            strings.append(item)
        elif isinstance(item, dict):
            stack.extend(item.values())
        elif isinstance(item, list):
            stack.extend(item)
    return strings


def names_init_file(definition: str) -> bool:
    """Whether pyproj would give PROJ a definition whose `init` names a file.

    PROJ opens FILE to expand `+init=FILE:KEY`, whatever it is: a local file, a device, or a
    FIFO or pipe, on which the read blocks. `+init=epsg:<code>` is looked up in PROJ's database.
    pyproj hands PROJ a definition in PROJ parameters when it holds `=` (a PROJ string, spaces
    around `=` tolerated by PROJ) or is a JSON object with a `proj` or `init` key (whose values
    pyproj joins into PROJ parameters). WKT definitions and PROJJSON objects are not PROJ strings,
    but the PROJ strings they hold are checked: a PROJ4 extension, or the `PROJ CRS string:` remark
    that keeps one, and a PROJ-based method's name.

    Args:
        definition: A stored CRS definition.

    Returns:
        bool: True when the definition has an `init` parameter that is not an EPSG code.
    """
    if _is_wkt(definition):
        return _wkt_embedded_names_init_file(definition)
    if "{" in definition:
        try:
            params = json.loads(definition, strict=False)
        except (ValueError, RecursionError):
            params = None
        if isinstance(params, dict):
            if "proj" not in params and "init" not in params:
                return any(_embedded_names_init_file(text) for text in _json_strings(params))
            parts = []
            for key, value in params.items():
                if isinstance(value, (list, tuple)):
                    value = ",".join(str(item) for item in value)
                if value is None or str(value) == "True":
                    parts.append(f"+{key}")
                elif str(value) != "False":
                    parts.append(f"+{key}={value}")
            return _names_init_file_text(" ".join(parts))
    return _names_init_file_text(definition)


def dataframe_crs(
    crs: str | None, normalize: bool = True, fallback: str | None = None
) -> str | None:
    """The CRS as pyogrio gives it.

    `EPSG:<code>` when GDAL identifies an EPSG code, otherwise GDAL's WKT1 (here PROJ's
    `WKT1_GDAL` export, which names axes as GDAL does), when it preserves the
    definition. Dynamic and WKT2-only definitions retain their original representation.

    An `EPSG:<code>` that terrio knows is given as it is, without pyproj. A definition pyproj
    cannot parse, an `EPSG:<code>` neither knows included, is `None`, with a warning that quotes
    it, since a GeoDataFrame refuses it; without pyproj, or with one that fails to import, the
    first safe definition (`crs`, or `fallback` if `crs` was rejected) is given as it is. A
    definition whose `init` names a file (`+init=FILE:KEY`, see `names_init_file`) is never given
    to pyproj nor returned: it counts as one that cannot be parsed. With ``normalize=False``, only
    validate it and return its original representation. A stored fallback is tried before warning
    when the preferred authority code or definition cannot be parsed.
    """
    if crs is None:
        return crs
    # terrio identified the code, or a `.prj` names one terrio knows: no need for pyproj. An
    # `EPSG:<digits>` reference is looked up in terrio's database, never read as a file name.
    if re.fullmatch(r"EPSG:[0-9]{1,9}", crs):
        try:
            _terrio.crs_info(crs)
        except _terrio_errors.CRSError:
            pass
        else:
            return crs
    stored = (crs, fallback) if fallback and fallback != crs else (crs,)
    # A stored definition must not make PROJ open the file it names.
    candidates = [c for c in stored if not names_init_file(c)]
    parsed = None
    if candidates:
        try:
            from pyproj import CRS
        except Exception:  # noqa: BLE001
            return candidates[0]
        for candidate in candidates:
            try:
                parsed = CRS.from_user_input(candidate)
            except Exception:  # noqa: BLE001
                continue
            crs = candidate
            break
    if parsed is None:
        # Report one failure only after every available definition was rejected.
        quoted = "".join(c if c.isprintable() else " " for c in crs.strip()[:80])
        warn_user(
            f"the layer's CRS definition cannot be parsed ('{quoted}'): it is read without a CRS",
        )
        return None
    if not normalize or crs.startswith("EPSG:"):
        return crs
    try:
        datum = parsed.datum
        if datum is not None and datum.type_name.startswith("Dynamic"):
            # WKT1 can silently discard a dynamic datum's frame reference epoch.
            return crs
        return parsed.to_wkt("WKT1_GDAL") or crs
    except Exception:  # noqa: BLE001
        # A valid WKT2-only CRS remains usable even if WKT1 cannot express it.
        return crs
