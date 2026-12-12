"""GeoTIFFs whose CRS has no EPSG code, written by GDAL (`scripts/make_user_crs_fixtures.py`),
read with `terrio.open_raster` (eagerly and lazily) and `terrio.rio`, and checked by
transforming a point into the CRS read, against PROJ's coordinates for GDAL's CRS.
"""

import json
import shutil
import warnings
from pathlib import Path

import pytest

import terrio
import terrio.rio as rio

DATA = Path(__file__).resolve().parents[2] / "crates" / "terrio" / "tests" / "data" / "user_crs"
EXPECTED = json.loads((DATA / "expected.json").read_text())
# terrio computes these projections differently from PROJ: only the presence of a CRS is checked
# (see crates/terrio/tests/user_crs.rs).
PROJECTION_DIFFERS = {"gnom", "mill", "robin", "sinu", "vandg"}


def _crs_of(name: str, how: str) -> str | None:
    """The CRS of a fixture, read one way.

    Args:
        name: The fixture.
        how: `"eager"`, `"lazy"` or `"rio"`.

    Returns:
        str | None: The CRS, as terrio or terrio.rio gives it.
    """
    path = str(DATA / f"{name}.tif")
    if how == "rio":
        with rio.open(path) as ds:
            return ds.crs.to_wkt() if ds.crs else None
    return terrio.open_raster(path, lazy=how == "lazy").crs


@pytest.mark.parametrize("how", ["eager", "lazy", "rio"])
@pytest.mark.parametrize("name", sorted(EXPECTED))
def test_reads_user_defined_crs_as_gdal(name, how):
    """A user-defined CRS is read, and transforms as the one GDAL reads."""
    crs = _crs_of(name, how)
    assert crs is not None and not crs.startswith("EPSG:9001")
    if name in PROJECTION_DIFFERS:
        return
    e = EXPECTED[name]
    (x,), (y,) = terrio.transform_points([e["lon"]], [e["lat"]], "EPSG:4326", crs)
    assert abs(x - e["x"]) < 1e-3 and abs(y - e["y"]) < 1e-3


def test_warns_of_a_projection_it_cannot_read(tmp_path):
    """A GeoKeys projection method terrio does not map warns and leaves the raster without CRS."""
    data = (DATA / "tmerc.tif").read_bytes()
    # ProjCoordTransGeoKey (3075) = 1 (transverse Mercator) -> 5 (oblique Mercator, Rosenmund).
    key = (3075).to_bytes(2, "little") + bytes([0, 0, 1, 0])
    assert data.count(key + bytes([1, 0])) == 1
    path = tmp_path / "rosenmund.tif"
    path.write_bytes(data.replace(key + bytes([1, 0]), key + bytes([5, 0])))
    for lazy in (False, True):
        with pytest.warns(UserWarning, match="projection method 5"):
            assert terrio.open_raster(str(path), lazy=lazy).crs is None
    # A sidecar's CRS takes its place, with no warning.
    shutil.copy(DATA / "sidecar_only.tif.aux.xml", f"{path}.aux.xml")
    for lazy in (False, True):
        with warnings.catch_warnings():
            warnings.simplefilter("error")
            assert terrio.open_raster(str(path), lazy=lazy).crs == "EPSG:32613"


def test_sidecar_crs_overrides_geokeys(tmp_path):
    """A `.aux.xml` sidecar's CRS overrides the GeoKeys, as GDAL reads it."""
    for name in ("sidecar_override.tif", "sidecar_override.tif.aux.xml"):
        shutil.copy(DATA / name, tmp_path / name)
    path = str(tmp_path / "sidecar_override.tif")
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        assert terrio.open_raster(path).crs == "EPSG:32614"
    (tmp_path / "sidecar_override.tif.aux.xml").unlink()
    assert terrio.open_raster(path).crs == "EPSG:32613"


def test_translate_passes_on_the_warnings_of_opening_its_path(tmp_path):
    """`translate` of a path warns as opening it does (here, of an unreadable projection)."""
    data = (DATA / "tmerc.tif").read_bytes()
    key = (3075).to_bytes(2, "little") + bytes([0, 0, 1, 0])
    path = tmp_path / "rosenmund.tif"
    path.write_bytes(data.replace(key + bytes([1, 0]), key + bytes([5, 0])))
    with pytest.warns(UserWarning, match="projection method 5"):
        assert terrio.translate(str(path), srcwin=(0, 0, 2, 2)).crs is None


def _read_geokeys(path: Path) -> tuple[dict[int, int], dict[int, str]]:
    """Read SHORT and ASCII GeoKeys directly from a little-endian classic GeoTIFF."""
    import struct

    data = path.read_bytes()
    (ifd_off,) = struct.unpack_from("<I", data, 4)
    (count,) = struct.unpack_from("<H", data, ifd_off)
    directory: list[tuple[int, int, int, int]] = []
    ascii_blob = ""
    for i in range(count):
        tag, _typ, n, val_off = struct.unpack_from("<HHII", data, ifd_off + 2 + i * 12)
        if tag == 34735:
            start = ifd_off + 2 + i * 12 + 8 if n <= 2 else val_off
            shorts = struct.unpack_from(f"<{n}H", data, start)
            for j in range(4, len(shorts), 4):
                directory.append(shorts[j : j + 4])
        elif tag == 34737:
            start = ifd_off + 2 + i * 12 + 8 if n <= 4 else val_off
            ascii_blob = data[start : start + n].decode("utf-8", errors="replace").rstrip("\x00")
    short_keys = {k: v for k, loc, _n, v in directory if loc == 0}
    ascii_keys = {}
    for k, loc, n, off in directory:
        if loc == 34737:
            val = ascii_blob[off : off + n]
            ascii_keys[k] = val[:-1] if val.endswith("|") else val
    return short_keys, ascii_keys


NAMED_ELLIPSOIDS = [
    ("WGS84", 7030),
    ("GRS80", 7019),
    ("WGS72", 32767),
    ("bessel", 32767),
    ("intl", 32767),
    ("clrk66", 32767),
    ("clrk80", 32767),
    ("clrk80ign", 32767),
    ("airy", 32767),
    ("mod_airy", 32767),
    ("krass", 32767),
    ("aust_SA", 32767),
    ("helmert", 32767),
    ("GRS67", 32767),
    ("evrst30", 32767),
    ("sphere", 32767),
]


@pytest.mark.parametrize(("ellps", "expected_ell_key"), NAMED_ELLIPSOIDS)
def test_user_defined_projected_crs_round_trips_with_gdal_and_terrio(
    tmp_path, ellps, expected_ell_key
):
    """A user-defined projected CRS on any named ellipsoid writes `GeogCitationGeoKey` and
    `GeogEllipsoidGeoKey` (7019 for GRS80, 7030 for WGS84) as GDAL 3.12.1 writes them, from both
    PROJ strings and WKT through both `terrio.rio` and `terrio.Raster.write`, and reads back equal
    in both GDAL/rasterio and terrio."""
    import numpy as np
    from affine import Affine

    rasterio = pytest.importorskip("rasterio")

    spec = (
        f"+proj=laea +lat_0=52 +lon_0=10 +x_0=4321000 +y_0=3210000 +ellps={ellps} +units=m +no_defs"
    )
    ref_gdal = rasterio.crs.CRS.from_proj4(spec)
    ref_terrio = rio.CRS.from_proj4(spec)
    gdal_wkt = ref_gdal.to_wkt()
    terrio_wkt = ref_terrio.to_wkt()

    arr = np.zeros((1, 4, 4), dtype=np.uint8)
    for mode, crs_in in (
        ("rio_proj", spec),
        ("rio_wkt", terrio_wkt),
        ("rio_gdal_wkt", gdal_wkt),
        ("raster_proj", spec),
        ("raster_wkt", terrio_wkt),
        ("raster_gdal_wkt", gdal_wkt),
    ):
        path = tmp_path / f"{ellps}_{mode}.tif"
        if mode.startswith("raster_"):
            terrio.Raster.from_array(arr, (0, 10, 0, 0, 0, -10), crs=crs_in).write(str(path))
        else:
            with rio.open(
                str(path),
                "w",
                driver="GTiff",
                height=4,
                width=4,
                count=1,
                dtype="uint8",
                crs=crs_in,
                transform=Affine(10, 0, 0, 0, -10, 0),
            ) as dst:
                dst.write(arr)

        short_keys, ascii_keys = _read_geokeys(path)
        assert short_keys.get(2056) == expected_ell_key, f"{ellps} {mode}: {short_keys}"
        citation = ascii_keys.get(2049, "")
        assert "GCS Name = " in citation and "Datum = " in citation and "Primem = " in citation
        assert ("Ellipsoid = " in citation) == (expected_ell_key == 32767), citation

        with rasterio.open(str(path)) as src:
            assert src.crs == ref_gdal, f"GDAL mismatch for {ellps} {mode}: {src.crs.to_wkt()}"
        with rio.open(str(path)) as src:
            assert src.crs == ref_terrio, f"terrio.rio mismatch for {ellps} {mode}"
        for lazy in (False, True):
            r = terrio.open_raster(str(path), lazy=lazy)
            assert r.crs is not None
            assert rio.CRS.from_wkt(r.crs) == ref_terrio


def test_user_defined_crs_edge_cases_round_trip_with_gdal_and_terrio(tmp_path):
    """Custom/unnamed ellipsoids, code-less geographic CRSs, non-Greenwich prime meridians, and
    named datums with `+towgs84` round-trip through `terrio.rio` and `terrio.Raster.write` and
    read back equal in GDAL 3.12.1 and terrio."""
    import numpy as np
    from affine import Affine

    rasterio = pytest.importorskip("rasterio")

    arr = np.zeros((1, 4, 4), dtype=np.uint8)
    projected_cases = [
        (
            "custom_arf",
            "+proj=laea +lat_0=52 +lon_0=10 +a=6378000 +rf=300 +units=m +no_defs",
            False,
        ),
        ("custom_sphere", "+proj=laea +lat_0=52 +lon_0=10 +R=6371000 +units=m +no_defs", False),
        (
            "pm_paris",
            "+proj=laea +lat_0=46 +lon_0=0 +ellps=GRS80 +pm=paris +units=m +no_defs",
            False,
        ),
        (
            "pm_numeric",
            "+proj=laea +lat_0=46 +lon_0=0 +ellps=GRS80 +pm=2.5 +units=m +no_defs",
            False,
        ),
        (
            "towgs84_3",
            "+proj=laea +lat_0=52 +lon_0=10 +ellps=intl +towgs84=10,20,30 +units=m +no_defs",
            False,
        ),
        (
            "towgs84_7",
            "+proj=laea +lat_0=52 +lon_0=10 +ellps=bessel "
            "+towgs84=598.1,73.7,418.2,0.202,0.045,-2.455,6.7 +units=m +no_defs",
            False,
        ),
        (
            "named_datum_grs80",
            'PROJCS["MyLAEA",GEOGCS["MyGCS",DATUM["My_Custom_Datum",'
            'SPHEROID["GRS 1980",6378137,298.257222101,AUTHORITY["EPSG","7019"]],'
            'TOWGS84[10,20,30,0,0,0,0]],PRIMEM["Greenwich",0],'
            'UNIT["degree",0.0174532925199433]],'
            'PROJECTION["Lambert_Azimuthal_Equal_Area"],'
            'PARAMETER["latitude_of_center",52],PARAMETER["longitude_of_center",10],'
            'PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]',
            True,
        ),
        (
            "named_datum_custom_ellps_pm",
            'PROJCS["MyLAEA",GEOGCS["MyGCS",DATUM["My_Custom_Datum",'
            'SPHEROID["My_Ellps",6378000,300],TOWGS84[10,20,30,0,0,0,0]],'
            'PRIMEM["My_PM",5.5],UNIT["degree",0.0174532925199433]],'
            'PROJECTION["Lambert_Azimuthal_Equal_Area"],'
            'PARAMETER["latitude_of_center",52],PARAMETER["longitude_of_center",10],'
            'PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]',
            True,
        ),
    ]
    for label, crs_in, is_wkt in projected_cases:
        ref_gdal = (
            rasterio.crs.CRS.from_wkt(crs_in) if is_wkt else rasterio.crs.CRS.from_proj4(crs_in)
        )
        ref_terrio = rio.CRS.from_wkt(crs_in) if is_wkt else rio.CRS.from_proj4(crs_in)
        for writer in ("rio", "raster"):
            path = tmp_path / f"{label}_{writer}.tif"
            if writer == "raster":
                terrio.Raster.from_array(arr, (0, 10, 0, 0, 0, -10), crs=crs_in).write(str(path))
            else:
                with rio.open(
                    str(path),
                    "w",
                    driver="GTiff",
                    height=4,
                    width=4,
                    count=1,
                    dtype="uint8",
                    crs=crs_in,
                    transform=Affine(10, 0, 0, 0, -10, 0),
                ) as dst:
                    dst.write(arr)
            _short_keys, ascii_keys = _read_geokeys(path)
            assert 2049 in ascii_keys, f"{label} {writer}: missing GeogCitationGeoKey"
            with rasterio.open(str(path)) as src:
                assert src.crs == ref_gdal, (
                    f"GDAL mismatch for {label} {writer}: {src.crs.to_wkt()}"
                )
            with rio.open(str(path)) as src:
                assert src.crs == ref_terrio, f"terrio mismatch for {label} {writer}"

    # Geographic CRSs with no EPSG code: GDAL's own GeoTIFF readback defaults axis order to
    # Lat/Lon, so compare against a GeoTIFF written by GDAL for the same CRS as well as terrio.
    for label, spec, expected_key in (
        ("geog_grs80", "+proj=longlat +ellps=GRS80 +no_defs", 7019),
        ("geog_intl", "+proj=longlat +ellps=intl +no_defs", 32767),
        ("geog_custom", "+proj=longlat +a=6378000 +rf=300 +no_defs", 32767),
    ):
        gdal_path = tmp_path / f"{label}_gdal.tif"
        with rasterio.open(
            str(gdal_path),
            "w",
            driver="GTiff",
            height=4,
            width=4,
            count=1,
            dtype="uint8",
            crs=spec,
            transform=Affine(0.1, 0, 0, 0, -0.1, 0),
        ) as dst:
            dst.write(arr)
        with rasterio.open(str(gdal_path)) as gsrc:
            gdal_crs = gsrc.crs
        ref_terrio = rio.CRS.from_proj4(spec)
        for writer in ("rio", "raster"):
            path = tmp_path / f"{label}_{writer}.tif"
            if writer == "raster":
                terrio.Raster.from_array(arr, (0, 0.1, 0, 0, 0, -0.1), crs=spec).write(str(path))
            else:
                with rio.open(
                    str(path),
                    "w",
                    driver="GTiff",
                    height=4,
                    width=4,
                    count=1,
                    dtype="uint8",
                    crs=spec,
                    transform=Affine(0.1, 0, 0, 0, -0.1, 0),
                ) as dst:
                    dst.write(arr)
            short_keys, ascii_keys = _read_geokeys(path)
            assert short_keys.get(2056) == expected_key
            assert 2049 in ascii_keys
            with rasterio.open(str(path)) as src:
                assert src.crs == gdal_crs and src.crs.to_wkt() == gdal_crs.to_wkt()
            with rio.open(str(path)) as src:
                assert src.crs == ref_terrio
