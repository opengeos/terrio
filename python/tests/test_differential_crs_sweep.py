# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Exhaustive differential CRS registry and transform_bounds sweeps against live GDAL/PROJ/rasterio.

Part of #1739 (Workstream 3): exercises every non-deprecated EPSG, ESRI, and IAU_2015 CRS
in ``crates/terrio-crs`` against live ``osgeo.osr`` / ``rasterio`` across ``to_proj4()``,
``to_wkt()`` (WKT1), WKT2 round-trip ingestion, ``to_projjson()``, GeoKeys GeoTIFF round-trips,
semantic ``CRS.equals()`` (with and without axis-order strictness), and polar/antimeridian
``transform_bounds()``.
"""

from __future__ import annotations

import json
import math
import re
import tempfile
from pathlib import Path

import numpy as np
import pytest

import terrio
import terrio.rio as rio
from terrio.rio.crs import CRS as TerrioCRS

osr = pytest.importorskip("osgeo.osr")
gdal = pytest.importorskip("osgeo.gdal")
rasterio = pytest.importorskip("rasterio")
from rasterio.crs import CRS as RioCRS  # noqa: E402
from rasterio.warp import transform_bounds as rio_transform_bounds  # noqa: E402

gdal.UseExceptions()
osr.UseExceptions()


def _same_srs(a: osr.SpatialReference, b: osr.SpatialReference) -> bool:
    return bool(
        a.IsSame(
            b,
            [
                "IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES",
                "CRITERION=EQUIVALENT_EXCEPT_AXIS_ORDER_GEOGCRS",
            ],
        )
    )


def _safe_proj4(srs: osr.SpatialReference) -> str:
    try:
        return (srs.ExportToProj4() or "").strip()
    except RuntimeError:
        return ""


def _safe_wkt(srs: osr.SpatialReference, fmt: str) -> str:
    try:
        return (srs.ExportToWkt([f"FORMAT={fmt}"]) or "").strip()
    except RuntimeError:
        return ""


def _proj_family(proj4: str) -> str:
    match = re.search(r"\+proj=(\S+)", proj4)
    return match.group(1) if match else ""


def _norm_proj4_params(proj4: str) -> dict[str, str]:
    """Parse PROJ4 tokens into a dict, ignoring no-op zero towgs84 and +no_defs/+type=crs."""
    out: dict[str, str] = {}
    for tok in proj4.split():
        if tok in ("+no_defs", "+type=crs", "+towgs84=0,0,0,0,0,0,0", "+towgs84=0,0,0"):
            continue
        if "=" in tok:
            k, v = tok.split("=", 1)
            out[k] = v
        else:
            out[tok] = ""
    return out


def _proj_version() -> tuple[int, int, int]:
    return (
        int(osr.GetPROJVersionMajor()),
        int(osr.GetPROJVersionMinor()),
        int(osr.GetPROJVersionMicro()),
    )


# Documented single-code WKT1 EXTENSION["PROJ4", ...] difference tracked in #1012:
# EPSG:9311 (NAD27 / US National Atlas Equal Area) writes explicit Clarke 1866 ellipsoid
# parameters instead of +datum=NAD27 in its PROJ4 extension.
KNOWN_WKT1_PROJ4_EXT_CODES = frozenset({9311})

# PROJJSON method aliases whose conversion math and PROJ4 strings are identical:
# EPSG:9895 uses Transverse Mercator (9807) vs TM 3D (1111); EPSG:31300 uses LCC 2SP (9802)
# vs LCC 2SP Belgium (9803).
KNOWN_PROJJSON_METHOD_ALIAS_CODES = frozenset({9895, 31300})


# Refusals documented in docs/crs.md ("Writing PROJJSON"): a projection on an auxiliary sphere, a
# projection without an EPSG method (Laborde) and a Krovak with another azimuth.
PROJJSON_REFUSALS = re.compile(
    r"no PROJJSON for (a projection on an auxiliary sphere"
    r"|the projection \+proj=labrd"
    r"|the parameter \+alpha=)"
)


def _documented_projjson_refusal(ref: osr.SpatialReference, message: str) -> bool:
    """Whether a PROJJSON export error is one the documentation lists.

    Args:
        ref: GDAL's CRS of the code.
        message: The error's text.

    Returns:
        True for a documented refusal. A CRS refused as dynamic must be dynamic in GDAL too.
    """
    if "no PROJJSON for a dynamic CRS" in message:
        return bool(ref.IsDynamic())
    return PROJJSON_REFUSALS.search(message) is not None


def _same_projjson_srs(
    ref: osr.SpatialReference,
    pj_str: str,
    pj_obj: dict,
    ref_p4: str,
    *,
    code: int,
    proj_matches_epsg13: bool,
) -> tuple[bool, str]:
    """Compare terrio PROJJSON against live OSR, allowing only documented polar-axis differences."""
    pj_srs = osr.SpatialReference()
    try:
        pj_srs.SetFromUserInput(pj_str)
    except RuntimeError as exc:
        return False, f"OSR rejected PROJJSON: {exc}"
    if _same_srs(ref, pj_srs):
        return True, ""

    # Documented difference (docs/crs.md "Writing PROJJSON"): terrio writes East/North axes
    # rather than polar meridian axes on polar projections. Substitute GDAL's polar CS to
    # verify that datum, ellipsoid, and conversion parameters still match GDAL identically.
    ref_pj_raw = ref.ExportToPROJJSON()
    if ref_pj_raw:
        ref_pj = json.loads(ref_pj_raw)
        ref_cs, got_cs = ref_pj.get("coordinate_system", {}), pj_obj.get("coordinate_system", {})
        ref_axes, got_axes = ref_cs.get("axis", []), got_cs.get("axis", [])
        # Only the axes' directions and meridians may differ: not their number or units, nor the
        # kind of coordinate system.
        same_kind = (
            ref_cs.get("subtype") == got_cs.get("subtype")
            and len(ref_axes) == len(got_axes)
            and all(r.get("unit") == g.get("unit") for r, g in zip(ref_axes, got_axes, strict=True))
        )
        if same_kind and any("meridian" in ax for ax in ref_axes):
            patched = dict(pj_obj)
            patched["coordinate_system"] = ref_cs
            patched_srs = osr.SpatialReference()
            try:
                patched_srs.SetFromUserInput(json.dumps(patched))
            except RuntimeError:
                pass
            else:
                if _same_srs(ref, patched_srs):
                    return True, ""

    pj_p4 = _safe_proj4(pj_srs)
    if (
        (not proj_matches_epsg13 or code in KNOWN_PROJJSON_METHOD_ALIAS_CODES)
        and pj_p4
        and _norm_proj4_params(pj_p4) == _norm_proj4_params(ref_p4)
    ):
        return True, ""
    return False, f"PROJJSON not IsSame ({pj_p4} vs {ref_p4})"


def test_registry_epsg_exhaustive_sweep():
    """Exhaustively sweep every non-deprecated 2D/projected EPSG CRS against live GDAL/OSR."""
    entries = terrio.list_crs(authority="EPSG")
    candidates = [
        e
        for e in entries
        if not e.get("deprecated")
        and e.get("kind") in ("projected", "geographic_2d")
        and str(e.get("code", "")).isdigit()
    ]
    assert len(candidates) > 5000, f"expected full EPSG catalog, got {len(candidates)}"

    # Terrio embeds EPSG v13.108 (PROJ 9.9.1); earlier PROJ releases (e.g. 9.8.1 in GDAL 3.12.2
    # or 9.9.0) ship earlier EPSG datum names (ETRS89 vs ETRS89-AUT_2002, JGD2011 vs JGD2024,
    # M'poraloko / Guam 1963 renames).
    proj_matches_epsg13 = _proj_version() >= (9, 9, 1)
    empty_proj4_regressions: list[tuple[int, str]] = []
    wkt1_mismatches: list[tuple[int, str]] = []
    wkt2_roundtrip_failures: list[tuple[int, str]] = []
    projjson_mismatches: list[tuple[int, str]] = []

    seen: set[int] = set()
    for idx, entry in enumerate(candidates):
        code = int(entry["code"])
        if code in seen:
            continue
        seen.add(code)

        ref = osr.SpatialReference()
        try:
            ref.ImportFromEPSG(code)
        except RuntimeError:
            continue
        ref_p4 = _safe_proj4(ref)

        tcrs = TerrioCRS.from_epsg(code)
        got_p4 = tcrs.to_proj4().strip()
        if ref_p4 and not got_p4:
            empty_proj4_regressions.append((code, ref_p4))

        # 1. WKT1 parity vs GDAL.
        ref_wkt1 = _safe_wkt(ref, "WKT1_GDAL")
        got_wkt = tcrs.to_wkt()
        if ref_wkt1 and ref_p4 and "+proj=tmerczoned" not in ref_p4:
            parsed = osr.SpatialReference()
            try:
                parsed.ImportFromWkt(got_wkt)
            except RuntimeError as exc:
                wkt1_mismatches.append((code, f"unparseable WKT1: {exc}"))
            else:
                if code not in KNOWN_WKT1_PROJ4_EXT_CODES and not _same_srs(ref, parsed):
                    parsed_p4 = _safe_proj4(parsed)
                    if not (
                        not proj_matches_epsg13
                        and parsed_p4
                        and _norm_proj4_params(parsed_p4) == _norm_proj4_params(ref_p4)
                    ):
                        wkt1_mismatches.append((code, f"WKT1 not IsSame ({parsed_p4} vs {ref_p4})"))

        # 2. WKT2 ingestion + semantic equality + PROJJSON export (full catalog check for WKT2
        # parsing and PROJJSON validity; OSR re-parse checked on every entry where PROJJSON
        # succeeds).
        ref_wkt2 = _safe_wkt(ref, "WKT2_2019")
        if ref_wkt2 and ref_p4 and "+proj=tmerczoned" not in ref_p4:
            try:
                t_wkt2 = TerrioCRS.from_wkt(ref_wkt2)
            except Exception as exc:  # noqa: BLE001
                wkt2_roundtrip_failures.append((code, f"from_wkt(WKT2) failed: {exc}"))
            else:
                if not t_wkt2.equals(tcrs, ignore_axis_order=True):
                    # Allow known EPSG v12 vs v13 datum-name skew on older PROJ, as long as the
                    # projection parameters are the same.
                    wkt2_p4 = t_wkt2.to_proj4().strip()
                    if not (
                        not proj_matches_epsg13
                        and wkt2_p4
                        and _norm_proj4_params(wkt2_p4) == _norm_proj4_params(got_p4)
                    ):
                        wkt2_roundtrip_failures.append(
                            (code, f"WKT2 equals(from_epsg) failed: {wkt2_p4} vs {got_p4}")
                        )

        # 3. PROJJSON export: whenever terrio writes PROJJSON, it must parse as valid JSON and
        # be semantically equivalent in GDAL.
        pj_str = ""
        try:
            pj_str = tcrs.to_projjson()
        except Exception as exc:  # noqa: BLE001
            if not _documented_projjson_refusal(ref, str(exc)):
                projjson_mismatches.append((code, f"export failed: {exc}"))
        else:
            if not pj_str:
                projjson_mismatches.append((code, "empty PROJJSON"))
        if pj_str:
            try:
                pj_obj = json.loads(pj_str)
            except ValueError as exc:
                projjson_mismatches.append((code, f"invalid JSON: {exc}"))
            else:
                expected_type = (
                    "GeographicCRS" if entry["kind"] == "geographic_2d" else "ProjectedCRS"
                )
                if pj_obj.get("type") != expected_type:
                    projjson_mismatches.append(
                        (code, f"type {pj_obj.get('type')} vs {expected_type}")
                    )
                # Verify OSR parses PROJJSON as equivalent on a broad deterministic subset
                # (1 in 5 = ~1,500 CRSs) plus key codes (including polar & WKT2 ensemble CRSs).
                if idx % 5 == 0 or code in (3031, 3411, 3412, 8857, 8858, 8859, 32600, 32700):
                    ok, msg = _same_projjson_srs(
                        ref,
                        pj_str,
                        pj_obj,
                        ref_p4,
                        code=code,
                        proj_matches_epsg13=proj_matches_epsg13,
                    )
                    if not ok:
                        projjson_mismatches.append((code, msg))

    assert not empty_proj4_regressions, (
        f"Empty to_proj4() for {len(empty_proj4_regressions)} EPSG codes: "
        f"{empty_proj4_regressions[:10]}"
    )
    assert not wkt1_mismatches, (
        f"WKT1 mismatches for {len(wkt1_mismatches)} EPSG codes: {wkt1_mismatches[:10]}"
    )
    assert not wkt2_roundtrip_failures, (
        f"WKT2 round-trip failures for {len(wkt2_roundtrip_failures)} EPSG codes: "
        f"{wkt2_roundtrip_failures[:10]}"
    )
    assert not projjson_mismatches, (
        f"PROJJSON mismatches for {len(projjson_mismatches)} EPSG codes: {projjson_mismatches[:10]}"
    )


def test_registry_esri_exhaustive_sweep():
    """Exhaustively sweep every non-deprecated 2D/projected ESRI CRS against live GDAL/OSR."""
    must_set = {"54009", "54030", "102003", "102008", "54004"}
    entries = terrio.list_crs(authority="ESRI")
    candidates = [
        e
        for e in entries
        if not e.get("deprecated") and e.get("kind") in ("projected", "geographic_2d")
    ]
    assert len(candidates) > 1000, f"expected full ESRI catalog, got {len(candidates)}"

    empty_proj4: list[str] = []
    family_mismatches: list[tuple[str, str, str]] = []
    wkt2_failures: list[tuple[str, str]] = []
    seen: set[str] = set()
    for entry in candidates:
        code = str(entry["code"])
        if code in seen:
            continue
        seen.add(code)
        ref = osr.SpatialReference()
        try:
            ref.SetFromUserInput(f"ESRI:{code}")
        except RuntimeError:
            continue
        tcrs = TerrioCRS.from_authority("ESRI", code)
        ref_p4 = _safe_proj4(ref)
        if ref_p4 and not tcrs.to_proj4().strip():
            empty_proj4.append(code)
        got_wkt = tcrs.to_wkt()
        assert got_wkt, f"Empty to_wkt() for ESRI:{code}"
        ref_wkt1 = _safe_wkt(ref, "WKT1_GDAL")
        if ref_wkt1:
            parsed = osr.SpatialReference()
            parsed.ImportFromWkt(got_wkt)
            if ref_p4:
                got_p4 = _safe_proj4(parsed)
                if _proj_family(got_p4) != _proj_family(ref_p4):
                    family_mismatches.append((code, got_p4, ref_p4))
            if code in must_set:
                assert _same_srs(ref, parsed), (
                    f"ESRI:{code} IsSame failed: {_safe_proj4(parsed)} vs {ref_p4}"
                )
        ref_wkt2 = _safe_wkt(ref, "WKT2_2019")
        if ref_wkt2:
            try:
                t_wkt2 = TerrioCRS.from_wkt(ref_wkt2)
                if code in must_set:
                    assert t_wkt2.equals(tcrs, ignore_axis_order=True), (
                        f"ESRI:{code} WKT2 equals failed"
                    )
            except Exception as exc:  # noqa: BLE001
                wkt2_failures.append((code, str(exc)))

    assert not empty_proj4, (
        f"Empty to_proj4() for {len(empty_proj4)} ESRI codes: {empty_proj4[:10]}"
    )
    assert not family_mismatches, (
        f"Projection family mismatches for {len(family_mismatches)} ESRI codes: "
        f"{family_mismatches[:10]}"
    )
    assert not wkt2_failures, (
        f"WKT2 parse failures for {len(wkt2_failures)} ESRI codes: {wkt2_failures[:10]}"
    )


def test_registry_iau_exhaustive_sweep():
    """Exhaustively sweep every non-deprecated 2D/projected IAU_2015 CRS against live GDAL/OSR."""
    must_set = {"49900", "30100", "49910"}
    entries = terrio.list_crs(authority="IAU_2015")
    candidates = [
        e
        for e in entries
        if not e.get("deprecated") and e.get("kind") in ("projected", "geographic_2d")
    ]
    assert len(candidates) > 2000, f"expected full IAU_2015 catalog, got {len(candidates)}"

    empty_proj4: list[str] = []
    family_mismatches: list[tuple[str, str, str]] = []
    seen: set[str] = set()
    for entry in candidates:
        code = str(entry["code"])
        if code in seen:
            continue
        seen.add(code)
        ref = osr.SpatialReference()
        try:
            ref.SetFromUserInput(f"IAU_2015:{code}")
        except RuntimeError:
            continue
        tcrs = TerrioCRS.from_authority("IAU_2015", code)
        ref_p4 = _safe_proj4(ref)
        if ref_p4 and not tcrs.to_proj4().strip():
            empty_proj4.append(code)
        got_wkt = tcrs.to_wkt()
        assert got_wkt, f"Empty to_wkt() for IAU_2015:{code}"
        ref_wkt1 = _safe_wkt(ref, "WKT1_GDAL")
        if ref_wkt1:
            parsed = osr.SpatialReference()
            parsed.ImportFromWkt(got_wkt)
            if ref_p4:
                got_p4 = _safe_proj4(parsed)
                if _proj_family(got_p4) != _proj_family(ref_p4):
                    family_mismatches.append((code, got_p4, ref_p4))
            if code in must_set:
                assert _same_srs(ref, parsed), (
                    f"IAU_2015:{code} IsSame failed: {_safe_proj4(parsed)} vs {ref_p4}"
                )
                pj = json.loads(tcrs.to_projjson())
                assert pj.get("id", {}).get("authority") == "IAU"

    assert not empty_proj4, (
        f"Empty to_proj4() for {len(empty_proj4)} IAU_2015 codes: {empty_proj4[:10]}"
    )
    assert not family_mismatches, (
        f"Projection family mismatches for {len(family_mismatches)} IAU_2015 codes: "
        f"{family_mismatches[:10]}"
    )


def test_crs_equals_semantic_and_axis_order_matrix():
    """Verify CRS.equals(ignore_axis_order=False/True) agrees with GDAL across representations."""
    # Axis-order pair: EPSG:4326 (lat/lon) vs OGC:CRS84 (lon/lat).
    epsg4326 = TerrioCRS.from_epsg(4326)
    crs84 = TerrioCRS.from_string("OGC:CRS84")
    assert not epsg4326.equals(crs84, ignore_axis_order=False)
    assert epsg4326.equals(crs84, ignore_axis_order=True)

    # Same CRS across authority code, WKT1, WKT2, and PROJJSON.
    for code in (4326, 3857, 32610, 2056, 2154, 27700, 3035, 3031, 3413, 5070, 2263):
        ref = osr.SpatialReference()
        ref.ImportFromEPSG(code)
        t_code = TerrioCRS.from_epsg(code)
        t_wkt1 = TerrioCRS.from_wkt(_safe_wkt(ref, "WKT1_GDAL"))
        t_wkt2 = TerrioCRS.from_wkt(_safe_wkt(ref, "WKT2_2019"))
        t_pj = TerrioCRS.from_string(t_code.to_projjson())
        assert t_code.equals(t_wkt1, ignore_axis_order=True), f"EPSG:{code} code != WKT1"
        assert t_code.equals(t_wkt2, ignore_axis_order=True), f"EPSG:{code} code != WKT2"
        assert t_code.equals(t_pj, ignore_axis_order=True), f"EPSG:{code} code != PROJJSON"

    # Distinct CRSs must not compare equal.
    for a, b in (
        ("EPSG:4326", "EPSG:4269"),
        ("EPSG:4267", "EPSG:4269"),
        ("EPSG:32610", "EPSG:32611"),
        ("EPSG:3857", "EPSG:3395"),
        ("EPSG:3413", "EPSG:3031"),
    ):
        assert not TerrioCRS.from_string(a).equals(TerrioCRS.from_string(b), ignore_axis_order=True)


@pytest.mark.parametrize(
    "definition",
    [
        # Registry EPSG/ESRI CRSs covering geographic, UTM, polar, US survey feet, Swiss, Lambert,
        # Albers, Equal Area, ESRI.
        "EPSG:4326",
        "EPSG:4269",
        "EPSG:3857",
        "EPSG:32610",
        "EPSG:32733",
        "EPSG:3413",
        "EPSG:3031",
        "EPSG:2263",
        "EPSG:2154",
        "EPSG:2056",
        "EPSG:5070",
        "EPSG:6933",
        "EPSG:27700",
        "ESRI:54009",
        "ESRI:54030",
        # Custom PROJ strings without EPSG codes.
        "+proj=laea +lat_0=45 +lon_0=-100 +x_0=0 +y_0=0 +ellps=GRS80 +units=m +no_defs",
        "+proj=laea +lat_0=52 +lon_0=10 +x_0=4321000 +y_0=3210000 +ellps=GRS80 +units=m +no_defs",
        (
            "+proj=lcc +lat_1=33 +lat_2=45 +lat_0=39 +lon_0=-96 "
            "+x_0=0 +y_0=0 +ellps=GRS80 +units=m +no_defs"
        ),
        (
            "+proj=aea +lat_1=29.5 +lat_2=45.5 +lat_0=23 +lon_0=-96 "
            "+x_0=0 +y_0=0 +ellps=WGS84 +units=m +no_defs"
        ),
        "+proj=sinu +lon_0=0 +x_0=0 +y_0=0 +R=6371007.181 +units=m +no_defs",
        "+proj=stere +lat_0=90 +lat_ts=70 +lon_0=-45 +x_0=0 +y_0=0 +ellps=WGS84 +units=m +no_defs",
        "+proj=longlat +ellps=GRS80 +no_defs",
    ],
)
def test_geokeys_and_wkt2_proj4_roundtrip(definition: str):
    """Registry and custom WKT2 CRSs keep non-empty to_proj4(), equality, and GeoKeys parity."""
    ref = osr.SpatialReference()
    ref.SetFromUserInput(definition)
    wkt2 = ref.ExportToWkt(["FORMAT=WKT2_2019"])
    wkt1 = ref.ExportToWkt(["FORMAT=WKT1_GDAL"])

    t_wkt2 = TerrioCRS.from_wkt(wkt2)
    t_wkt1 = TerrioCRS.from_wkt(wkt1)
    assert t_wkt2.to_proj4().strip(), f"empty to_proj4() for WKT2 of {definition}"
    assert t_wkt2.equals(t_wkt1, ignore_axis_order=True), (
        f"expected terrio WKT2 == WKT1 for {definition}"
    )

    if definition.startswith("+"):
        t_proj = TerrioCRS.from_proj4(definition)
        r_wkt2 = RioCRS.from_wkt(wkt2)
        r_wkt1 = RioCRS.from_wkt(wkt1)
        r_proj = RioCRS.from_proj4(definition)
        assert r_wkt2 == r_wkt1
        assert (t_wkt2 == t_proj) == (r_wkt2 == r_proj)

    # GeoTIFF GeoKeys write -> GDAL readback preserves semantic CRS equality.
    arr = np.arange(16, dtype=np.float32).reshape(1, 4, 4)
    transform = rio.Affine(100.0, 0.0, 0.0, 0.0, -100.0, 400.0)
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "crs_roundtrip.tif"
        with rio.open(
            out,
            "w",
            driver="GTiff",
            width=4,
            height=4,
            count=1,
            dtype="float32",
            crs=t_wkt2 if definition.startswith("+") else TerrioCRS.from_string(definition),
            transform=transform,
        ) as dst:
            dst.write(arr)
        gd = gdal.Open(str(out))
        got_srs = gd.GetSpatialRef()
        assert got_srs is not None
        assert _same_srs(ref, got_srs), (
            f"GeoTIFF GeoKeys roundtrip mismatch for {definition}: {got_srs.ExportToWkt()}"
        )


@pytest.mark.parametrize(
    ("src_crs", "dst_crs", "bounds", "densify_pts"),
    [
        # Polar boxes (North & South Polar Stereographic) at multiple densifications.
        ("EPSG:3413", "EPSG:4326", (-3850000.0, -5350000.0, 3750000.0, 5850000.0), 21),
        ("EPSG:3413", "EPSG:4326", (-2000000.0, -2000000.0, 2000000.0, 2000000.0), 2),
        ("EPSG:3031", "EPSG:4326", (-3950000.0, -3950000.0, 3950000.0, 4350000.0), 21),
        ("EPSG:3031", "EPSG:4326", (-1500000.0, -1500000.0, 1500000.0, 1500000.0), 2),
        # Antimeridian-crossing boxes (UTM zone 1 & 60 crossing +/-180 deg, northern & southern).
        ("EPSG:32601", "EPSG:4326", (166021.0, 1000000.0, 500000.0, 5000000.0), 21),
        ("EPSG:32660", "EPSG:4326", (500000.0, 1000000.0, 833978.0, 5000000.0), 21),
        ("EPSG:32701", "EPSG:4326", (166021.0, 5000000.0, 500000.0, 8000000.0), 21),
        ("EPSG:3857", "EPSG:4326", (-20037508.34, -10000000.0, 20037508.34, 10000000.0), 21),
        # Regional boxes.
        ("EPSG:32611", "EPSG:3857", (400000.0, 3900000.0, 600000.0, 4100000.0), 21),
        ("EPSG:4326", "EPSG:3857", (-120.0, 30.0, -110.0, 40.0), 21),
    ],
)
def test_transform_bounds_matrix_matches_rasterio(
    src_crs: str, dst_crs: str, bounds: tuple[float, float, float, float], densify_pts: int
):
    """Polar, antimeridian-crossing, and regional transform_bounds match rasterio/GDAL."""
    got = rio.warp.transform_bounds(src_crs, dst_crs, *bounds, densify_pts=densify_pts)
    expected = rio_transform_bounds(src_crs, dst_crs, *bounds, densify_pts=densify_pts)
    # Explicit absolute tolerances: 1e-6 deg for geographic targets, 1e-3 m for projected targets.
    tol = 1e-6 if dst_crs == "EPSG:4326" else 1e-3
    if dst_crs == "EPSG:4326" and expected[0] > expected[2]:
        # Documented policy (docs/testing.md): antimeridian-crossing boxes into a wrapping
        # geographic target expand to [-180, 180] longitude while matching latitudes exactly.
        assert got[0] == -180.0 and got[2] == 180.0, f"{src_crs}->{dst_crs}: {got} vs {expected}"
        assert math.isclose(got[1], expected[1], rel_tol=0.0, abs_tol=tol)
        assert math.isclose(got[3], expected[3], rel_tol=0.0, abs_tol=tol)
        return
    for a, b in zip(got, expected, strict=True):
        assert math.isclose(a, b, rel_tol=0.0, abs_tol=tol), (
            f"{src_crs}->{dst_crs}: {got} vs {expected} (abs_tol={tol})"
        )
