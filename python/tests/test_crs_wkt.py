"""The WKT terrio writes for a CRS given as a PROJ string (`CRS.to_wkt()`, and the CRS of the
GeoTIFFs it writes) describes the same CRS (#124): PROJ (pyproj) reading the WKT gives PROJ's
coordinates for the PROJ string, terrio reading it terrio's, and rasterio (GDAL) reads a GeoTIFF
terrio writes as the PROJ string. Each engine is compared with itself: for some projections terrio
and PROJ differ on the PROJ string itself. The tests are skipped when pyproj or rasterio is not
installed.
"""

import json
import math
import warnings

import numpy as np
import pytest

import terrio
import terrio.rio as trio

W = "+ellps=WGS84 +units=m"
B = "+ellps=bessel +units=m"
# name: (PROJ string, a point near which it is checked)
CASES = {
    # The issue's.
    "merc lat_ts": (f"+proj=merc +lat_ts=33 +lon_0=-100 {W}", (-95.0, 40.0)),
    "lcc 1SP k_0": (f"+proj=lcc +lat_1=40 +lat_0=40 +lon_0=-96 +k_0=0.999 {W}", (-90.0, 45.0)),
    "somerc": (f"+proj=somerc +lat_0=46.95 +lon_0=7.44 {B}", (8.0, 47.0)),
    "krovak": (f"+proj=krovak {B}", (15.0, 50.0)),
    "krovak swu": (f"+proj=krovak +axis=swu {B}", (15.0, 50.0)),
    "hammer": (f"+proj=hammer {W}", (30.0, 40.0)),
    "nzmg": ("+proj=nzmg +ellps=intl +units=m", (174.0, -41.0)),
    "merc k": (f"+proj=merc +k=0.99 +lon_0=-100 {W}", (-95.0, 40.0)),
    "eqc lat_ts": (f"+proj=eqc +lat_ts=30 {W}", (10.0, 40.0)),
    "omerc A": (
        f"+proj=omerc +lat_0=4 +lonc=115 +alpha=53.31 +gamma=53.13 +k=0.99984 +no_uoff {W}",
        (116.0, 5.0),
    ),
    "omerc gamma": (
        f"+proj=omerc +lat_0=4 +lonc=115 +alpha=53.31 +gamma=40 +k=0.99984 {W}",
        (116.0, 5.0),
    ),
    "loxim": (f"+proj=loxim +lat_1=40 {W}", (30.0, 50.0)),
    "collg": (f"+proj=collg {W}", (30.0, 40.0)),
    "us-ft": (
        "+proj=tmerc +lon_0=-100 +k=0.9996 +x_0=500000 +ellps=WGS84 +units=us-ft",
        (-95.0, 40.0),
    ),
    "towgs84": (f"+proj=tmerc +lon_0=-100 +towgs84=100,50,-30 {W}", (-95.0, 40.0)),
    "pm ferro": (f"+proj=tmerc +lon_0=10 +pm=ferro {W}", (28.0, 48.0)),
    "etmerc": (f"+proj=etmerc +lon_0=10 {W}", (12.0, 48.0)),
    # Every other projection terrio computes, with parameters other than the defaults.
    "tmerc": (f"+proj=tmerc +lat_0=5 +lon_0=10 +k=0.9995 +x_0=1000 +y_0=2000 {W}", (12.0, 8.0)),
    "tmerc south": (f"+proj=tmerc +axis=wsu +lon_0=29 {W}", (28.0, -26.0)),
    "utm south": (f"+proj=utm +zone=33 +south {W}", (14.0, -30.0)),
    "datum": ("+proj=utm +zone=33 +datum=WGS84 +units=m", (14.0, 30.0)),
    "datum OSGB36": (
        "+proj=tmerc +lat_0=49 +lon_0=-1 +k=0.9996 +x_0=400000 +y_0=-100000 +datum=OSGB36",
        (-2.0, 53.0),
    ),
    "lcc 2SP": (
        f"+proj=lcc +lat_1=33 +lat_2=45 +lat_0=39 +lon_0=-96 +x_0=1000 +y_0=2000 {W}",
        (-90.0, 41.0),
    ),
    "lcc 2SP k": (
        f"+proj=lcc +lat_1=33 +lat_2=45 +lat_0=39 +lon_0=-96 +k_0=0.999 {W}",
        (-90.0, 41.0),
    ),
    "aea": (
        f"+proj=aea +lat_1=29.5 +lat_2=45.5 +lat_0=23 +lon_0=-96 +x_0=1000 +y_0=2000 {W}",
        (-90.0, 41.0),
    ),
    "eqdc": (
        f"+proj=eqdc +lat_1=29.5 +lat_2=45.5 +lat_0=23 +lon_0=-96 +x_0=1000 {W}",
        (-90.0, 41.0),
    ),
    "laea": (f"+proj=laea +lat_0=52 +lon_0=10 +x_0=1000 +y_0=2000 {W}", (12.0, 50.0)),
    "aeqd": (f"+proj=aeqd +lat_0=40 +lon_0=20 +x_0=1000 {W}", (25.0, 45.0)),
    "stere": (f"+proj=stere +lat_0=40 +lon_0=10 +k=0.999 +x_0=1000 {W}", (12.0, 42.0)),
    "stere polar": (f"+proj=stere +lat_0=90 +lon_0=-45 +k=0.994 +x_0=1000 {W}", (-40.0, 75.0)),
    "stere polar lat_ts": (
        f"+proj=stere +lat_0=-90 +lat_ts=-71 +lon_0=0 +x_0=1000 {W}",
        (10.0, -75.0),
    ),
    "ups": (f"+proj=ups {W}", (30.0, 85.0)),
    "sterea": (
        f"+proj=sterea +lat_0=52.15 +lon_0=5.38 +k=0.9999 +x_0=155000 +y_0=463000 {W}",
        (6.0, 52.0),
    ),
    "cass": (f"+proj=cass +lat_0=10 +lon_0=-61 +x_0=1000 {W}", (-60.0, 11.0)),
    "poly": (f"+proj=poly +lat_0=10 +lon_0=-61 +x_0=1000 {W}", (-60.0, 11.0)),
    "eqc lat_0": (f"+proj=eqc +lat_ts=30 +lat_0=10 +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "sinu": (f"+proj=sinu +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "bonne": (f"+proj=bonne +lat_1=40 +lon_0=20 +x_0=1000 {W}", (25.0, 45.0)),
    "mill": (f"+proj=mill +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "vandg": (f"+proj=vandg +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "gnom": (f"+proj=gnom +lat_0=40 +lon_0=20 +x_0=1000 {W}", (25.0, 42.0)),
    "cea": (f"+proj=cea +lat_ts=30 +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "eqearth": (f"+proj=eqearth +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "omerc B": (
        f"+proj=omerc +lat_0=4 +lonc=115 +alpha=53.31 +k=0.99984 +x_0=1000 {W}",
        (116.0, 5.0),
    ),
    "mod_krovak": (f"+proj=mod_krovak {B}", (15.0, 50.0)),
    "labrd": (
        f"+proj=labrd +lat_0=-18.9 +lon_0=46.43 +azi=18.9 +k_0=0.9995 +x_0=400000 +y_0=800000 {W}",
        (47.0, -19.0),
    ),
    "col_urban": (
        f"+proj=col_urban +lat_0=4.68 +lon_0=-74.14 +x_0=92334.879 +y_0=109320.965 +h_0=2550 {W}",
        (-74.0, 4.7),
    ),
    "ortho": (f"+proj=ortho +lat_0=40 +lon_0=20 +x_0=1000 {W}", (25.0, 42.0)),
    "geos": (f"+proj=geos +h=35786023 +lon_0=-75 +sweep=x {W}", (-70.0, 10.0)),
    "robin": (f"+proj=robin +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "wintri": (f"+proj=wintri +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "wink1": (f"+proj=wink1 +lat_ts=30 +lon_0=20 {W}", (25.0, 40.0)),
    "wink2": (f"+proj=wink2 +lat_1=30 +lon_0=20 {W}", (25.0, 40.0)),
    "gall": (f"+proj=gall +lon_0=20 {W}", (25.0, 40.0)),
    "gstmerc": (
        f"+proj=gstmerc +lat_0=-21.11666667 +lon_0=55.53333333 +x_0=160000 +y_0=50000 {W}",
        (55.5, -21.0),
    ),
    "fouc_s": (f"+proj=fouc_s +n=0.5 +lon_0=20 {W}", (25.0, 40.0)),
    "mbtfps": (f"+proj=mbtfps +lon_0=20 {W}", (25.0, 40.0)),
    "putp4p": (f"+proj=putp4p +lon_0=20 {W}", (25.0, 40.0)),
    "murd2": (f"+proj=murd2 +lat_1=30 +lat_2=50 +lon_0=20 {W}", (25.0, 40.0)),
    "tissot": (f"+proj=tissot +lat_1=30 +lat_2=50 +lon_0=20 {W}", (25.0, 40.0)),
    "moll": (f"+proj=moll +lon_0=20 +x_0=1000 {W}", (25.0, 40.0)),
    "eck4": (f"+proj=eck4 +lon_0=20 {W}", (25.0, 40.0)),
    "natearth": (f"+proj=natearth +lon_0=20 {W}", (25.0, 40.0)),
    # Projections terrio computes with wbprojection.
    "eck6": (f"+proj=eck6 +lon_0=20 {W}", (25.0, 40.0)),
    "aitoff": (f"+proj=aitoff +lon_0=20 {W}", (25.0, 40.0)),
    "wag3": (f"+proj=wag3 +lon_0=20 {W}", (25.0, 40.0)),
    "kav7": (f"+proj=kav7 +lon_0=20 {W}", (25.0, 40.0)),
    # Units, datum shifts and prime meridians.
    "km": (
        "+proj=laea +lat_0=52 +lon_0=10 +x_0=4321000 +y_0=3210000 +ellps=GRS80 +units=km",
        (12.0, 50.0),
    ),
    "to_meter": ("+proj=tmerc +lon_0=10 +R=6371000 +to_meter=2.5", (12.0, 48.0)),
    "towgs84 7": (
        "+proj=tmerc +lon_0=10 +ellps=bessel +units=m"
        " +towgs84=598.1,73.7,418.2,0.202,0.045,-2.455,6.7",
        (12.0, 48.0),
    ),
    "pm number": ("+proj=tmerc +lon_0=10 +pm=3.5 +a=6378000 +rf=300 +units=m", (16.0, 48.0)),
    "longlat pm": ("+proj=longlat +ellps=bessel +pm=paris +towgs84=1,2,3", (8.0, 48.0)),
}


def _points(name):
    """Points around a case's point, in degrees."""
    lon, lat = CASES[name][1]
    return [(lon + dx, lat + dy) for dx in (-1.0, 0.0, 1.5) for dy in (-1.0, 0.0, 1.5)]


def _dist(a, b):
    """The largest distance between two lists of points."""
    return max(math.hypot(p[0] - q[0], p[1] - q[1]) for p, q in zip(a, b, strict=True))


@pytest.mark.parametrize("name", sorted(CASES))
def test_terrio_reads_its_wkt_as_the_proj_string(name):
    """terrio reading the WKT gives terrio's coordinates for the PROJ string."""
    p = CASES[name][0]
    wkt = trio.crs.CRS.from_string(p).to_wkt()
    lons, lats = zip(*_points(name), strict=True)
    a = list(zip(*terrio.transform_points(list(lons), list(lats), "EPSG:4326", p), strict=True))
    b = list(zip(*terrio.transform_points(list(lons), list(lats), "EPSG:4326", wkt), strict=True))
    assert _dist(a, b) < 1e-3, wkt


@pytest.mark.parametrize("name", sorted(CASES))
def test_proj_reads_terrio_wkt_as_the_proj_string(name):
    """PROJ reading the WKT gives PROJ's coordinates for the PROJ string."""
    pyproj = pytest.importorskip("pyproj")
    p = CASES[name][0]
    wkt = trio.crs.CRS.from_string(p).to_wkt()
    to_p = pyproj.Transformer.from_crs("EPSG:4326", pyproj.CRS(p), always_xy=True)
    to_wkt = pyproj.Transformer.from_crs("EPSG:4326", pyproj.CRS(wkt), always_xy=True)
    pts = _points(name)
    a, b = [to_p.transform(*q) for q in pts], [to_wkt.transform(*q) for q in pts]
    assert _dist(a, b) < 1e-3, wkt


@pytest.mark.parametrize("name", sorted(CASES))
def test_rasterio_reads_terrio_geotiff_as_the_proj_string(name, tmp_path):
    """GDAL reads a GeoTIFF terrio writes with the CRS's PROJ string as that PROJ string."""
    pytest.importorskip("rasterio")
    import rasterio.warp
    from rasterio.transform import from_origin

    if not trio.crs.CRS.from_string(CASES[name][0]).is_projected:
        pytest.skip("a geographic CRS")
    p = CASES[name][0]
    path = tmp_path / "crs.tif"
    profile = dict(
        driver="GTiff", width=2, height=2, count=1, dtype="uint8", transform=from_origin(0, 0, 1, 1)
    )
    with trio.open(path, "w", crs=trio.crs.CRS.from_string(p), **profile) as f:
        f.write(np.zeros((1, 2, 2), np.uint8))
    with rasterio.open(path) as f:
        read = f.crs
    lons, lats = map(list, zip(*_points(name), strict=True))
    given = rasterio.crs.CRS.from_string(p)
    a = list(zip(*rasterio.warp.transform("EPSG:4326", given, lons, lats), strict=True))
    b = list(zip(*rasterio.warp.transform("EPSG:4326", read, lons, lats), strict=True))
    assert _dist(a, b) < 1e-3, read.to_wkt()


def test_coordinate_operation_policy_and_warnings():
    """Ballpark and missing-grid policy reaches Python coordinate and warp APIs."""
    with pytest.warns(UserWarning, match="ballpark"):
        x, y = terrio.transform_points([110], [35], "EPSG:4610", "EPSG:4326")
    np.testing.assert_allclose([x[0], y[0]], [110, 35])
    with pytest.raises(terrio.CRSError, match="ALLOW_BALLPARK"):
        terrio.transform_points([110], [35], "EPSG:4610", "EPSG:4326", allow_ballpark=False)
    terrio.set_grid_search_paths([])
    terrio.set_network_enabled(False)
    try:
        with pytest.warns(UserWarning, match="missing grid"):
            terrio.transform_points([600000], [200000], "EPSG:21781", "EPSG:2056")
        # A refused transformation raises; the error carries the message, so it does not warn too.
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with pytest.raises(terrio.CRSError, match="ONLY_BEST"):
                terrio.transform_points(
                    [600000], [200000], "EPSG:21781", "EPSG:2056", only_best=True
                )
        messages = [str(w.message) for w in caught]
        assert not [m for m in messages if "missing grid" in m], messages
    finally:
        terrio.set_grid_search_paths(None)
        terrio.set_network_enabled(None)


def test_crs_to_projjson():
    crs = trio.CRS.from_epsg(32632)
    assert json.loads(crs.to_projjson())["conversion"]["name"] == "UTM zone 32N"
    assert crs.to_dict(projjson=True)["type"] == "ProjectedCRS"
    # Refused rather than written wrongly.
    with pytest.raises(trio.errors.CRSError, match="lon_0"):
        trio.CRS.from_user_input("+proj=longlat +lon_0=10 +datum=WGS84").to_projjson()


def test_crs_to_proj4_writes_proj_string():
    # PROJ 9.9.0's projinfo -o PROJ for the same CRSs.
    assert (
        terrio._terrio.crs_to_proj4("EPSG:32632")
        == "+proj=utm +zone=32 +datum=WGS84 +units=m +no_defs +type=crs"
    )
    assert (
        terrio._terrio.crs_to_proj4("EPSG:4807")
        == "+proj=longlat +ellps=clrk80ign +pm=paris +no_defs +type=crs"
    )
    local = (
        'LOCAL_CS["Engineering",LOCAL_DATUM["site",0],UNIT["metre",1],'
        'AXIS["X",EAST],AXIS["Y",NORTH]]'
    )
    assert terrio._terrio.crs_to_proj4(local) is None


def test_crs_to_proj4_gdal_writes_what_gdal_exports():
    # GDAL 3.13.3 (PROJ 9.9.0, network off): osr.SpatialReference's ExportToProj4().
    assert terrio._terrio.crs_to_proj4_gdal("EPSG:31467") == (
        "+proj=tmerc +lat_0=0 +lon_0=9 +k=1 +x_0=3500000 +y_0=0 +ellps=bessel "
        "+towgs84=598.1,73.7,418.2,0.202,0.045,-2.455,6.7 +units=m +no_defs"
    )
    # Several transformations to WGS 84: no +towgs84.
    assert terrio._terrio.crs_to_proj4_gdal("EPSG:27700") == (
        "+proj=tmerc +lat_0=49 +lon_0=-2 +k=0.9996012717 +x_0=400000 +y_0=-100000 "
        "+ellps=airy +units=m +no_defs"
    )
    assert (
        terrio._terrio.crs_to_proj4_gdal("EPSG:32633")
        == "+proj=utm +zone=33 +datum=WGS84 +units=m +no_defs"
    )
    # A compound CRS with its geoid model.
    assert terrio._terrio.crs_to_proj4_gdal("EPSG:5972") == (
        "+proj=utm +zone=32 +ellps=GRS80 +towgs84=0,0,0,0,0,0,0 +units=m "
        "+geoidgrids=no_kv_HREF2018B_NN2000_EUREF89.tif +geoid_crs=WGS84 +vunits=m +no_defs"
    )
    local = (
        'LOCAL_CS["Engineering",LOCAL_DATUM["site",0],UNIT["metre",1],'
        'AXIS["X",EAST],AXIS["Y",NORTH]]'
    )
    assert terrio._terrio.crs_to_proj4_gdal(local) is None


def test_crs_to_wkt1_strict_writes_wkt1_without_the_extension():
    # PROJ 9.9.0's WKT1_GDAL of EPSG:4326, with GDAL's axes (pyproj 3.8.0,
    # to_wkt("WKT1_GDAL", output_axis_rule=True)).
    assert terrio._terrio.crs_to_wkt1_strict("EPSG:4326") == (
        'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,'
        'AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,'
        'AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],'
        'AXIS["Latitude",NORTH],AXIS["Longitude",EAST],AUTHORITY["EPSG","4326"]]'
    )
    # A datum grid needs the PROJ4 extension; PROJ writes no WKT 1 of a geographic 3D CRS.
    grid = "+proj=longlat +ellps=clrk66 +nadgrids=conus +no_defs"
    assert terrio._terrio.crs_to_wkt1_strict(grid) is None
    assert terrio._terrio.crs_to_wkt1_strict("EPSG:4979") is None
    # The same through rio.CRS.
    assert trio.CRS.from_epsg(4326).to_wkt1_strict().endswith('AUTHORITY["EPSG","4326"]]')
    assert trio.CRS.from_user_input(grid).to_wkt1_strict() is None


def test_crs_to_projjson_exports_explicitly_read_file_text(tmp_path):
    """Export a definition that the caller deliberately reads from a file.

    Args:
        tmp_path: Temporary directory containing the trusted CRS file.
    """
    prj = tmp_path / "crs.prj"
    prj.write_text(trio.CRS.from_epsg(32632).to_wkt())
    crs = trio.CRS.from_user_input(prj.read_text())
    prj.unlink()
    assert json.loads(crs.to_projjson())["conversion"]["name"] == "UTM zone 32N"


def test_transform_points_promotes_2d_crss_to_3d():
    # RD New to WGS 84 3D: the height is kept unless the 2D CRS is promoted (GDAL's PromoteTo3D).
    args = ([85000.0], [447000.0], "EPSG:28992", "EPSG:4979", [0.0])
    assert terrio.transform_points(*args)[2][0] == 0.0
    assert abs(terrio.transform_points(*args, promote_to_3d=True)[2][0] - 43.6) < 0.1


def test_convert_and_warp_coordinate_operation_controls(tmp_path):
    """Conversion and raster warping use the same horizontal policy as coordinates."""
    point = tmp_path / "point.geojson"
    point.write_text(
        '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},'
        '"geometry":{"type":"Point","coordinates":[110,35]}}]}'
    )
    with pytest.raises(ValueError, match="unknown coordinate operation option"):
        terrio.convert(
            str(point),
            str(tmp_path / "typo.geojson"),
            ct_opt={"ALLOW_BALPARK": "NO"},
        )
    with pytest.raises(terrio.CRSError, match="ALLOW_BALLPARK"):
        terrio.convert(
            str(point),
            str(tmp_path / "out.geojson"),
            s_srs="EPSG:4610",
            t_srs="EPSG:4326",
            ct_opt={"ALLOW_BALLPARK": "NO"},
        )
    raster = terrio.Raster.from_array(
        np.arange(16, dtype="float32").reshape(4, 4),
        (110, 0.01, 0, 35, 0, -0.01),
        crs="EPSG:4610",
    )
    with pytest.raises(terrio.CRSError, match="ALLOW_BALLPARK"):
        terrio.warp(raster, t_srs="EPSG:4326", to={"ALLOW_BALLPARK": "NO"})
    for version in ["3.12", "3.13"]:
        out = terrio.warp(raster, ts=(2, 2), kernel_version=version)
        assert out.read(1).shape == (2, 2)


def test_vector_conversion_promotes_existing_heights_and_preserves_2d(tmp_path):
    source = tmp_path / "points.geojson"
    source.write_text(
        json.dumps(
            {
                "type": "FeatureCollection",
                "features": [
                    {
                        "type": "Feature",
                        "properties": {},
                        "geometry": {"type": "Point", "coordinates": point},
                    }
                    for point in [[85000, 447000, 0], [85000, 447000, 100], [85000, 447000]]
                ],
            }
        )
    )
    for promote in [False, True]:
        destination = tmp_path / f"converted-{promote}.geojson"
        terrio.convert(
            str(source),
            str(destination),
            s_srs="EPSG:28992",
            t_srs="EPSG:4979",
            ct_opt={"PROMOTE_TO_3D": "YES" if promote else "NO"},
        )
        coordinates = [
            feature["geometry"]["coordinates"]
            for feature in json.loads(destination.read_text())["features"]
        ]
        expected = [43.57639261614531, 143.576799856499] if promote else [0, 100]
        for point, height in zip(coordinates[:2], expected, strict=True):
            assert abs(point[2] - height) < 0.001
        assert len(coordinates[2]) == 2


def test_unterminated_proj_value_is_an_error():
    with pytest.raises(terrio.CRSError, match="unterminated quoted PROJ value"):
        terrio.transform_points(
            [10.0],
            [40.0],
            "EPSG:4326",
            '+proj=tmerc +datum=WGS84 +title="abc +k=0.9996',
        )
