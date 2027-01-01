# Written to match the behavior of:
#   rasterio 1.5.2:
#     rasterio/
# No code is translated from these sources.

"""Coordinate reference systems, with rasterio's `CRS` class.

CRSs are parsed and identified by terrio (EPSG codes, WKT, PROJ strings); WKT exported for an EPSG
code is the WKT1 that GDAL writes. With pyproj installed, a CRS read from WKT2 exports GDAL's
WKT1, and `to_dict(projjson=True)` returns PROJ's PROJJSON: both as the PROJ that pyproj bundles
writes them, which is rasterio's when the versions match. Without pyproj, terrio writes the
PROJJSON GDAL 3.12.1 writes for the geographic and projected CRSs it models, and raises
`CRSError` for others.
"""

from __future__ import annotations

import json
import numbers
import re
import warnings
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from terrio import _terrio
from terrio._crs import names_init_file
from terrio._warnings import warn_user
from terrio.errors import CRSError as _NativeCRSError
from terrio.rio.enums import WktVersion
from terrio.rio.errors import CRSError

# An authority code (`EPSG:4326`, `ESRI:54009`, `OGC:CRS84`), which GDAL resolves through PROJ's
# database.
_AUTHORITY_CODE = re.compile(r"^\s*[A-Za-z]\w*:\w+\s*$")


def _pyproj() -> Any:
    """pyproj, when installed: terrio writes PROJJSON, and WKT1 from WKT2, through its PROJ.

    Returns:
        module | None: pyproj, or None.
    """
    try:
        import pyproj
    except ImportError:
        return None
    return pyproj


@dataclass(frozen=True)
class Axis:
    """One axis of a CRS's coordinate system, matching pyproj's ``Axis`` attributes."""

    name: str
    abbrev: str
    direction: str
    unit_name: str
    unit_conversion_factor: float


class CRS(Mapping[str, Any]):
    """A coordinate reference system.

    Create one with `CRS.from_epsg()`, `CRS.from_string()`, `CRS.from_wkt()` or
    `CRS.from_user_input()`. A CRS compares equal to another describing the same system, and to
    strings and EPSG codes defining it.
    """

    # The definition GDAL resolves through PROJ's database (an authority code, or `+init=`), as
    # rasterio's CRSs from codes are; None for CRSs from WKT or PROJ parameters, datasets' CRSs,
    # copies and unpickled CRSs, which rasterio reads back from WKT.
    _database: str | None = None

    def __init__(self, initialdata: Any = None, **kwargs: Any) -> None:
        """Creates a CRS from PROJ parameters (deprecated rasterio style) or another CRS.

        Args:
            initialdata: A CRS, a mapping of PROJ parameters, or None.
            **kwargs: PROJ parameters.

        Raises:
            CRSError: If the parameters do not define a CRS.
        """
        self._info: dict[str, Any] = {}
        self._input = ""
        self._from_file = False
        if isinstance(initialdata, CRS):
            self._info = dict(initialdata._info)
            self._input = initialdata._input
            self._from_file = initialdata._from_file
            return
        params = dict(initialdata or {})
        params.update(kwargs)
        if params:
            other = CRS.from_dict(params)
            self._info, self._input, self._from_file = other._info, other._input, other._from_file
            self._database = other._database

    @classmethod
    def _from(cls, definition: str) -> CRS:
        """A CRS from a definition terrio parses.

        Args:
            definition: An `EPSG:n` code, WKT or PROJ string.

        Returns:
            CRS: The CRS.

        Raises:
            CRSError: If terrio cannot parse it.
        """
        try:
            info = _terrio.crs_info(definition)
        except Exception as err:
            raise CRSError(f"The definition '{definition}' is not recognized: {err}") from err
        crs = cls()
        crs._info = dict(info)
        crs._input = definition
        if _AUTHORITY_CODE.match(definition):
            crs._database = definition.strip()
        crs._from_file = False
        return crs

    @classmethod
    def _from_dataset(cls, value: Any) -> CRS:
        """A dataset's CRS, which GDAL reads back from the dataset rather than PROJ's database.

        Args:
            value: Anything `from_user_input` accepts.

        Returns:
            CRS: The CRS.
        """
        crs = cls.from_user_input(value)
        if crs._database is None:
            return crs
        out = cls()
        out._info, out._input = dict(crs._info), crs._input
        return out

    @classmethod
    def from_epsg(cls, code: int | str) -> CRS:
        """A CRS from an EPSG code.

        Args:
            code: The code, such as 4326.

        Returns:
            CRS: The CRS.

        Raises:
            CRSError: If the code is not valid.
        """
        try:
            n = int(code)
        except (TypeError, ValueError) as err:
            raise CRSError(f"Invalid EPSG code: {code!r}") from err
        if n <= 0:
            raise CRSError("EPSG codes are positive integers")
        return cls._from(f"EPSG:{n}")

    @classmethod
    def from_authority(cls, auth_name: str, code: int | str) -> CRS:
        """A CRS from an authority and code.

        Args:
            auth_name: The authority, such as `EPSG`.
            code: The code.

        Returns:
            CRS: The CRS.
        """
        return cls._from(f"{auth_name}:{code}")

    @classmethod
    def from_wkt(cls, wkt: str, morph_from_esri_dialect: bool = False) -> CRS:
        """A CRS from WKT.

        Args:
            wkt: WKT1 or WKT2.
            morph_from_esri_dialect: Unused.

        Returns:
            CRS: The CRS.

        Raises:
            CRSError: If the text is not valid WKT.
        """
        if not isinstance(wkt, str):
            raise ValueError("A string is expected")
        if not _terrio.crs_is_wkt(wkt):
            raise CRSError(f"Invalid WKT: {wkt[:80]}")
        return cls._from(wkt)

    @classmethod
    def from_proj4(cls, proj: str) -> CRS:
        """A CRS from a PROJ string.

        Args:
            proj: A PROJ string such as `+proj=utm +zone=33 +datum=WGS84`.

        Returns:
            CRS: The CRS.

        Raises:
            CRSError: The definition is invalid, including a non-boolean value on a flag.
        """
        m = re.search(r"\+init=epsg:(\d+)", proj, re.IGNORECASE)
        if m and not names_init_file(proj):
            # GDAL hands `+init=` to PROJ, whose PROJJSON differs from the EPSG code's. Not when
            # another `init` names a file, which PROJ would open.
            crs = cls._from(proj)
            crs._database = proj.strip()
            return crs
        return cls._from(proj)

    @classmethod
    def from_dict(cls, initialdata: Mapping[str, Any] | None = None, **kwargs: Any) -> CRS:
        """A CRS from PROJ parameters.

        Args:
            initialdata: A mapping such as `{"init": "epsg:4326"}` or `{"proj": "utm", ...}`.
            **kwargs: More parameters.

        Returns:
            CRS: The CRS.

        Raises:
            CRSError: If the parameters do not define a CRS.
        """
        params = dict(initialdata or {})
        params.update(kwargs)
        if not params:
            raise CRSError("CRS is empty or invalid")
        parts = []
        for k, v in params.items():
            if v is True:
                parts.append(f"+{k}")
            elif v is False:
                if "init" in params:
                    parts.append(f"+{k}=False")
                continue
            else:
                parts.append(_format_proj_token(k, v))
        proj = " ".join(parts)
        if "init" in params:
            try:
                _terrio.proj_boolean_parameters(proj)
            except Exception as err:
                raise CRSError(f"Invalid CRS initialization flags: {err}") from err
            return cls.from_user_input(str(params["init"]))
        return cls.from_proj4(proj)

    @classmethod
    def from_string(cls, value: str, morph_from_esri_dialect: bool = False) -> CRS:
        """A CRS from a string: an authority code, WKT, PROJ or PROJJSON string.

        Args:
            value: The string.
            morph_from_esri_dialect: Unused.

        Returns:
            CRS: The CRS.

        Raises:
            CRSError: If the string is empty or not valid.
        """
        if not value:
            raise CRSError(f"CRS is empty or invalid: {value!r}")
        value = value.strip()
        m = re.match(r"^(?:\+init=)?epsg:(\d+)$", value, re.IGNORECASE)
        if m:
            return cls.from_proj4(value) if value.startswith("+") else cls.from_epsg(m.group(1))
        if value.startswith("{"):
            return cls._from(value)
        if value.lstrip().startswith("+") or "+proj=" in value:
            return cls.from_proj4(value)
        if re.match(r"^[A-Z]+\[", value.lstrip(), re.IGNORECASE):
            return cls.from_wkt(value)
        return cls._from(value)

    @classmethod
    def from_user_input(cls, value: Any, morph_from_esri_dialect: bool = False) -> CRS:
        """A CRS from any supported input.

        Args:
            value: A `CRS`, an EPSG code (an int or a NumPy integer, not a bool), a string, a
                mapping of PROJ parameters, or an object with a `to_wkt()` method (such as a
                pyproj CRS).
            morph_from_esri_dialect: Unused.

        Returns:
            CRS: The CRS.

        Raises:
            CRSError: If the input is not a CRS.
        """
        if isinstance(value, CRS):
            return value
        # NumPy integers too, as file attributes such as NetCDF's are decoded. `np.bool_` is not
        # an `Integral`.
        if isinstance(value, numbers.Integral) and not isinstance(value, bool):
            return cls.from_epsg(int(value))
        if isinstance(value, Mapping):
            return cls.from_dict(value)
        if isinstance(value, str):
            return cls.from_string(value)
        if hasattr(value, "to_wkt"):
            return cls.from_wkt(value.to_wkt())
        raise CRSError(f"CRS is invalid: {value!r}")

    # Properties.

    @property
    def wkt(self) -> str:
        """The WKT1 definition.

        Returns:
            str: The WKT, or an empty string for an empty CRS.
        """
        return str(self._info.get("wkt") or "")

    def _ensure_info(self, key: str) -> Any:
        """Reads a field from ``_info``, refreshing once from Rust for older pickled CRSs."""
        if key not in self._info and self._info:
            for definition in (self._input, self._info.get("wkt")):
                if isinstance(definition, str) and definition.strip():
                    try:
                        refreshed = dict(_terrio.crs_info(definition))
                        for k, v in refreshed.items():
                            self._info.setdefault(k, v)
                        break
                    except Exception:
                        continue
        return self._info.get(key)

    @property
    def _has_explicit_transform(self) -> bool:
        """Whether the definition carries TOWGS84, BOUNDCRS, or ABRIDGEDTRANSFORMATION."""
        return bool(self._ensure_info("has_explicit_transform"))

    @property
    def is_valid(self) -> bool:
        """Whether the CRS is defined.

        Returns:
            bool: True when not empty.
        """
        return bool(self._info)

    @property
    def is_geographic(self) -> bool:
        """Whether the CRS is geographic (longitude and latitude).

        Returns:
            bool: True for geographic CRSs.
        """
        return bool(self._info.get("is_geographic"))

    @property
    def is_projected(self) -> bool:
        """Whether the CRS is projected.

        Returns:
            bool: True for projected CRSs.
        """
        if not self.is_valid:
            return False
        return bool(self._ensure_info("is_projected"))

    @property
    def is_epsg_code(self) -> bool:
        """Whether the CRS is known by an EPSG code.

        Returns:
            bool: True when it has one (not for an ESRI code such as `ESRI:54009`).
        """
        return self.to_epsg() is not None

    @property
    def axis_info(self) -> list[Axis]:
        """The axes of the CRS's coordinate system in authority or definition order.

        Covers every CRS terrio knows (including dynamic CRSs, compound CRSs, 3D CRSs,
        vertical CRSs, geocentric CRSs, polar projections, WKT, and PROJ definitions).

        Returns:
            list[Axis]: Each axis with ``name``, ``abbrev``, ``direction``, ``unit_name``, and
            ``unit_conversion_factor``. Empty for an empty CRS.
        """
        axes = self._info.get("axes")
        if axes is None:
            # A CRS pickled before `axes` joined its state: compute them from its definition.
            axes = self._recomputed_axes()
            if axes:
                self._info["axes"] = axes
        return [Axis(*a) for a in axes]

    def _recomputed_axes(self) -> list[tuple[str, str, str, str, float]]:
        """The axes of a CRS whose state has none, from its input or its WKT.

        Returns:
            list: Each axis as a ``(name, abbrev, direction, unit_name,
            unit_conversion_factor)`` tuple; empty for an empty CRS or one terrio cannot read.
        """
        for definition in (self._input, self._info.get("wkt")):
            if isinstance(definition, str) and definition.strip():
                try:
                    return list(_terrio.crs_info(definition).get("axes", ()))
                except Exception:
                    continue
        return []

    def _unit(self) -> tuple[str, float] | None:
        """The horizontal unit `(name, factor)` from Rust's parsed CRS metadata.

        Returns:
            tuple | None: `(name, factor)`.
        """
        if not self.is_valid:
            return None
        unit = self._ensure_info("horizontal_unit")
        if unit is None:
            return None
        return (str(unit[0]), float(unit[1]))

    @property
    def linear_units(self) -> str:
        """The name of the linear unit, or `unknown` for a geographic CRS.

        Returns:
            str: The unit name, such as `metre`.
        """
        if not self.is_projected:
            return "unknown"
        u = self._unit()
        return u[0] if u else "unknown"

    @property
    def linear_units_factor(self) -> tuple[str, float]:
        """The linear unit and its size in metres.

        Returns:
            tuple: `(name, metres)`.

        Raises:
            CRSError: If the CRS is not projected.
        """
        if not self.is_projected:
            raise CRSError("Linear units factor is not defined for non projected CRS")
        u = self._unit()
        if u is None:
            raise CRSError("No linear units found")
        return u

    @property
    def units_factor(self) -> tuple[str, float]:
        """The unit of the CRS's axes and its size (metres or radians).

        Returns:
            tuple: `(name, factor)`.

        Raises:
            CRSError: If the unit is unknown.
        """
        u = self._unit()
        if u is None:
            raise CRSError("Units factor is not defined")
        return u

    @property
    def data(self) -> dict[str, Any]:
        """The PROJ parameters of the CRS.

        Returns:
            dict: The parameters.
        """
        return self.to_dict()

    # Conversions.

    def to_epsg(self, confidence_threshold: int = 70) -> int | None:
        """The EPSG code of the CRS, when it has one.

        Args:
            confidence_threshold: Unused: terrio identifies codes by their definition.

        Returns:
            int | None: The code.
        """
        code = self._info.get("epsg")
        # A compound reference (`urn:ogc:def:crs,crs:EPSG::2154,crs:EPSG::5720`) keeps its
        # components' WKT; its code is the compound's, as PROJ identifies it and a layer reports.
        wkt = self.wkt
        compound = wkt.lstrip().upper().startswith(("COMPD_CS", "COMPOUNDCRS"))
        if code is None and (self._info.get("proj4") or compound) and wkt:
            try:
                code = _terrio.crs_info(wkt).get("epsg")
            except Exception:
                code = None
        return int(code) if code is not None else None

    def to_authority(self, confidence_threshold: int = 70) -> tuple[str, str] | None:
        """The authority and code of the CRS.

        Args:
            confidence_threshold: Unused.

        Returns:
            tuple | None: An authority/code pair, including `("IAU_2015", "49900")`.
        """
        code = self.to_epsg()
        if code is not None:
            return ("EPSG", str(code))
        esri = self._info.get("esri")
        if esri is not None:
            return ("ESRI", str(esri))
        authority = self._info.get("authority")
        if authority is not None:
            return (authority[0], str(authority[1]))
        m = re.match(r"^\s*([A-Za-z]+):(\d+)\s*$", self._input)
        if m:
            return (m.group(1).upper(), m.group(2))
        return None

    def to_wkt(self, morph_to_esri_dialect: bool = False, version: Any = None) -> str:
        """The WKT definition.

        Args:
            morph_to_esri_dialect: Unused.
            version: Only WKT1 (`WKT1_GDAL`, the default) is supported.

        Returns:
            str: The WKT.

        Raises:
            CRSError: If another WKT version is asked for.
        """
        if version is not None:
            v = WktVersion(version) if not isinstance(version, WktVersion) else version
            if v not in (WktVersion.WKT1_GDAL, WktVersion.WKT1):
                raise CRSError(f"terrio.rio writes WKT1 only, not {v.value}")
        if self._ensure_info("is_wkt2"):
            # GDAL exports a CRS read from WKT2 as WKT1_GDAL, axes included: PROJ's export,
            # through pyproj when it is installed (else the WKT2 is returned as given).
            wkt1 = self.__dict__.get("_wkt1")
            if wkt1 is None:
                wkt1 = ""
                pyproj = _pyproj()
                if pyproj is not None:
                    try:
                        crs = pyproj.CRS.from_wkt(self.wkt)
                        wkt1 = crs.to_wkt("WKT1_GDAL", output_axis_rule=True) or ""
                    except Exception:  # noqa: BLE001 - PROJ cannot write it as WKT1
                        wkt1 = ""
                else:
                    try:
                        wkt1 = _terrio.crs_to_wkt1_strict(self.wkt) or ""
                    except Exception:  # noqa: BLE001 - native WKT1 export unavailable
                        wkt1 = ""
                self._wkt1 = wkt1
            if wkt1:
                return wkt1
        return self.wkt

    def to_string(self) -> str:
        """The CRS as a string: `EPSG:n` (or `ESRI:n`) when it has a code, else its WKT.

        Returns:
            str: The string.
        """
        auth = self.to_authority()
        if auth:
            return ":".join(auth)
        return self.to_wkt() or self.to_proj4()

    def to_proj4(self) -> str:
        """The CRS as a PROJ string, with enabled boolean flags written without values.

        Uses GDAL 3.13.3's PROJ export (``OSRExportToProj4`` via
        ``terrio._terrio.crs_to_proj4_gdal``), preserving user-supplied PROJ definitions
        and validated WKT ``PROJ4`` extensions. Named PROJ datums (``WGS84``, ``NAD83``,
        ``NAD27``), GDAL's single-area ``+towgs84`` shifts, and explicit WKT ``TOWGS84``
        operations are kept; other datums retain only their ellipsoid, so use WKT,
        PROJJSON or an authority code to preserve datum identity and operation selection.
        Returns an empty string where GDAL writes none (such as engineering CRSs,
        Lambert Conic Conformal (West Orientated), Polar Stereographic (variant C), or
        Tunisia Mining Grid). For custom definitions that the native GDAL exporter cannot
        parse, falls back to the WKT1 parameter parser. ``terrio._terrio.crs_to_proj4``
        writes the string PROJ 9.9.1 writes (``pyproj.CRS.to_proj4()``), ``None`` when
        PROJ has none.

        Returns:
            str: The PROJ string.

        Warns:
            UserWarning: A named datum is reduced to its ellipsoid without its operations.
        """
        return " ".join(
            _format_proj_token(key, value)
            for key, value in self._proj_parameters().items()
            if value is not False
        )

    def _construction_definition(self) -> str:
        """The definition captured at construction: a file's WKT, not the file read again."""
        if self._from_file and isinstance(self._info.get("wkt"), str):
            return self._info["wkt"]
        return self._input

    def to_projjson(self) -> str:
        """The CRS as PROJJSON v0.7.

        Returns:
            str: The PROJJSON.

        Raises:
            CRSError: If terrio would describe the CRS wrongly in PROJJSON.
        """
        definition = self._construction_definition()
        try:
            return _terrio.crs_to_projjson(definition)
        except Exception as err:
            raise CRSError(f"No PROJJSON for '{self._input}': {err}") from err

    def to_wkt1_strict(self) -> str | None:
        """The CRS in WKT 1 without GDAL's ``EXTENSION["PROJ4", ...]``.

        As PROJ 9.9.1 exports ``WKT1_GDAL``, for formats whose readers ignore the extension
        (a ``.prj`` file).

        Returns:
            str | None: The WKT 1, or None where WKT 1 needs the extension (a datum grid, an
                axis order or parameter it has no node for) or PROJ writes no WKT 1 (a
                geographic 3D CRS, Equal Earth). Web Mercator keeps GDAL's extension under
                its code.

        Raises:
            CRSError: If the CRS cannot be parsed.
        """
        definition = self._construction_definition()
        try:
            return _terrio.crs_to_wkt1_strict(definition)
        except Exception as err:
            raise CRSError(f"No WKT 1 for '{self._input}': {err}") from err

    def to_dict(self, projjson: bool = False) -> dict[str, Any]:
        """The CRS as PROJ parameters, or as PROJJSON.

        Args:
            projjson: Return PROJJSON, as PROJ writes it for the CRS GDAL builds: PROJ's database
                object for a CRS from an authority code (with its area, bbox and scope), else the
                CRS read from its WKT (as rasterio's `CRS.from_wkt` and datasets' CRSs give it).
                Through pyproj when it is installed; otherwise terrio writes it as GDAL 3.12.1
                (PROJ 9.7.1) does, for the geographic and projected CRSs it models.

        Returns:
            dict: The parameters, or the PROJJSON document. Returns an empty parameter
                dictionary where GDAL writes no PROJ string. Falls back to the WKT1
                parameter parser only for custom definitions that the native GDAL exporter
                cannot parse. Named PROJ datums, GDAL's single-area ``towgs84`` shifts and
                explicit WKT ``TOWGS84`` operations are kept; other datums retain only
                their ellipsoid. Use WKT, PROJJSON or an authority code to retain their
                identity and operation selection.

        Warns:
            UserWarning: PROJ parameter export omits a named datum's identity and operations.

        Raises:
            CRSError: If PROJJSON is asked for, pyproj is not installed, and terrio cannot write
                this CRS as GDAL does (a CRS from a PROJ string or from a non-EPSG authority code,
                or one of a kind terrio does not model): PROJ parameters are never returned in
                its place.
        """
        if projjson and self.is_valid:
            pyproj = _pyproj()
            if pyproj is not None:
                try:
                    with warnings.catch_warnings():
                        warnings.simplefilter("ignore", FutureWarning)  # pyproj on `+init=`
                        if self._database is not None:
                            crs = pyproj.CRS.from_user_input(self._database)
                        else:
                            crs = pyproj.CRS.from_wkt(self.wkt)
                    return dict(crs.to_json_dict())
                except Exception:  # noqa: BLE001 - rasterio returns {} when PROJ cannot
                    return {}
            return self._native_projjson()
        return self._proj_parameters()

    def _proj_parameters(self) -> dict[str, Any]:
        """Export PROJ parameters without modifying the source definition.

        Returns:
            dict: The representable PROJ parameters.
        """
        if not self.is_valid:
            return {}
        proj4 = self._info.get("proj4")
        if proj4:
            return _proj_dict(proj4)
        definition = self._construction_definition()
        cached = self.__dict__.get("_gdal_proj4")
        if cached is None or cached[0] != definition:
            try:
                gdal_proj4 = _terrio.crs_to_proj4_gdal(definition)
                cached = (definition, True, gdal_proj4)
            except _NativeCRSError:
                cached = (definition, False, None)
            self._gdal_proj4 = cached
        if cached[1]:
            if not cached[2]:
                return {}
            params = _proj_dict(cached[2])
            if not any(key in params for key in ("datum", "towgs84", "nadgrids")):
                datum_name = self._ensure_info("datum_name")
                if datum_name and not _is_unnamed_or_ellipsoid_datum(datum_name):
                    warn_user(
                        f"PROJ parameters retain the ellipsoid but omit datum '{datum_name}' "
                        "and its coordinate operations; use to_wkt() or an authority code "
                        "to preserve datum identity"
                    )
            return params
        return {}

    def _native_projjson(self) -> dict[str, Any]:
        """The PROJJSON GDAL writes for the CRS, written by terrio (without pyproj).

        Returns:
            dict: The PROJJSON document.

        Raises:
            CRSError: If terrio cannot write the CRS as GDAL does.
        """
        if self._database is not None:
            m = re.match(r"^\s*EPSG:(\d+)\s*$", self._database, re.IGNORECASE)
            if m is None:
                # GDAL builds `+init=`, ESRI and OGC codes through PROJ otherwise than terrio.
                raise CRSError(f"PROJJSON of '{self._database}' needs pyproj")
            definition, database = f"EPSG:{m.group(1)}", True
        elif self._input.lstrip().startswith("+") or (
            "+proj=" in self._input and not re.match(r"^\s*[A-Za-z_]+\s*[\[(]", self._input)
        ):
            # GDAL describes a CRS from a PROJ string as PROJ builds it, not from WKT (WKT may hold
            # a PROJ string in an `EXTENSION`).
            raise CRSError("PROJJSON of a CRS from a PROJ string needs pyproj")
        else:
            definition, database = self.wkt, False
        try:
            return dict(json.loads(_terrio.crs_projjson(definition, database)))
        except CRSError:
            raise
        except Exception as err:
            raise CRSError(str(err)) from err

    # Comparison.

    def equals(self, other: object, ignore_axis_order: bool = False) -> bool:
        """Whether two CRSs describe the same coordinate reference system.

        Matches GDAL 3.12.1 (``OSRIsSameEx`` with ``IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=NO``
        by default, or ``=YES`` when ``ignore_axis_order`` is True).

        Args:
            other: A `CRS` or anything `from_user_input` accepts.
            ignore_axis_order: Treat CRSs that differ only in axis order (such as
                ``EPSG:4326`` and ``OGC:CRS84``) as equal.

        Returns:
            bool: True when they describe the same system.
        """
        try:
            o = CRS.from_user_input(other)
        except Exception:
            return False
        if not self.is_valid or not o.is_valid:
            return self.is_valid == o.is_valid
        try:
            return bool(
                _terrio.crs_equals(
                    self._construction_definition(),
                    o._construction_definition(),
                    ignore_axis_order,
                )
            )
        except _NativeCRSError:
            return bool(self.wkt and self.wkt == o.wkt)

    def __eq__(self, other: object) -> bool:
        """Whether two CRSs are the same, including axis order.

        Args:
            other: A `CRS` or anything `from_user_input` accepts.

        Returns:
            bool: True when they describe the same system.
        """
        return self.equals(other, ignore_axis_order=False)

    def __hash__(self) -> int:
        """The hash of the WKT representation.

        Note:
            Because ``__eq__`` compares CRSs semantically across equivalent WKT
            spellings, two equal CRSs with distinct WKT strings may produce
            different hashes.

        Returns:
            int: The hash.
        """
        return hash(self.to_wkt())

    def __bool__(self) -> bool:
        """Whether the CRS is defined.

        Returns:
            bool: True when not empty.
        """
        return self.is_valid

    def __str__(self) -> str:
        """The CRS as a string.

        Returns:
            str: See `to_string`.
        """
        return self.to_string()

    def __repr__(self) -> str:
        """The representation.

        Returns:
            str: `CRS.from_epsg(n)` or `CRS.from_wkt(...)`.
        """
        code = self.to_epsg()
        if code is not None:
            return f"CRS.from_epsg({code})"
        return f"CRS.from_wkt('{self.wkt}')"

    def __getstate__(self) -> dict[str, Any]:
        """The state to pickle.

        Returns:
            dict: The state.
        """
        return {"info": self._info, "input": self._input, "from_file": self._from_file}

    def __setstate__(self, state: dict[str, Any]) -> None:
        """Restores a pickled state.

        Args:
            state: The state.
        """
        self._info = state["info"]
        self._input = state["input"]
        self._from_file = state.get("from_file", False)

    def __copy__(self) -> CRS:
        """A copy.

        Returns:
            CRS: The copy.
        """
        return CRS(self)

    # Mapping interface over the PROJ parameters, as rasterio's CRS.

    def __getitem__(self, item: str) -> Any:
        """A PROJ parameter.

        Args:
            item: The parameter name.

        Returns:
            The value.
        """
        return self.data[item]

    def __iter__(self) -> Any:
        """Iterates over PROJ parameter names.

        Returns:
            iterator: The names.
        """
        return iter(self.data)

    def __len__(self) -> int:
        """The number of PROJ parameters.

        Returns:
            int: The count.
        """
        return len(self.data)


def _format_proj_token(key: str, value: Any) -> str:
    """Format one PROJ parameter token, quoting values with whitespace, leading quote, or `="`."""
    if value is True:
        return f"+{key}"
    text = str(value)
    if any(ch.isspace() for ch in text) or text.startswith('"') or '="' in text:
        escaped = text.replace('"', '""')
        return f'+{key}="{escaped}"'
    return f"+{key}={text}"


def _proj_tokens(proj4: str) -> list[str]:
    """Split a PROJ string into tokens, unquoting `=`-opened quoted values."""
    tokens: list[str] = []
    token: list[str] = []
    quoted = False
    i = 0
    n = len(proj4)
    while i < n:
        c = proj4[i]
        if c == '"' and quoted and i + 1 < n and proj4[i + 1] == '"':
            token.append('"')
            i += 2
            continue
        if c == '"' and (quoted or (token and token[-1] == "=")):
            quoted = not quoted
        elif c.isspace() and not quoted:
            if token:
                tokens.append("".join(token))
                token.clear()
        else:
            token.append(c)
        i += 1
    if token:
        tokens.append("".join(token))
    return tokens


def _is_unnamed_or_ellipsoid_datum(name: str) -> bool:
    """Whether a WKT datum name represents an unspecified or ellipsoid-only datum."""
    norm = re.sub(r"[^a-z0-9]", "", name.lower())
    if name.lower().startswith("d_"):
        norm = norm[1:]
    if norm in {"unknown", "unnamed", "undefined"}:
        return True
    return name.strip().lower().startswith("unknown based on ")


def _proj_dict(proj4: str) -> dict[str, Any]:
    """PROJ parameters from a PROJ string.

    Args:
        proj4: The PROJ string.

    Returns:
        dict: The parameters, numbers converted.
    """
    out: dict[str, Any] = {}
    flags = dict(_terrio.proj_boolean_parameters(proj4))
    for part in _proj_tokens(proj4):
        part = part.lstrip("+")
        if not part:
            continue
        k, sep, v = part.partition("=")
        if k in flags:
            out[k] = flags[k]
        elif sep:
            try:
                num = float(v)
                out[k] = int(num) if num.is_integer() and "." not in v else num
            except ValueError:
                out[k] = v
        else:
            out[part] = True
    return out


__all__ = ["Axis", "CRS"]
