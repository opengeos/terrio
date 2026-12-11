"""Coverage and GDAL parity of ``terrio.rio.CRS.to_proj4()`` and ``to_dict()``.

Reference behavior: GDAL 3.13.3 / PROJ 9.9.0 (``OSRExportToProj4``).
"""

import re
import warnings

import numpy as np
import pytest

from terrio import _terrio
from terrio.rio.crs import CRS

REPRESENTATIVE_PROJECTED = [
    (2056, "somerc", {"k_0": 1, "ellps": "bessel"}),
    (3078, "omerc", {"no_uoff": True, "datum": "NAD83"}),
    (2066, "cass", {"to_meter": 0.201166195164}),
    (3139, "cass", {"hyperbolic": True, "units": "link"}),
    (2046, "tmerc", {"axis": "wsu", "ellps": "WGS84"}),
    (6933, "cea", {"lat_ts": 30, "datum": "WGS84"}),
    (8857, "eqearth", {"datum": "WGS84"}),
    (5472, "poly", {"ellps": "clrk66"}),
    (27200, "nzmg", {"ellps": "intl"}),
    (31300, "lcc", {"lat_0": 90, "ellps": "intl"}),
    (27561, "lcc", {"lat_0": 49.5, "lat_1": 49.5, "pm": "paris", "ellps": "clrk80ign"}),
    (27572, "lcc", {"lat_0": 46.8, "lat_1": 46.8, "pm": "paris", "ellps": "clrk80ign"}),
    (9311, "laea", {"R_A": True, "datum": "NAD27"}),
]

UNSUPPORTED_EPSG_CODES = [
    2218,  # Lambert Conic Conformal (West Orientated)
    2963,  # Bonne (South Orientated)
    2985,  # Polar Stereographic (variant C)
    22300,  # Tunisia Mining Grid
    22700,  # Lambert Conic Near-Conformal
]


def _area_center_error_m(pyproj, code: int, proj4: str) -> float:
    """Distance in metres between EPSG:code and PROJ's reading of ``proj4`` at area center.

    Starts from the EPSG CRS's own base geographic CRS so a dropped prime meridian or
    unconverted angular unit (such as grads) shows up immediately.
    """
    crs = pyproj.CRS.from_epsg(code)
    w, s, e, n = crs.area_of_use.bounds
    lonlat = pyproj.Transformer.from_crs("EPSG:4326", crs.geodetic_crs, always_xy=True).transform(
        (w + e) / 2, (s + n) / 2
    )
    x, y = pyproj.Transformer.from_crs(crs.geodetic_crs, crs, always_xy=True).transform(*lonlat)
    xp, yp = pyproj.Transformer.from_crs(
        crs.geodetic_crs, pyproj.CRS(proj4), always_xy=True
    ).transform(*lonlat)
    return float(np.hypot(x - xp, y - yp))


@pytest.mark.parametrize("code,method,expected_items", REPRESENTATIVE_PROJECTED)
def test_projected_epsg_methods_and_grad_prime_meridians_round_trip(code, method, expected_items):
    """EPSG projection methods, flags, grads and prime meridians export accurately."""
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", UserWarning)
        crs = CRS.from_epsg(code)
        proj4 = crs.to_proj4()
        params = crs.to_dict()
        from_wkt = CRS.from_wkt(crs.to_wkt())
        assert from_wkt.to_proj4() == proj4
        assert from_wkt.to_dict() == params

    assert proj4
    assert params["proj"] == method
    for key, value in expected_items.items():
        assert params[key] == value

    rebuilt = CRS.from_dict(params)
    assert rebuilt.to_proj4() == proj4
    assert rebuilt.to_dict() == params

    pyproj = pytest.importorskip("pyproj")
    assert _area_center_error_m(pyproj, code, proj4) < 1e-3

    rasterio_crs = pytest.importorskip("rasterio.crs")
    assert rasterio_crs.CRS.from_epsg(code).to_proj4()


def test_grad_geographic_paris_meridian_exports_pm_paris():
    """A geographic CRS in grads on the Paris meridian exports ``+pm=paris``."""
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", UserWarning)
        crs = CRS.from_epsg(4807)
        proj4 = crs.to_proj4()
        params = crs.to_dict()
    assert (
        proj4 == "+proj=longlat +ellps=clrk80ign +pm=paris +towgs84=-168,-60,320,0,0,0,0 +no_defs"
    )
    assert params == {
        "proj": "longlat",
        "ellps": "clrk80ign",
        "pm": "paris",
        "towgs84": "-168,-60,320,0,0,0,0",
        "no_defs": True,
    }


@pytest.mark.parametrize("code", UNSUPPORTED_EPSG_CODES)
def test_gdal_unsupported_epsg_methods_export_empty(code):
    """EPSG CRSs with no GDAL PROJ string return empty strings and dicts."""
    crs = CRS.from_epsg(code)
    assert crs.to_proj4() == ""
    assert crs.to_dict() == {}
    rasterio_crs = pytest.importorskip("rasterio.crs")
    assert rasterio_crs.CRS.from_epsg(code).to_proj4() == ""


def test_engineering_crs_exports_empty():
    """An engineering CRS has no PROJ string and returns empty string and dict."""
    local = (
        'LOCAL_CS["Engineering",LOCAL_DATUM["site",0],UNIT["metre",1],'
        'AXIS["X",EAST],AXIS["Y",NORTH]]'
    )
    crs = CRS.from_wkt(local)
    assert crs.to_proj4() == ""
    assert crs.to_dict() == {}


def test_proj4_export_preserves_quoted_whitespace_and_dms_prime_meridian():
    """Quoted values with whitespace and DMS seconds survive ``to_dict`` and ``to_proj4``."""
    geoid = (
        '+proj=longlat +datum=WGS84 +geoidgrids="egm96 15.gtx" +geoid_crs=WGS84 +vunits=m +no_defs'
    )
    crs = CRS.from_proj4(geoid)
    params = crs.to_dict()
    assert params["geoidgrids"] == "egm96 15.gtx"
    assert crs.to_proj4() == geoid
    assert CRS.from_dict(params).to_proj4() == geoid

    dms_wkt = (
        'GEOGCS["unknown",DATUM["unknown",SPHEROID["clrk80ign",6378249.2,293.466021293627]],'
        'PRIMEM["Paris",2.33722917],UNIT["degree",0.0174532925199433],'
        'EXTENSION["PROJ4","+proj=longlat +ellps=clrk80ign +pm=2d20\'14.025""E +no_defs"]]'
    )
    dms_crs = CRS.from_wkt(dms_wkt)
    assert dms_crs.to_dict()["pm"] == "2d20'14.025\"E"
    assert "+pm=2d20'14.025\"E" in dms_crs.to_proj4()

    # A value starting with `"` without whitespace must be quoted so later parameters stay intact.
    from terrio.rio.crs import _format_proj_token, _proj_dict

    leading_quote = " ".join(
        _format_proj_token(k, v)
        for k, v in [("proj", "longlat"), ("title", '"Foo'), ("ellps", "GRS80")]
    )
    assert _proj_dict(leading_quote) == {"proj": "longlat", "title": '"Foo', "ellps": "GRS80"}

    embedded_eq_quote = " ".join(
        _format_proj_token(k, v)
        for k, v in [("proj", "longlat"), ("title", 'a="b'), ("ellps", "GRS80")]
    )
    assert _proj_dict(embedded_eq_quote) == {"proj": "longlat", "title": 'a="b', "ellps": "GRS80"}


def test_all_non_deprecated_epsg_crss_match_native_gdal_export_and_proj_accuracy():
    """Every non-deprecated EPSG projected and geographic 2D CRS exports as GDAL does."""
    pyproj = pytest.importorskip("pyproj")
    pyproj_db = pytest.importorskip("pyproj.database")

    infos = pyproj_db.query_crs_info(
        auth_name="EPSG", pj_types=["PROJECTED_CRS", "GEOGRAPHIC_2D_CRS"]
    )
    assert len(infos) > 5000

    # South/west-axis Cassini grids whose axis orientation PROJ4 strings cannot express
    # (GDAL and rasterio write the exact same PROJ string).
    axis_dropped_by_proj4 = {8044, 8045}
    # PROJ 9.9.0 / GDAL 3.13.3 added +proj=tmerczoned for UTM grid systems.
    proj_version = tuple(int(part) for part in pyproj.proj_version_str.split(".")[:2])
    proj_99_only = {32600, 32700} if proj_version < (9, 9) else set()

    checked = 0
    empty_codes = set()
    sample_accuracy_codes: list[int] = []

    with warnings.catch_warnings():
        warnings.simplefilter("ignore", UserWarning)
        for info in infos:
            code = int(info.code)
            crs = CRS.from_epsg(code)
            p4 = crs.to_proj4()
            native = _terrio.crs_to_proj4_gdal(f"EPSG:{code}") or ""
            assert p4 == native, f"EPSG:{code}: {p4!r} != {native!r}"
            d = crs.to_dict()
            assert bool(d) == bool(p4), f"EPSG:{code}: to_dict/to_proj4 emptiness mismatch"
            checked += 1
            if not p4:
                empty_codes.add(code)
                continue
            # Check coordinate accuracy for every non-Greenwich PM CRS and every projection family
            # outside the common utm/tmerc/lcc/merc/aea/stere families (plus Swiss/Michigan/etc.).
            if (
                info.type.name == "PROJECTED_CRS"
                and code not in axis_dropped_by_proj4
                and code not in proj_99_only
                and (
                    "+pm=" in p4
                    or "+axis=" in p4
                    or "+no_uoff" in p4
                    or "+hyperbolic" in p4
                    or "+R_A" in p4
                    or d.get("proj") not in {"utm", "tmerc", "lcc", "merc", "aea", "stere"}
                )
            ):
                sample_accuracy_codes.append(code)

    assert checked == len(infos)
    # Guard that the filtered accuracy sample covers at least 150 diverse EPSG CRSs
    # (currently ~1,400+ sampled) and that only the ~21 GDAL-unrepresentable methods are empty.
    assert len(sample_accuracy_codes) > 150
    assert set(UNSUPPORTED_EPSG_CODES).issubset(empty_codes)
    assert len(empty_codes) <= 25
    try:
        import rasterio.crs as rasterio_crs
    except ImportError:
        rasterio_crs = None
    if rasterio_crs is not None:
        for code in empty_codes:
            assert rasterio_crs.CRS.from_epsg(code).to_proj4() == "", f"EPSG:{code}"

    for code in sample_accuracy_codes:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", UserWarning)
            p4 = CRS.from_epsg(code).to_proj4()
        # Strip GDAL's single-area +towgs84 when checking pure projection fidelity from
        # crs.geodetic_crs -> crs so differing datum-level vs zone-level Helmert shifts do not
        # mask projection accuracy.
        p4_proj = re.sub(r"\s*\+towgs84=\S+", "", p4)
        err = _area_center_error_m(pyproj, code, p4_proj)
        assert err < 1e-3, f"EPSG:{code} off by {err:.3f} m ({p4})"
