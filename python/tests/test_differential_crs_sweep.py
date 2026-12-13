# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Differential CRS registry and transform_bounds sweeps against live GDAL/PROJ/rasterio.

Part of #1739 (Workstream 3): systematically exercises EPSG/ESRI/IAU registry CRSs,
WKT2/PROJ4/GeoKeys round-trips, semantic CRS equality, and polar/antimeridian
transform_bounds against live osgeo.osr / rasterio.
"""

from __future__ import annotations

import math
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


def _proj_version() -> tuple[int, int]:
    return (int(osr.GetPROJVersionMajor()), int(osr.GetPROJVersionMinor()))


def test_registry_epsg_proj4_and_wkt_sweep():
    """Verify a broad stratified sweep of EPSG CRSs produces valid WKT and PROJ4 matching GDAL."""
    entries = terrio.list_crs(authority="EPSG")
    # Focus on non-deprecated projected and geographic 2D CRSs.
    candidates = [
        e
        for e in entries
        if not e.get("deprecated")
        and e.get("kind") in ("projected", "geographic_2d")
        and str(e.get("code", "")).isdigit()
    ]
    assert len(candidates) > 3000, f"expected full EPSG catalog, got {len(candidates)}"

    # Include previously regressing codes plus a deterministic stride across the table.
    must_check = {
        4326,
        4269,
        3857,
        2056,
        6933,
        2154,
        27700,
        32610,
        32733,
        3413,
        3031,
        5070,
        2263,
        28355,
    }
    sampled = [e for e in candidates if int(e["code"]) in must_check]
    sampled.extend(candidates[::15])

    # Terrio embeds EPSG v13.102 (PROJ 9.9.0); earlier PROJ releases (e.g. 9.8.1 in GDAL 3.12.2)
    # ship EPSG v12 datum names (ETRS89 vs ETRS89-AUT_2002 / EUREF89, JGD2011 vs JGD2024).
    proj_matches_epsg13 = _proj_version() >= (9, 9)
    empty_proj4_regressions: list[tuple[int, str]] = []
    wkt_mismatches: list[tuple[int, str]] = []
    seen: set[int] = set()
    for entry in sampled:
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

        got_wkt = tcrs.to_wkt()
        # Skip WKT1 comparison for methods GDAL cannot represent in WKT1/PROJ4 (e.g. tmerczoned).
        try:
            ref_wkt1 = ref.ExportToWkt(["FORMAT=WKT1_GDAL"])
        except RuntimeError:
            ref_wkt1 = ""
        if not ref_wkt1 or not ref_p4 or "+proj=tmerczoned" in ref_p4:
            continue
        parsed = osr.SpatialReference()
        try:
            parsed.ImportFromWkt(got_wkt)
        except RuntimeError as exc:
            wkt_mismatches.append((code, f"unparseable WKT: {exc}"))
            continue
        if not _same_srs(ref, parsed):
            parsed_p4 = _safe_proj4(parsed)
            if (
                not proj_matches_epsg13
                and parsed_p4
                and _norm_proj4_params(parsed_p4) == _norm_proj4_params(ref_p4)
            ):
                continue
            wkt_mismatches.append((code, f"WKT not IsSame ({parsed_p4} vs {ref_p4})"))

    assert not empty_proj4_regressions, (
        f"Empty to_proj4() for EPSG codes: {empty_proj4_regressions[:10]}"
    )
    assert not wkt_mismatches, f"WKT mismatches vs GDAL: {wkt_mismatches[:10]}"


def test_registry_esri_and_iau_sweep():
    """Verify ESRI/IAU_2015 CRSs parse in GDAL, match projection family, and key codes IsSame."""
    import re

    def _proj_family(proj4: str) -> str:
        match = re.search(r"\+proj=(\S+)", proj4)
        return match.group(1) if match else ""

    for authority, must_codes in (
        ("ESRI", ("54009", "54030", "102003", "102008", "54004")),
        ("IAU_2015", ("49900", "30100", "49910")),
    ):
        entries = terrio.list_crs(authority=authority)
        candidates = [
            e
            for e in entries
            if not e.get("deprecated") and e.get("kind") in ("projected", "geographic_2d")
        ]
        assert candidates, f"expected {authority} entries"
        must_set = set(must_codes)
        sampled = [e for e in candidates if str(e["code"]) in must_set] + candidates[::40]
        seen: set[str] = set()
        for entry in sampled:
            code = str(entry["code"])
            if code in seen:
                continue
            seen.add(code)
            ref = osr.SpatialReference()
            try:
                ref.SetFromUserInput(f"{authority}:{code}")
            except RuntimeError:
                continue
            tcrs = TerrioCRS.from_authority(authority, code)
            ref_p4 = _safe_proj4(ref)
            if ref_p4:
                assert tcrs.to_proj4().strip(), f"Empty to_proj4() for {authority}:{code}"
            got_wkt = tcrs.to_wkt()
            assert got_wkt, f"Empty to_wkt() for {authority}:{code}"
            try:
                ref_wkt1 = ref.ExportToWkt(["FORMAT=WKT1_GDAL"])
            except RuntimeError:
                ref_wkt1 = ""
            if not ref_wkt1:
                continue
            parsed = osr.SpatialReference()
            parsed.ImportFromWkt(got_wkt)
            if ref_p4:
                got_p4 = _safe_proj4(parsed)
                assert _proj_family(got_p4) == _proj_family(ref_p4), (
                    f"{authority}:{code} projection differs: {got_p4} vs {ref_p4}"
                )
            if code in must_set:
                assert _same_srs(ref, parsed), (
                    f"{authority}:{code} IsSame failed: {_safe_proj4(parsed)} vs {ref_p4}"
                )


@pytest.mark.parametrize(
    "proj_str",
    [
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
def test_custom_wkt2_proj4_equality_and_geotiff_roundtrip(proj_str: str):
    """WKT2 without EPSG code keeps non-empty to_proj4(), semantic equality, and GeoKeys parity."""
    ref = osr.SpatialReference()
    ref.ImportFromProj4(proj_str)
    wkt2 = ref.ExportToWkt(["FORMAT=WKT2_2019"])
    wkt1 = ref.ExportToWkt(["FORMAT=WKT1_GDAL"])

    t_wkt2 = TerrioCRS.from_wkt(wkt2)
    t_wkt1 = TerrioCRS.from_wkt(wkt1)
    t_proj = TerrioCRS.from_proj4(proj_str)

    r_wkt2 = RioCRS.from_wkt(wkt2)
    r_wkt1 = RioCRS.from_wkt(wkt1)
    r_proj = RioCRS.from_proj4(proj_str)

    assert t_wkt2.to_proj4().strip(), f"empty to_proj4() for WKT2 of {proj_str}"
    assert r_wkt2 == r_wkt1, f"expected rasterio reference WKT2 == WKT1 for {proj_str}"
    assert t_wkt2 == t_wkt1, f"expected terrio WKT2 == WKT1 for {proj_str}"
    assert (t_wkt2 == t_proj) == (r_wkt2 == r_proj)

    # GeoTIFF write -> GDAL readback preserves semantic CRS equality.
    arr = np.arange(16, dtype=np.float32).reshape(1, 4, 4)
    transform = rio.Affine(100.0, 0.0, 0.0, 0.0, -100.0, 400.0)
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "custom_crs.tif"
        with rio.open(
            out,
            "w",
            driver="GTiff",
            width=4,
            height=4,
            count=1,
            dtype="float32",
            crs=t_wkt2,
            transform=transform,
        ) as dst:
            dst.write(arr)
        gd = gdal.Open(str(out))
        got_srs = gd.GetSpatialRef()
        assert got_srs is not None
        assert _same_srs(ref, got_srs), f"GeoTIFF roundtrip CRS mismatch: {got_srs.ExportToWkt()}"


@pytest.mark.parametrize(
    ("src_crs", "dst_crs", "bounds", "densify_pts"),
    [
        ("EPSG:3413", "EPSG:4326", (-3850000.0, -5350000.0, 3750000.0, 5850000.0), 21),
        ("EPSG:3031", "EPSG:4326", (-3950000.0, -3950000.0, 3950000.0, 4350000.0), 21),
        ("EPSG:3857", "EPSG:4326", (-20037508.34, -10000000.0, 20037508.34, 10000000.0), 21),
        ("EPSG:32601", "EPSG:4326", (500000.0, 1000000.0, 833978.0, 5000000.0), 21),
        ("EPSG:32611", "EPSG:3857", (400000.0, 3900000.0, 600000.0, 4100000.0), 21),
        ("EPSG:4326", "EPSG:3857", (-120.0, 30.0, -110.0, 40.0), 21),
    ],
)
def test_transform_bounds_matrix_matches_rasterio(
    src_crs: str, dst_crs: str, bounds: tuple[float, float, float, float], densify_pts: int
):
    """Polar, antimeridian-adjacent, and regional transform_bounds match rasterio/GDAL."""
    got = rio.warp.transform_bounds(src_crs, dst_crs, *bounds, densify_pts=densify_pts)
    expected = rio_transform_bounds(src_crs, dst_crs, *bounds, densify_pts=densify_pts)
    # Explicit absolute tolerances: 1e-6 deg for geographic targets, 1e-3 m for projected targets.
    tol = 1e-6 if dst_crs == "EPSG:4326" else 1e-3
    for a, b in zip(got, expected, strict=True):
        assert math.isclose(a, b, rel_tol=0.0, abs_tol=tol), (
            f"{src_crs}->{dst_crs}: {got} vs {expected} (abs_tol={tol})"
        )
