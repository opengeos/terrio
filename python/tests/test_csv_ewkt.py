"""CSV GEOMETRY=AS_EWKT writes PostGIS EWKT with the layer's EPSG code as SRID.

AS_EWKT is a terrio extension: GDAL 3.13's CSV driver has no EWKT output.
"""

import subprocess
import sys

import terrio

# A transverse Mercator CRS without an EPSG code.
CUSTOM_TM = (
    'PROJCS["custom TM",GEOGCS["WGS 84",DATUM["WGS_1984",'
    'SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],'
    'UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],'
    'PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",-93.5],'
    'PARAMETER["scale_factor",1],PARAMETER["false_easting",0],'
    'PARAMETER["false_northing",0],UNIT["metre",1]]'
)
POLYGON = [[[500000, 300000], [500100, 300000], [500100, 300100], [500000, 300000]]]


def parcels(crs):
    """Build a layer with a polygon and a null geometry.

    Args:
        crs: The layer CRS.

    Returns:
        terrio.Layer: Two parcels in the given CRS.
    """
    return terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"id": 1},
                    "geometry": {"type": "Polygon", "coordinates": POLYGON},
                },
                {"type": "Feature", "properties": {"id": 2}, "geometry": None},
            ],
        },
        name="parcels",
        crs=crs,
    )


def convert(source, target):
    """Convert with the CLI and GEOMETRY=AS_EWKT.

    Args:
        source: Input dataset path.
        target: Output CSV path.

    Returns:
        subprocess.CompletedProcess: The finished CLI run.
    """
    return subprocess.run(
        [
            sys.executable,
            "-m",
            "terrio",
            "convert",
            str(source),
            str(target),
            "--lco",
            "GEOMETRY=AS_EWKT",
        ],
        capture_output=True,
        text=True,
        timeout=60,
    )


def test_cli_writes_ewkt_that_reads_back_with_its_crs(tmp_path):
    """Write SRID-prefixed WKT without the CRS-loss warning, and read the CRS back.

    Args:
        tmp_path: Temporary dataset directory.
    """
    source, target = tmp_path / "parcels.gpkg", tmp_path / "parcels.csv"
    parcels("EPSG:2180").write(str(source))
    result = convert(source, target)
    assert result.returncode == 0, result.stderr
    assert "does not store" not in result.stderr
    lines = target.read_text().splitlines()
    assert lines[0] == "WKT,id"
    assert lines[1].startswith('"SRID=2180;POLYGON ((500000 300000,')
    assert lines[2] == ",2"
    back = terrio.open_vector(str(target))[0]
    assert back.crs == "EPSG:2180"
    features = back.to_geojson()["features"]
    assert features[0]["geometry"]["coordinates"] == POLYGON
    assert features[1]["geometry"] is None


def test_cli_refuses_ewkt_without_an_epsg_code(tmp_path):
    """Fail clearly, leaving no output, when the layer CRS has no EPSG code.

    Args:
        tmp_path: Temporary dataset directory.
    """
    source, target = tmp_path / "parcels.gpkg", tmp_path / "parcels.csv"
    parcels(CUSTOM_TM).write(str(source))
    result = convert(source, target)
    assert result.returncode != 0
    assert "GEOMETRY=AS_EWKT needs a layer CRS with an EPSG code" in result.stderr
    assert not target.exists()
