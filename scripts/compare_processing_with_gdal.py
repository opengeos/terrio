"""Compare the processing commands with GDAL/OGR on real-world data.

Run in an environment with GDAL's Python bindings and NumPy::

    conda run -n geo python scripts/compare_processing_with_gdal.py ../terrio-data

Centroids are compared with OGR/GEOS, singleparts and vertices with OGR's geometry traversal,
footprints with GDAL's full-resolution footprint (without simplification), and multi-raster
sampling with GDAL's coordinate transformations, inverse affine transforms and mask bands.
Every mismatch raises an error. Outputs are temporary; the input datasets are never modified.
"""

from __future__ import annotations

import argparse
import json
import math
import subprocess
import tempfile
from pathlib import Path

from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
osr.UseExceptions()


def run(terrio: Path, command: str, source: Path, output: Path, *args: str) -> None:
    result = subprocess.run(
        [str(terrio), command, str(source), str(output), *args],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode:
        raise RuntimeError(f"{command}: {result.stderr}")


def features(path: Path) -> list:
    ds = ogr.Open(str(path))
    # Feature clones own their geometries after the dataset is closed.
    return [f.Clone() for f in ds.GetLayer(0)]


def parts(g):
    if g is None:
        yield None
    elif ogr.GT_Flatten(g.GetGeometryType()) in (
        ogr.wkbPoint,
        ogr.wkbLineString,
        ogr.wkbPolygon,
    ):
        yield g
    else:
        for i in range(g.GetGeometryCount()):
            yield from parts(g.GetGeometryRef(i))


def attributes(feature) -> dict:
    # OGR exposes list fields as lists and some JSON fields as text; GeoPackage represents
    # both as JSON text. Compare their decoded values, independent of whitespace.
    def value(v):
        if isinstance(v, str) and v.startswith(("[", "{")):
            try:
                return json.loads(v)
            except ValueError:
                pass
        return v

    return {k: value(v) for k, v in feature.items().items()}


def vertices(g):
    for part, component in enumerate(parts(g)):
        if component is None:
            continue
        if ogr.GT_Flatten(component.GetGeometryType()) == ogr.wkbPolygon:
            rings = [
                (i, component.GetGeometryRef(i))
                for i in range(component.GetGeometryCount())
            ]
        else:
            rings = [(None, component)]
        for ring, line in rings:
            for vertex in range(line.GetPointCount()):
                yield part, ring, vertex, line.GetPoint(vertex)


def compare_geometry(terrio: Path, source: Path, work: Path) -> None:
    original = features(source)
    for command in ("centroid", "singlepart", "vertices"):
        out = work / f"{source.stem}-{command}.gpkg"
        run(terrio, command, source, out)
        result = features(out)
        if command == "centroid":
            assert len(result) == len(original)
            error = 0.0
            for a, b in zip(original, result):
                expected = a.GetGeometryRef().Centroid()
                got = b.GetGeometryRef()
                error = max(
                    error,
                    math.hypot(
                        expected.GetX() - got.GetX(), expected.GetY() - got.GetY()
                    ),
                )
                assert attributes(a) == attributes(b), (source.name, a.GetFID())
            assert error < 1e-8, error
            detail = f"max coordinate error {error:.3g}"
        elif command == "singlepart":
            expected = [
                (attributes(a), g) for a in original for g in parts(a.GetGeometryRef())
            ]
            assert len(result) == len(expected)
            ids = [f.GetFID() for f in result]
            assert len(set(ids)) == len(ids)
            for b, (attrs, g) in zip(result, expected):
                assert attributes(b) == attrs
                assert b.GetGeometryRef().Equals(g)
            detail = "geometries and attributes identical"
        else:
            expected = [
                (attrs, a.GetFID(), v)
                for a in original
                for attrs in [attributes(a)]
                for v in vertices(a.GetGeometryRef())
            ]
            assert len(result) == len(expected)
            for b, (attrs, fid, (part, ring, vertex, point)) in zip(result, expected):
                got = b.GetGeometryRef()
                assert (got.GetX(), got.GetY()) == point[:2]
                assert b["source_fid"] == str(fid)
                assert (b["part_index"], b["ring_index"], b["vertex_index"]) == (
                    part,
                    ring,
                    vertex,
                )
                actual = attributes(b)
                assert {k: actual[k] for k in attrs} == attrs
            detail = "coordinates, attributes and provenance identical"
        print(f"PASS {source.name} {command}: {len(result)} features; {detail}")


def compare_footprint(terrio: Path, source: Path, work: Path) -> None:
    # Retain real pixel values/georeferencing, adding a dividing nodata stripe and a hole
    # so that split mode must preserve multiple features as well as interior rings.
    original = source
    source = work / f"{original.stem}-gaps.tif"
    raster = gdal.Translate(str(source), str(original), format="GTiff")
    width, height = raster.RasterXSize, raster.RasterYSize
    for index in range(1, raster.RasterCount + 1):
        band = raster.GetRasterBand(index)
        values = band.ReadAsArray()
        nodata = band.GetNoDataValue()
        if nodata is None:
            nodata = 0
            band.SetNoDataValue(nodata)
        values[:, width // 2 : width // 2 + 2] = nodata
        values[height // 4 : height // 4 + 4, width // 4 : width // 4 + 4] = nodata
        band.WriteArray(values)
    band = None
    raster = None
    for intersection, singlepart in (
        (False, False),
        (True, False),
        (False, True),
        (True, True),
    ):
        out = work / f"{source.stem}-footprint-{intersection}-{singlepart}.shp"
        run(
            terrio,
            "footprint",
            source,
            out,
            *(["--intersection"] if intersection else []),
            *(["--singlepart"] if singlepart else []),
            "--attribute",
            "label=survey=2026",
        )
        got = features(out)
        ds = gdal.Footprint(
            "",
            str(source),
            format="MEM",
            simplify=0,
            maxPoints="unlimited",
            combineBands="intersection" if intersection else "union",
            splitPolys=singlepart,
        )
        expected = list(ds.GetLayer(0))
        assert len(got) == len(expected)
        assert len(got) >= 2 if singlepart else len(got) == 1
        actual_srs = ogr.Open(str(out))
        assert (
            actual_srs.GetLayer(0)
            .GetSpatialRef()
            .IsSame(ds.GetLayer(0).GetSpatialRef())
        )
        remaining = list(expected)
        max_difference = 0.0
        for feature in got:
            assert feature["location"] == str(source)
            assert feature["label"] == "survey=2026"
            actual = feature.GetGeometryRef()
            assert actual.IsValid()
            # Match spatially rather than relying on polygon traversal order.
            reference = min(
                remaining,
                key=lambda f: actual.SymDifference(f.GetGeometryRef()).GetArea(),
            )
            remaining.remove(reference)
            geometry = reference.GetGeometryRef()
            difference = actual.SymDifference(geometry).GetArea()
            tolerance = max(1e-6, geometry.GetArea() * 1e-12)
            assert difference <= tolerance, (source.name, difference, tolerance)
            assert feature["location"] == reference["location"]
            max_difference = max(max_difference, difference)
        print(
            f"PASS {source.name} footprint intersection={intersection} singlepart={singlepart}: "
            f"{len(got)} features; attributes/CRS identical; difference area {max_difference:.3g}"
        )


def compare_footprint_per_band_nodata(terrio: Path, source: Path, work: Path) -> None:
    """Compare a two-band VRT stack whose bands declare distinct nodata values."""
    src_ds = gdal.Open(str(source))
    second_band = 2 if src_ds.RasterCount >= 2 else 1
    src_ds = None

    b1_path = work / f"{source.stem}-nd-b1.tif"
    b2_path = work / f"{source.stem}-nd-b2.tif"
    ds1 = gdal.Translate(
        str(b1_path),
        str(source),
        format="GTiff",
        bandList=[1],
        outputType=gdal.GDT_Float32,
    )
    ds2 = gdal.Translate(
        str(b2_path),
        str(source),
        format="GTiff",
        bandList=[second_band],
        outputType=gdal.GDT_Float32,
    )
    width, height = ds1.RasterXSize, ds1.RasterYSize

    band1 = ds1.GetRasterBand(1)
    v1 = band1.ReadAsArray()
    band1.SetNoDataValue(-9999.0)
    v1[:, width // 2 : width // 2 + 2] = -9999.0
    # -1.0 is band 2's nodata, but valid in band 1.
    v1[height // 4 : height // 4 + 4, width // 4 : width // 4 + 4] = -1.0
    band1.WriteArray(v1)
    band1 = None
    ds1 = None

    band2 = ds2.GetRasterBand(1)
    v2 = band2.ReadAsArray()
    band2.SetNoDataValue(-1.0)
    v2[height // 2 : height // 2 + 4, width // 3 : width // 3 + 4] = -1.0
    # -9999.0 is band 1's nodata, but valid in band 2.
    v2[height // 3 : height // 3 + 4, (2 * width) // 3 : (2 * width) // 3 + 4] = -9999.0
    band2.WriteArray(v2)
    band2 = None
    ds2 = None

    stack = work / f"{source.stem}-per-band-nodata.vrt"
    vrt_ds = gdal.BuildVRT(str(stack), [str(b1_path), str(b2_path)], separate=True)
    assert vrt_ds.GetRasterBand(1).GetNoDataValue() == -9999.0
    assert vrt_ds.GetRasterBand(2).GetNoDataValue() == -1.0
    vrt_ds = None

    for label, intersection, band in (
        ("union", False, None),
        ("intersection", True, None),
        ("band2", False, 2),
    ):
        out = work / f"{stack.stem}-{label}.shp"
        cli_args = ["--attribute", "label=survey=2026"]
        if intersection:
            cli_args.append("--intersection")
        if band is not None:
            cli_args.extend(["--band", str(band)])
        run(terrio, "footprint", stack, out, *cli_args)
        got = features(out)
        gdal_kwargs = {
            "format": "MEM",
            "simplify": 0,
            "maxPoints": "unlimited",
            "combineBands": "intersection" if intersection else "union",
        }
        if band is not None:
            gdal_kwargs["bands"] = [band]
        ds = gdal.Footprint("", str(stack), **gdal_kwargs)
        expected = list(ds.GetLayer(0))
        assert len(got) == len(expected) == 1
        actual_srs = ogr.Open(str(out))
        assert (
            actual_srs.GetLayer(0)
            .GetSpatialRef()
            .IsSame(ds.GetLayer(0).GetSpatialRef())
        )
        feature = got[0]
        reference = expected[0]
        assert feature["location"] == str(stack) == reference["location"]
        assert feature["label"] == "survey=2026"
        actual = feature.GetGeometryRef()
        geometry = reference.GetGeometryRef()
        assert actual.IsValid()
        difference = actual.SymDifference(geometry).GetArea()
        tolerance = max(1e-6, geometry.GetArea() * 1e-12)
        assert difference <= tolerance, (stack.name, label, difference, tolerance)
        print(
            f"PASS {stack.name} footprint {label}: "
            f"{len(got)} features; attributes/CRS identical; difference area {difference:.3g}"
        )


def traditional(srs):
    srs = srs.Clone()
    srs.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    return srs


def compare_sample(terrio: Path, sources: list[Path], work: Path) -> None:
    rasters = [gdal.Open(str(p)) for p in sources]
    wgs84 = osr.SpatialReference()
    wgs84.ImportFromEPSG(4326)
    wgs84 = traditional(wgs84)
    points = []
    for raster in rasters:
        ct = osr.CoordinateTransformation(traditional(raster.GetSpatialRef()), wgs84)
        for row in range(0, raster.RasterYSize, max(1, raster.RasterYSize // 12)):
            for col in range(0, raster.RasterXSize, max(1, raster.RasterXSize // 12)):
                x, y = gdal.ApplyGeoTransform(
                    raster.GetGeoTransform(), col + 0.5, row + 0.5
                )
                lon, lat, _ = ct.TransformPoint(x, y)
                points.append([lon, lat])
    points.append([0.0, 0.0])
    source = work / "sites.geojson"
    source.write_text(
        json.dumps(
            {
                "type": "FeatureCollection",
                "features": [
                    {
                        "type": "Feature",
                        "properties": {"site": i},
                        "geometry": {"type": "Point", "coordinates": p},
                    }
                    for i, p in enumerate(points)
                ],
            }
        )
    )
    output = work / "samples.gpkg"
    args = [
        arg
        for i, p in enumerate(sources)
        for arg in ("--raster", str(p), "--prefix", f"r{i}")
    ]
    run(terrio, "sample", source, output, *args)
    result = features(output)
    assert len(result) == len(points)
    valid_count = 0
    for i, raster in enumerate(rasters):
        ct = osr.CoordinateTransformation(wgs84, traditional(raster.GetSpatialRef()))
        inverse = gdal.InvGeoTransform(raster.GetGeoTransform())
        band = raster.GetRasterBand(1)
        for j, (lon, lat) in enumerate(points):
            x, y, _ = ct.TransformPoint(lon, lat)
            col, row = gdal.ApplyGeoTransform(inverse, x, y)
            col, row = math.floor(col), math.floor(row)
            expected = None
            if 0 <= col < raster.RasterXSize and 0 <= row < raster.RasterYSize:
                v = float(band.ReadAsArray(col, row, 1, 1)[0, 0])
                if (
                    math.isfinite(v)
                    and band.GetMaskBand().ReadAsArray(col, row, 1, 1)[0, 0]
                ):
                    expected = v
            got = result[j][f"r{i}_b1"]
            assert got == expected, (i, j, got, expected)
            assert result[j]["site"] == j
            g = result[j].GetGeometryRef()
            assert (g.GetX(), g.GetY()) == (lon, lat)
            valid_count += expected is not None
    assert valid_count > 0
    print(
        f"PASS multi-raster sampling: {len(points)} points, {len(rasters)} rasters, {valid_count} valid samples; values/nulls identical"
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", type=Path)
    parser.add_argument("--terrio", type=Path, default=Path("target/debug/terrio"))
    parser.add_argument("--only-footprint", action="store_true")
    args = parser.parse_args()
    terrio, data = args.terrio.resolve(), args.data.resolve()
    print(f"GDAL {gdal.VersionInfo('--version')}")
    with tempfile.TemporaryDirectory(prefix="terrio-processing-") as tmp:
        work = Path(tmp)
        if args.only_footprint:
            for name in ("dem.tif", "landsat.tif"):
                compare_footprint(terrio, data / name, work)
            compare_footprint_per_band_nodata(terrio, data / "landsat.tif", work)
            return
        for name in ("countries.geojson", "cables.geojson", "TN_Counties.geojson"):
            compare_geometry(terrio, data / name, work)
        for name in ("dem.tif", "landsat.tif"):
            compare_footprint(terrio, data / name, work)
        compare_footprint_per_band_nodata(terrio, data / "landsat.tif", work)
        compare_sample(
            terrio,
            [data / name for name in ("dem.tif", "landsat.tif", "nlcd_knoxville.tif")],
            work,
        )


if __name__ == "__main__":
    main()
