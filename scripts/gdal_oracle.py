# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Shared full-property GDAL/OGR comparison oracle for conformance scripts.

Provides reusable raster and vector equality checks used by
``compare_with_gdal.py``, ``raster_roundtrip.py``, ``compare_ops_with_gdal.py``,
and differential test suites.

Raster checks go beyond raw pixel values to verify:
- dimensions, band count, data types, and geotransform
- strict CRS equivalence (``OSRIsSame``, datum/ellipsoid names, ``ExportToProj4``)
- per-band nodata values, validity masks (``GetMaskBand`` / ``GetMaskFlags``)
- per-band color tables (``GetColorTable``) and color interpretation
- dataset/band metadata domains (default and ``IMAGE_STRUCTURE``) and ``STATISTICS_*`` tags
- overview count, dimensions, and overview ``RESAMPLING`` metadata

Vector checks verify:
- layer count, feature count, and optional ordered FIDs
- field names, OGR field types and subtypes (such as JSON and lists), and nulls
- exact vertex sequences including Z and M dimensions and polygon ring closure
- CRS and axis mapping equivalence
"""

from __future__ import annotations

import itertools
import json
import math
from typing import Any

import numpy as np
from osgeo import gdal, ogr, osr

# Metadata keys that naturally reflect the encoder or run rather than raster semantics.
IGNORED_DEFAULT_METADATA_KEYS = frozenset({"GDAL_VERSION", "HISTORY", "TIFFTAG_SOFTWARE"})
IGNORED_IMAGE_STRUCTURE_KEYS = frozenset(
    {
        "COMPRESSION",
        "INTERLEAVE",
        "LAYOUT",
        "OVERVIEW_RESAMPLING",
        "PREDICTOR",
        "SOURCE_COLOR_SPACE",
        "TILING_SCHEME",
    }
)
STATISTICS_KEYS = (
    "STATISTICS_MINIMUM",
    "STATISTICS_MAXIMUM",
    "STATISTICS_MEAN",
    "STATISTICS_STDDEV",
    "STATISTICS_VALID_PERCENT",
)


def _close_scalar(a: Any, b: Any, *, rel_tol: float = 1e-6, abs_tol: float = 1e-9) -> bool:
    if a is None or b is None:
        return a is b
    if isinstance(a, float) and isinstance(b, float) and math.isnan(a) and math.isnan(b):
        return True
    try:
        fa, fb = float(a), float(b)
    except (TypeError, ValueError):
        return a == b
    if math.isnan(fa) and math.isnan(fb):
        return True
    return math.isclose(fa, fb, rel_tol=rel_tol, abs_tol=abs_tol)


def _norm_crs_label(value: str | None) -> str:
    if not value:
        return ""
    return "".join(ch for ch in value.lower() if ch.isalnum())


def compare_srs(
    expected: osr.SpatialReference | None,
    actual: osr.SpatialReference | None,
    *,
    strict_axis_order: bool = False,
    check_datum_ellipsoid_names: bool = False,
    check_proj4_present: bool = False,
) -> list[str]:
    """Compare two GDAL ``osr.SpatialReference`` objects.

    Args:
        expected: Reference spatial reference (or None).
        actual: Actual spatial reference (or None).
        strict_axis_order: When False, ignore geographic axis order differences.
        check_datum_ellipsoid_names: Require matching non-unnamed datum and ellipsoid names.
        check_proj4_present: Require ``actual.ExportToProj4()`` to be non-empty when GDAL produces one.

    Returns:
        List of difference descriptions (empty when equivalent).
    """
    if expected is None and actual is None:
        return []
    if expected is None or actual is None:
        return [f"CRS presence differs ({'missing' if actual is None else 'present'} vs {'missing' if expected is None else 'present'})"]

    opts = []
    if not strict_axis_order:
        opts = [
            "IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES",
            "CRITERION=EQUIVALENT_EXCEPT_AXIS_ORDER_GEOGCRS",
        ]
    if not bool(expected.IsSame(actual, opts)):
        return [f"CRS differs ({actual.ExportToProj4() or actual.ExportToWkt()[:120]} vs {expected.ExportToProj4() or expected.ExportToWkt()[:120]})"]

    diffs: list[str] = []
    if check_datum_ellipsoid_names:
        for attr in ("DATUM", "SPHEROID"):
            exp_name = expected.GetAttrValue(attr) or ""
            act_name = actual.GetAttrValue(attr) or ""
            if exp_name and _norm_crs_label(exp_name) not in ("unknown", "unnamed"):
                if _norm_crs_label(act_name) in ("", "unknown", "unnamed"):
                    diffs.append(f"CRS {attr.lower()} name dropped ({act_name!r} vs {exp_name!r})")
                elif _norm_crs_label(act_name) != _norm_crs_label(exp_name):
                    diffs.append(f"CRS {attr.lower()} name differs ({act_name!r} vs {exp_name!r})")
    if check_proj4_present:
        exp_p4 = (expected.ExportToProj4() or "").strip()
        act_p4 = (actual.ExportToProj4() or "").strip()
        if exp_p4 and not act_p4:
            diffs.append(f"CRS ExportToProj4 empty (expected {exp_p4!r})")
    return diffs


def extract_color_table(band: gdal.Band) -> list[tuple[int, int, int, int]] | None:
    ct = band.GetColorTable()
    if ct is None:
        return None
    return [tuple(ct.GetColorEntry(i)) for i in range(ct.GetCount())]


def _effective_mask(band: gdal.Band) -> np.ndarray:
    mask_band = band.GetMaskBand()
    if mask_band is None:
        return np.full((band.YSize, band.XSize), 255, dtype=np.uint8)
    return (mask_band.ReadAsArray() != 0).astype(np.uint8) * 255


def compare_raster_datasets(
    expected: gdal.Dataset,
    actual: gdal.Dataset,
    *,
    lossy: float = 0.0,
    gt_tol: float = 1e-9,
    check_geotransform: bool = True,
    check_pixels: bool = True,
    check_crs: bool = True,
    check_crs_details: bool = False,
    check_nodata: bool = True,
    check_type: bool = True,
    check_masks: bool = True,
    check_mask_flags: bool = False,
    check_color_table: bool = True,
    check_color_interp: bool = True,
    check_metadata: bool = False,
    check_image_structure: bool = False,
    check_statistics: bool = False,
    check_overviews: bool = False,
    type_changes: dict[str, str] | None = None,
    default_fill: dict[str, float | None] | None = None,
    ignored_metadata_keys: frozenset[str] = IGNORED_DEFAULT_METADATA_KEYS,
) -> list[str]:
    """Compare two GDAL raster datasets across pixels and full metadata/mask properties.

    Args:
        expected: Reference GDAL dataset.
        actual: Dataset under test.
        lossy: Maximum allowed per-pixel absolute difference for lossy codecs (0 for exact).
        gt_tol: Relative/absolute tolerance for geotransform coefficients.
        check_geotransform: Compare dataset geotransforms against ``gt_tol``.
        check_pixels: Compare raster sample arrays.
        check_crs: Compare spatial reference equivalence.
        check_crs_details: Also verify datum/ellipsoid names and non-empty PROJ4 export.
        check_nodata: Compare per-band nodata values.
        check_type: Compare per-band GDAL data types.
        check_masks: Compare per-band effective validity masks (``GetMaskBand``).
        check_mask_flags: Also compare exact ``GetMaskFlags()`` bitmasks.
        check_color_table: Compare per-band color tables (``GetColorTable``).
        check_color_interp: Compare per-band ``GetColorInterpretation()``.
        check_metadata: Compare default-domain dataset and band metadata items.
        check_image_structure: Compare semantic ``IMAGE_STRUCTURE`` items (such as ``NBITS``).
        check_statistics: Compare stored ``STATISTICS_*`` band metadata tags when present.
        check_overviews: Compare overview counts, dimensions, and overview resampling metadata.
        type_changes: Expected type-widening mapping (source type -> read-back type).
        default_fill: Default fill values reported by formats that synthesize nodata.
        ignored_metadata_keys: Default-domain keys ignored when ``check_metadata`` is True.

    Returns:
        List of difference descriptions (empty when datasets agree).
    """
    diffs: list[str] = []
    if (expected.RasterXSize, expected.RasterYSize) != (actual.RasterXSize, actual.RasterYSize):
        return [f"size {actual.RasterXSize}x{actual.RasterYSize} vs {expected.RasterXSize}x{expected.RasterYSize}"]
    if expected.RasterCount != actual.RasterCount:
        return [f"bands {actual.RasterCount} vs {expected.RasterCount}"]

    if check_geotransform:
        ge, ga = expected.GetGeoTransform(), actual.GetGeoTransform()
        if not all(math.isclose(x, y, rel_tol=gt_tol, abs_tol=gt_tol) for x, y in zip(ge, ga)):
            diffs.append(f"geotransform {list(ga)} vs {list(ge)}")

    if check_crs and expected.GetProjection():
        exp_srs = expected.GetSpatialRef()
        act_srs = actual.GetSpatialRef()
        diffs.extend(
            compare_srs(
                exp_srs,
                act_srs,
                check_datum_ellipsoid_names=check_crs_details,
                check_proj4_present=check_crs_details,
            )
        )

    if check_metadata:
        exp_md = {k: v for k, v in (expected.GetMetadata() or {}).items() if k not in ignored_metadata_keys}
        act_md = {k: v for k, v in (actual.GetMetadata() or {}).items() if k not in ignored_metadata_keys}
        for key in sorted(exp_md):
            if act_md.get(key) != exp_md[key]:
                diffs.append(f"dataset metadata {key}={act_md.get(key)!r} vs {exp_md[key]!r}")

    if check_image_structure:
        exp_is = {k: v for k, v in (expected.GetMetadata("IMAGE_STRUCTURE") or {}).items() if k not in IGNORED_IMAGE_STRUCTURE_KEYS}
        act_is = {k: v for k, v in (actual.GetMetadata("IMAGE_STRUCTURE") or {}).items() if k not in IGNORED_IMAGE_STRUCTURE_KEYS}
        for key in sorted(exp_is):
            if act_is.get(key) != exp_is[key]:
                diffs.append(f"IMAGE_STRUCTURE {key}={act_is.get(key)!r} vs {exp_is[key]!r}")

    for i in range(1, expected.RasterCount + 1):
        be, ba = expected.GetRasterBand(i), actual.GetRasterBand(i)
        te, ta = gdal.GetDataTypeName(be.DataType), gdal.GetDataTypeName(ba.DataType)
        if check_type and (type_changes or {}).get(te, te) != ta:
            diffs.append(f"band {i} type {ta} vs {te}")

        ne, na = be.GetNoDataValue(), ba.GetNoDataValue()
        if ne is None and na is not None and default_fill is not None and ta in default_fill:
            default_val = default_fill[ta]
            if default_val is not None and _close_scalar(na, default_val, rel_tol=0.0, abs_tol=0.0):
                na = None
        if check_nodata and not _close_scalar(ne, na, rel_tol=0.0, abs_tol=0.0):
            diffs.append(f"band {i} nodata {na} vs {ne}")

        if check_color_table:
            cte, cta = extract_color_table(be), extract_color_table(ba)
            if cte != cta:
                diffs.append(
                    f"band {i} color table differs ({0 if cta is None else len(cta)} entries vs {0 if cte is None else len(cte)})"
                )

        if check_color_interp:
            cie, cia = be.GetColorInterpretation(), ba.GetColorInterpretation()
            if cie != cia:
                diffs.append(
                    f"band {i} color interp {gdal.GetColorInterpretationName(cia)} vs {gdal.GetColorInterpretationName(cie)}"
                )

        if check_masks:
            if check_mask_flags and be.GetMaskFlags() != ba.GetMaskFlags():
                diffs.append(f"band {i} mask flags {ba.GetMaskFlags()} vs {be.GetMaskFlags()}")
            me, ma = _effective_mask(be), _effective_mask(ba)
            if not np.array_equal(me, ma):
                mismatch = int(np.sum(me != ma))
                diffs.append(f"band {i} mask differs ({mismatch} of {me.size} pixels)")

        if check_metadata:
            exp_bmd = {
                k: v
                for k, v in (be.GetMetadata() or {}).items()
                if k not in ignored_metadata_keys and not k.startswith("STATISTICS_")
            }
            act_bmd = {
                k: v
                for k, v in (ba.GetMetadata() or {}).items()
                if k not in ignored_metadata_keys and not k.startswith("STATISTICS_")
            }
            for key in sorted(exp_bmd):
                if act_bmd.get(key) != exp_bmd[key]:
                    diffs.append(f"band {i} metadata {key}={act_bmd.get(key)!r} vs {exp_bmd[key]!r}")

        if check_statistics:
            exp_bmd = be.GetMetadata() or {}
            act_bmd = ba.GetMetadata() or {}
            for key in STATISTICS_KEYS:
                if key in exp_bmd:
                    if key not in act_bmd:
                        diffs.append(f"band {i} missing {key} (expected {exp_bmd[key]!r})")
                    elif not _close_scalar(act_bmd[key], exp_bmd[key], rel_tol=1e-4, abs_tol=1e-6):
                        diffs.append(f"band {i} {key}={act_bmd[key]!r} vs {exp_bmd[key]!r}")

        if check_overviews:
            exp_ovrs = be.GetOverviewCount()
            act_ovrs = ba.GetOverviewCount()
            if exp_ovrs != act_ovrs:
                diffs.append(f"band {i} overview count {act_ovrs} vs {exp_ovrs}")
            else:
                for ov in range(exp_ovrs):
                    oe, oa = be.GetOverview(ov), ba.GetOverview(ov)
                    if (oe.XSize, oe.YSize) != (oa.XSize, oa.YSize):
                        diffs.append(f"band {i} overview {ov} size {oa.XSize}x{oa.YSize} vs {oe.XSize}x{oe.YSize}")
                    exp_res = oe.GetMetadataItem("RESAMPLING")
                    act_res = oa.GetMetadataItem("RESAMPLING")
                    if exp_res and act_res != exp_res:
                        diffs.append(f"band {i} overview {ov} RESAMPLING {act_res!r} vs {exp_res!r}")

        if check_pixels:
            ae, aa = be.ReadAsArray(), ba.ReadAsArray()
            if not check_nodata and ne is not None:
                valid = ~np.isnan(ae) if math.isnan(ne) else ae != ne
                ae, aa = ae[valid], aa[valid]
            if lossy:
                err = np.abs(ae.astype(np.float64) - aa.astype(np.float64))
                if err.size and float(err.max()) > lossy:
                    diffs.append(f"band {i} pixels differ by up to {float(err.max())} (mean {float(err.mean()):.2f})")
            elif not np.array_equal(ae, aa, equal_nan=ae.dtype.kind == "f" and aa.dtype.kind == "f"):
                n = int(np.sum(ae != aa))
                diffs.append(f"band {i} pixels differ ({n} of {ae.size})")

    return diffs


def _geometry_coords(geom: ogr.Geometry | None) -> Any:
    """Recursively extract exact coordinate tuples (including Z and M) from an OGR geometry.

    Returns ``None`` only for a missing geometry. Empty geometries preserve their
    flattened geometry type and Z/M dimension flags with an empty sequence.
    """
    if geom is None:
        return None
    gtype = geom.GetGeometryType()
    has_z = bool(ogr.GT_HasZ(gtype))
    has_m = bool(ogr.GT_HasM(gtype))
    flat = ogr.GT_Flatten(gtype)
    if geom.IsEmpty():
        return (flat, has_z, has_m, [])
    sub_count = geom.GetGeometryCount()
    if sub_count > 0:
        return (flat, has_z, has_m, [_geometry_coords(geom.GetGeometryRef(i)) for i in range(sub_count)])
    pts = []
    for i in range(geom.GetPointCount()):
        if has_z and has_m:
            pts.append((geom.GetX(i), geom.GetY(i), geom.GetZ(i), geom.GetM(i)))
        elif has_z:
            pts.append((geom.GetX(i), geom.GetY(i), geom.GetZ(i)))
        elif has_m:
            pts.append((geom.GetX(i), geom.GetY(i), geom.GetM(i)))
        else:
            pts.append((geom.GetX(i), geom.GetY(i)))
    return (flat, has_z, has_m, pts)


def _coords_equal(a: Any, b: Any, tol: float) -> bool:
    if a is None or b is None:
        return a is b
    if isinstance(a, tuple) and isinstance(b, tuple):
        if len(a) != len(b):
            return False
        if len(a) == 4 and isinstance(a[0], int) and isinstance(a[3], list):
            # Geometry node: (flat_type, has_z, has_m, children_or_points)
            if a[:3] != b[:3] or len(a[3]) != len(b[3]):
                return False
            return all(_coords_equal(x, y, tol) for x, y in zip(a[3], b[3]))
        return all(_close_scalar(x, y, rel_tol=tol, abs_tol=tol) for x, y in zip(a, b))
    return a == b


def rings_closed(geom: ogr.Geometry | None) -> list[str]:
    """Check that every polygon ring has >= 4 points and identical start/end XYZ coordinates."""
    if geom is None or geom.IsEmpty():
        return []
    issues: list[str] = []
    flat = ogr.GT_Flatten(geom.GetGeometryType())
    if flat == ogr.wkbPolygon:
        has_z = bool(ogr.GT_HasZ(geom.GetGeometryType()))
        for r in range(geom.GetGeometryCount()):
            ring = geom.GetGeometryRef(r)
            n = ring.GetPointCount()
            if n < 4:
                issues.append(f"ring {r} has only {n} vertices")
                continue
            p0 = (ring.GetX(0), ring.GetY(0), ring.GetZ(0)) if has_z else (ring.GetX(0), ring.GetY(0))
            pn = (ring.GetX(n - 1), ring.GetY(n - 1), ring.GetZ(n - 1)) if has_z else (ring.GetX(n - 1), ring.GetY(n - 1))
            if p0 != pn:
                issues.append(f"ring {r} is unclosed ({p0} != {pn})")
    elif geom.GetGeometryCount() > 0:
        for i in range(geom.GetGeometryCount()):
            issues.extend(rings_closed(geom.GetGeometryRef(i)))
    return issues


def _json_equal(a: Any, b: Any, *, tol: float = 1e-9) -> bool:
    """Compare parsed JSON: formatting aside, key order, integers and number types count.

    Args:
        a: Expected value.
        b: Actual value.
        tol: Relative and absolute tolerance between two floating-point numbers.

    Returns:
        Whether the values match.
    """
    if isinstance(a, dict) and isinstance(b, dict):
        return list(a) == list(b) and all(_json_equal(a[k], b[k], tol=tol) for k in a)
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(_json_equal(x, y, tol=tol) for x, y in zip(a, b))
    if isinstance(a, bool) or isinstance(b, bool):
        return type(a) is type(b) and a == b
    if isinstance(a, int) or isinstance(b, int):
        return type(a) is type(b) and a == b
    if isinstance(a, float) and isinstance(b, float):
        return _close_scalar(a, b, rel_tol=tol, abs_tol=tol)
    return a == b


def _try_parse_json(v: Any) -> tuple[bool, Any]:
    if isinstance(v, (list, dict)):
        return True, v
    if isinstance(v, str):
        s = v.strip()
        if (s.startswith("[") and s.endswith("]")) or (s.startswith("{") and s.endswith("}")):
            try:
                return True, json.loads(s)
            except ValueError:
                pass
    return False, v


def _attr_equal(
    a: Any, b: Any, *, tol: float = 1e-9, null_empty_str_equal: bool = False, json_text: bool = False
) -> bool:
    """Compare two attribute values.

    Args:
        a: Expected value.
        b: Actual value.
        tol: Relative and absolute tolerance between floating-point numbers.
        null_empty_str_equal: Treat None and the empty string as equal.
        json_text: Compare two strings as JSON (see :func:`_json_equal`), for fields of the JSON
            subtype. Other strings are compared as they are.

    Returns:
        Whether the values match.
    """
    if null_empty_str_equal and a in (None, "") and b in (None, ""):
        return True
    if a is None or b is None:
        return a is b
    if json_text or isinstance(a, (list, dict)) or isinstance(b, (list, dict)):
        ja_ok, ja = _try_parse_json(a)
        jb_ok, jb = _try_parse_json(b)
        if ja_ok and jb_ok:
            return _json_equal(ja, jb, tol=tol)
    if isinstance(a, bool) or isinstance(b, bool):
        return type(a) is type(b) and a == b
    if isinstance(a, int) and isinstance(b, int):
        return a == b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return _close_scalar(a, b, rel_tol=tol, abs_tol=tol)
    return a == b


def _number_key(v: int | float) -> int | float:
    """Round a floating-point number for sorting, and keep an integer exact.

    Args:
        v: The number.

    Returns:
        The sort key. Integers beyond the range of a float stay comparable with floats.
    """
    return v if isinstance(v, int) else round(v, 6)


def _canonical_json_key(v: Any) -> Any:
    if isinstance(v, dict):
        return ("d", tuple(sorted((k, _canonical_json_key(val)) for k, val in v.items())))
    if isinstance(v, list):
        return ("l", tuple(_canonical_json_key(x) for x in v))
    if isinstance(v, bool):
        return ("b", int(v))
    if isinstance(v, (int, float)):
        return ("n", _number_key(v))
    return ("s", str(v))


def _sort_key_value(v: Any, *, null_empty_str_equal: bool = False) -> tuple[int, Any]:
    if v is None or (null_empty_str_equal and v == ""):
        return (0, "")
    if isinstance(v, bool):
        return (1, int(v))
    if isinstance(v, (int, float)):
        return (2, _number_key(v))
    j_ok, jv = _try_parse_json(v)
    if j_ok:
        return (3, _canonical_json_key(jv))
    return (4, str(v))


def _sort_key_coords(coords: Any) -> Any:
    if coords is None:
        return (0,)
    if isinstance(coords, tuple) and len(coords) == 4 and isinstance(coords[0], int) and isinstance(coords[3], list):
        return (1, coords[0], int(coords[1]), int(coords[2]), tuple(_sort_key_coords(c) for c in coords[3]))
    if isinstance(coords, tuple):
        return tuple(round(float(x), 6) if isinstance(x, (int, float)) else x for x in coords)
    return coords


def _match_row(i: int, candidates: Any, equal: Any, owner: dict[int, int]) -> bool:
    """Give an expected row an actual row of its own, moving earlier matches when it must.

    Equality within a tolerance is not transitive, so an earlier row may hold the only match of
    this one and have another itself.

    Args:
        i: Index of the expected row.
        candidates: Function of an expected index that iterates over the actual indices to try.
        equal: Predicate of an expected and an actual index.
        owner: The expected row of each matched actual row, updated in place.

    Returns:
        Whether the row has a match.
    """
    found = next((j for j in candidates(i) if j not in owner and equal(i, j)), None)
    if found is not None:
        owner[found] = i
        return True
    # A breadth-first search for a chain of matches to move that ends at a free row.
    reached: dict[int, int] = {}
    held = {e: j for j, e in owner.items()}
    queue = [i]
    for e in queue:
        for j in candidates(e):
            if j in reached or not equal(e, j):
                continue
            reached[j] = e
            if j in owner:
                queue.append(owner[j])
                continue
            while True:
                e = reached[j]
                owner[j] = e
                if e == i:
                    return True
                j = held[e]
    return False


def _unmatched_pair(expected: list, actual: list, equal: Any) -> tuple[int, int] | None:
    """Match sorted rows one to one, and find the first expected row without a match.

    Sort keys are rounded, so rows that share one may come in either order on each side: a row
    that differs from the one at its place is looked for among the others left over.

    Args:
        expected: Reference rows, sorted.
        actual: Rows under test, sorted.
        equal: Predicate of an expected and an actual row.

    Returns:
        The indices of an unmatched expected row and of an unmatched actual row, or None when
        every pair matches.
    """
    left = [i for i, (e, a) in enumerate(zip(expected, actual)) if not equal(e, a)]
    unpaired = set(left)
    owner = {i: i for i in range(min(len(expected), len(actual))) if i not in unpaired}

    def candidates(_: int) -> Any:
        # The rows left over first; then those paired at their places, which may move too.
        return itertools.chain(left, range(len(actual)))

    for i in left:
        if not _match_row(i, candidates, lambda e, a: equal(expected[e], actual[a]), owner):
            return i, next(j for j in (i, *left) if j not in owner)
    return None


def _first_missing(expected: list, actual: list, key: Any, equal: Any) -> int | None:
    """Match each row of a sample with a row of its own, and find the first without one.

    Args:
        expected: The sample of reference rows.
        actual: Every row under test, in any order.
        key: The sort key of a row: rows that share it are tried first.
        equal: Predicate of an expected and an actual row.

    Returns:
        The index of the expected row without a match, or None when each has one.
    """
    by_key: dict[Any, list[int]] = {}
    for j, row in enumerate(actual):
        by_key.setdefault(key(row), []).append(j)

    def candidates(i: int) -> Any:
        # Keys are rounded: a match within the tolerance may have another one.
        return itertools.chain(by_key.get(key(expected[i]), []), range(len(actual)))

    owner: dict[int, int] = {}
    for i in range(len(expected)):
        if not _match_row(i, candidates, lambda e, a: equal(expected[e], actual[a]), owner):
            return i
    return None


def compare_vector_layers(
    expected: ogr.Layer,
    actual: ogr.Layer,
    *,
    check_fids: bool = True,
    check_field_types: bool = True,
    check_field_subtypes: bool = True,
    check_crs: bool = True,
    check_strict_axis_order: bool = False,
    check_ring_closure: bool = True,
    check_exact_vertices: bool = True,
    ordered: bool = True,
    case_insensitive_fields: bool = False,
    null_empty_str_equal: bool = False,
    coord_tol: float = 1e-9,
    max_features: int | None = None,
) -> list[str]:
    """Compare two OGR vector layers across schema, FIDs, attributes, CRS, and exact XYZ/M vertices.

    Args:
        expected: Reference OGR layer.
        actual: Layer under test.
        check_fids: Require identical feature ID sequences (ignored when ``ordered=False``).
        check_field_types: Require matching OGR field types.
        check_field_subtypes: Require matching OGR field subtypes (such as JSON).
        check_crs: Compare layer spatial references.
        check_strict_axis_order: Require exact axis-order agreement on CRS.
        check_ring_closure: Verify every polygon ring in ``actual`` is closed in XY(Z).
        check_exact_vertices: Compare full vertex coordinate sequences including Z and M.
        ordered: Compare features in iteration order; when False, sort canonically to tolerate
            spatial-index reordering while still verifying exact attributes and vertices.
        case_insensitive_fields: Match field names case-insensitively.
        null_empty_str_equal: Treat None and empty string attribute values as equal.
        coord_tol: Coordinate tolerance for vertex comparisons.
        max_features: Optional limit on features checked. With ``ordered=False``, the first
            features of ``expected`` are looked for in the whole of ``actual``.

    Returns:
        List of difference descriptions (empty when layers agree).
    """
    diffs: list[str] = []
    exp_count = expected.GetFeatureCount()
    act_count = actual.GetFeatureCount()
    if exp_count >= 0 and act_count >= 0 and exp_count != act_count:
        diffs.append(f"feature count {act_count} vs {exp_count}")

    if check_crs:
        diffs.extend(
            compare_srs(
                expected.GetSpatialRef(),
                actual.GetSpatialRef(),
                strict_axis_order=check_strict_axis_order,
            )
        )

    edefn, adefn = expected.GetLayerDefn(), actual.GetLayerDefn()
    efields = [edefn.GetFieldDefn(i) for i in range(edefn.GetFieldCount())]
    afields = [adefn.GetFieldDefn(i) for i in range(adefn.GetFieldCount())]
    enames = [f.GetName() for f in efields]
    anames = [f.GetName() for f in afields]
    norm_e = [n.lower() for n in enames] if case_insensitive_fields else enames
    norm_a = [n.lower() for n in anames] if case_insensitive_fields else anames
    if norm_e != norm_a:
        diffs.append(f"field names {anames} vs {enames}")
    else:
        for ef, af in zip(efields, afields):
            if check_field_types and ef.GetType() != af.GetType():
                diffs.append(f"field {ef.GetName()} type {af.GetTypeName()} vs {ef.GetTypeName()}")
            if check_field_subtypes and ef.GetSubType() != af.GetSubType():
                diffs.append(f"field {ef.GetName()} subtype {af.GetSubType()} vs {ef.GetSubType()}")

    expected.ResetReading()
    actual.ResetReading()
    a_lookup = {n.lower() if case_insensitive_fields else n: n for n in anames}
    common = [
        (name, a_lookup[name.lower() if case_insensitive_fields else name])
        for name in enames
        if (name.lower() if case_insensitive_fields else name) in a_lookup
    ]

    json_fields = [
        ogr.OFSTJSON in (efields[enames.index(e)].GetSubType(), afields[anames.index(a)].GetSubType()) for e, a in common
    ]

    if not ordered:
        exp_rows = []
        act_rows = []
        for idx, ef in enumerate(expected):
            if max_features is not None and idx >= max_features:
                break
            attrs = [ef.GetField(ename) for ename, _ in common]
            coords = _geometry_coords(ef.GetGeometryRef()) if check_exact_vertices else None
            exp_rows.append((attrs, coords))
        # A limit samples the expected layer: the features may be anywhere in the other one.
        for idx, af in enumerate(actual):
            ag = af.GetGeometryRef()
            if check_ring_closure:
                ring_issues = rings_closed(ag)
                if ring_issues:
                    diffs.append(f"feature {idx} {ring_issues[0]}")
                    return diffs
            attrs = [af.GetField(aname) for _, aname in common]
            coords = _geometry_coords(ag) if check_exact_vertices else None
            act_rows.append((attrs, coords))

        def row_key(row: tuple) -> tuple:
            return (
                tuple(_sort_key_value(v, null_empty_str_equal=null_empty_str_equal) for v in row[0]),
                _sort_key_coords(row[1]),
            )

        def field_diff(er: tuple, ar: tuple) -> tuple | None:
            for (ename, _), is_json, ev, av in zip(common, json_fields, er[0], ar[0]):
                if not _attr_equal(ev, av, null_empty_str_equal=null_empty_str_equal, json_text=is_json):
                    return ename, av, ev
            return None

        def rows_equal(er: tuple, ar: tuple) -> bool:
            same = not check_exact_vertices or _coords_equal(er[1], ar[1], coord_tol)
            return same and field_diff(er, ar) is None

        if max_features is not None:
            missing = _first_missing(exp_rows, act_rows, row_key, rows_equal)
            if missing is not None:
                attrs, coords = exp_rows[missing]
                diffs.append(f"feature {missing} has no match ({attrs!r:.120s}, {coords!r:.120s})")
            return diffs

        exp_rows.sort(key=row_key)
        act_rows.sort(key=row_key)
        pair = _unmatched_pair(exp_rows, act_rows, rows_equal)
        if pair is not None:
            er, ar = exp_rows[pair[0]], act_rows[pair[1]]
            differs = field_diff(er, ar)
            if differs is not None:
                ename, av, ev = differs
                diffs.append(f"feature {pair[0]} field {ename}={av!r} vs {ev!r}")
            else:
                diffs.append(f"feature {pair[0]} geometry/dimensions differ ({ar[1]!r:.120s} vs {er[1]!r:.120s})")
        return diffs

    checked = 0
    for ef, af in zip(expected, actual):
        if max_features is not None and checked >= max_features:
            break
        checked += 1
        if check_fids and ef.GetFID() != af.GetFID():
            diffs.append(f"feature {checked - 1} FID {af.GetFID()} vs {ef.GetFID()}")
            break
        for (ename, aname), is_json in zip(common, json_fields):
            ev, av = ef.GetField(ename), af.GetField(aname)
            if not _attr_equal(ev, av, null_empty_str_equal=null_empty_str_equal, json_text=is_json):
                diffs.append(f"feature {checked - 1} field {ename}={av!r} vs {ev!r}")
                break
        eg, ag = ef.GetGeometryRef(), af.GetGeometryRef()
        if check_ring_closure:
            ring_issues = rings_closed(ag)
            if ring_issues:
                diffs.append(f"feature {checked - 1} {ring_issues[0]}")
                break
        if check_exact_vertices:
            ec, ac = _geometry_coords(eg), _geometry_coords(ag)
            if not _coords_equal(ec, ac, coord_tol):
                diffs.append(f"feature {checked - 1} geometry/dimensions differ ({ac!r:.120s} vs {ec!r:.120s})")
                break

    return diffs
