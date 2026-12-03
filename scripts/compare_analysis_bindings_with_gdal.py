#!/usr/bin/env python3
"""Compare analysis binding outputs with GDAL 3.13.3 on real DEM, imagery and vector data."""

import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import subprocess
import tempfile

import numpy as np
from osgeo import gdal, ogr, osr
from shapely import from_geojson, from_wkb, union_all

from compare_topology_with_gdal import prepare

gdal.UseExceptions()


def shapes(layer):
    return [
        (from_wkb(bytes(f.GetGeometryRef().ExportToWkb())), f.items()) for f in layer
    ]


def geometry_union(records):
    return union_all([g for g, _ in records])


def open_ring(points):
    """A ring's vertices without the closing vertex."""
    points = [tuple(p) for p in points]
    return points[:-1] if len(points) > 1 and points[0] == points[-1] else points


def ogr_parts(geometry):
    """A multipolygon's rings as vertex lists, by part."""
    return [
        [
            open_ring(ring.GetPoints())
            for ring in (part.GetGeometryRef(j) for j in range(part.GetGeometryCount()))
        ]
        for part in (geometry.GetGeometryRef(i) for i in range(geometry.GetGeometryCount()))
    ]


def ring_area(points):
    xy = np.asarray(points, dtype=float)[:, :2]
    if len(xy) < 3:
        return 0.0
    # Shoelace area is translation-invariant; centring on the first vertex avoids cancellation far
    # from the origin.
    xy = xy - xy[0]
    x, y = xy[:, 0], xy[:, 1]
    return abs(float(np.dot(x, np.roll(y, -1)) - np.dot(y, np.roll(x, -1)))) / 2


def parts_area(parts):
    return sum(ring_area(rings[0]) - sum(ring_area(r) for r in rings[1:]) for rings in parts)


def compare_contour_polygons(case, features):
    """Bands in order with GDAL's ID/ELEV_MIN/ELEV_MAX, parts, rings and vertex order."""
    expected = case["expected"]
    if len(features) != len(expected):
        raise AssertionError(f"contour band count {len(features)} differs from GDAL's {len(expected)}")
    maximum, area_error = 0.0, 0.0
    for feature, (fields, parts) in zip(features, expected):
        if feature["properties"] != fields:
            raise AssertionError(f"contour band attributes {feature['properties']} differ from {fields}")
        if feature["geometry"]["type"] != "MultiPolygon":
            raise AssertionError("contour band is not a multipolygon")
        actual = [[open_ring(r) for r in rings] for rings in feature["geometry"]["coordinates"]]
        if [[len(r) for r in rings] for rings in actual] != [[len(r) for r in rings] for rings in parts]:
            raise AssertionError(f"contour band {fields['ID']} parts, rings or vertex counts differ")
        for rings, reference in zip(actual, parts):
            for ring, ring_reference in zip(rings, reference):
                a, b = np.asarray(ring, dtype=float), np.asarray(ring_reference, dtype=float)
                if case["options"].get("with_z") and not np.all(a[:, 2] == fields["ELEV_MAX"]):
                    raise AssertionError("contour band Z does not equal its upper level")
                maximum = max(maximum, float(np.hypot(*(a[:, :2] - b[:, :2]).T).max(initial=0.0)))
        x, y = parts_area(actual), parts_area(parts)
        area_error = max(area_error, abs(x - y) / max(y, 1e-300))
    if maximum > case["tolerance"] or area_error > 1e-10:
        raise AssertionError(
            f"contour band vertices differ by {maximum} (limit {case['tolerance']}) or areas by {area_error} (limit 1e-10)"
        )
    return (
        "identical" if maximum == 0 else "tolerance",
        f"{len(features)} bands; matching IDs, lower/upper levels, parts, rings, vertex order and Z; max vertex distance {maximum}, limit {case['tolerance']} CRS units; max relative area difference {area_error}, limit 1e-10",
    )


def compare(case, result):
    actual = [
        (from_geojson(json.dumps(f["geometry"])), f["properties"])
        for f in result["geojson"]["features"]
    ]
    expected = case["expected"]
    crs = osr.SpatialReference()
    if not result.get("crs"):
        raise AssertionError("output CRS is missing")
    crs.SetFromUserInput(result["crs"])
    if not crs.IsSame(case["crs"], ["IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES"]):
        raise AssertionError("output CRS differs")
    if case["operation"] == "contour" and case["options"].get("polygons"):
        return compare_contour_polygons(case, result["geojson"]["features"])
    if case["operation"] == "contour":
        # Lines come in GDAL's order, each with GDAL's ID, elevation, direction and vertex order.
        elevation_field = case["options"].get("field_name", "ELEV")
        if len(actual) != len(expected):
            raise AssertionError(f"contour line count {len(actual)} differs from GDAL's {len(expected)}")
        maximum = 0.0
        for (geometry, fields), (reference, reference_fields) in zip(actual, expected):
            if fields != reference_fields:
                raise AssertionError(f"contour line attributes {fields} differ from GDAL's {reference_fields}")
            a, b = np.asarray(geometry.coords, dtype=float), np.asarray(reference.coords, dtype=float)
            if case["options"].get("with_z") and not (geometry.has_z and np.all(a[:, 2] == fields[elevation_field])):
                raise AssertionError("contour Z does not equal its elevation")
            if len(a) != len(b):
                raise AssertionError(f"contour line {fields.get('ID')} has {len(a)} vertices, GDAL's {len(b)}")
            maximum = max(maximum, float(np.hypot(*(a[:, :2] - b[:, :2]).T).max(initial=0.0)))
        if maximum > case["tolerance"]:
            raise AssertionError(f"contour vertices differ by {maximum} (limit {case['tolerance']})")
        return (
            "identical" if maximum == 0 else "tolerance",
            f"{len(actual)} lines in GDAL's order; matching IDs, elevations, Z, direction and vertex order; max vertex distance {maximum}, limit {case['tolerance']} CRS units",
        )
    if case["operation"] == "check_geometry":
        if len(actual) != len(expected):
            raise AssertionError("diagnostic feature count differs")
        for (a, attrs), (b, fields) in zip(actual, expected, strict=True):
            if attrs["is_valid"] != bool(b.is_valid) or not attrs["valid_reason"]:
                raise AssertionError("validity verdict or reason missing")
            if (
                not a.equals_exact(b, 0)
                or {
                    k: v
                    for k, v in attrs.items()
                    if k not in {"is_valid", "valid_reason"}
                }
                != fields
            ):
                raise AssertionError("geometry diagnostics changed source data")
        return (
            "tolerance",
            "exact GDAL validity verdicts, retained source geometry/attributes and nonempty reasons; reason wording is not compared",
        )
    keys = case.get("keys", [])

    def grouped(records):
        groups = defaultdict(list)
        for geometry, fields in records:
            groups[tuple(fields[k] for k in keys)].append((geometry, fields))
        return groups

    a, b = grouped(actual), grouped(expected)
    if a.keys() != b.keys():
        raise AssertionError("attribute groups differ")
    exact, maximum = True, 0.0
    for key in a:
        x, y = geometry_union(a[key]), geometry_union(b[key])
        if (
            not x.is_valid
            or x.geom_type not in {"Polygon", "MultiPolygon"}
            or y.area <= 0
        ):
            raise AssertionError("non-polygonal, invalid or unexpectedly empty output")
        if case["operation"] != "dissolve":
            if len(a[key]) != len(b[key]) or [fields for _, fields in a[key]] != [
                fields for _, fields in b[key]
            ]:
                raise AssertionError("feature attributes/counts differ")
        elif [fields for _, fields in a[key]] != [fields for _, fields in b[key]]:
            raise AssertionError("dissolve fields/counts differ")
        error = x.symmetric_difference(y).area / y.area
        if not math.isfinite(error) or error > case["tolerance"]:
            raise AssertionError(
                f"relative symmetric-difference area {error} exceeds {case['tolerance']}"
            )
        exact &= bool(x.equals(y))
        maximum = max(maximum, error)
    return (
        "identical" if exact else "tolerance",
        f"{len(actual)} polygon features, matching groups/attributes/CRS, valid geometry; max relative symmetric-difference area {maximum}, limit {case['tolerance']}",
    )


def fixtures(data, root):
    paths, rows = prepare(data, root)
    cases = []

    def add(name, operation, source, options, expected, crs, tolerance, keys=None):
        cases.append(
            dict(
                name=name,
                operation=operation,
                source=str(source),
                options=options,
                expected=expected,
                crs=crs,
                tolerance=tolerance,
                keys=keys or [],
            )
        )

    for label, distance in [("counties", 100), ("roads", 50)]:
        ds = ogr.Open(str(paths[label]))
        crs = ds.GetLayer(0).GetSpatialRef().Clone()
        expected = [
            (from_wkb(bytes(g.Buffer(distance, 30).ExportToWkb())), attrs)
            for g, attrs in rows[label]
        ]
        add(
            "buffer-" + label,
            "buffer",
            paths[label],
            dict(distance=distance),
            expected,
            crs,
            5e-4,
            ["source_id"],
        )
    ds = ogr.Open(str(paths["counties"]))
    crs = ds.GetLayer(0).GetSpatialRef().Clone()
    groups = defaultdict(list)
    for geometry, attrs in rows["counties"]:
        groups[attrs["group_key"]].append(from_wkb(bytes(geometry.ExportToWkb())))
    expected = [
        (union_all(gs), dict(group_key=key, feature_count=len(gs)))
        for key, gs in groups.items()
    ]
    add(
        "dissolve-groups",
        "dissolve",
        paths["counties"],
        dict(fields=["group_key"]),
        expected,
        crs,
        1e-7,
        ["group_key"],
    )
    invalid = [
        (from_wkb(bytes(g.ExportToWkb())), attrs) for g, attrs in rows["invalid"]
    ]
    add("check-real-invalid", "check_geometry", paths["invalid"], {}, invalid, crs, 0)
    fixed = [
        (from_wkb(bytes(g.MakeValid().ExportToWkb())), attrs)
        for g, attrs in rows["invalid"]
    ]
    add(
        "repair-real-invalid",
        "make_valid",
        paths["invalid"],
        {},
        fixed,
        crs,
        1e-7,
        ["source_id"],
    )
    source = root / "dem.tif"
    ds = gdal.Translate(
        str(source), str(data / "usgs_dem.tif"), srcWin=[600, 500, 96, 96]
    )
    gt = ds.GetGeoTransform()
    tolerance = max(1e-9, abs(gt[1]) * 1e-8 + max(abs(gt[0]), abs(gt[3])) * 2e-15)
    ds.Close()
    # The whole DEM is read by window in several strips of rows.
    whole = root / "dem-whole.tif"
    gdal.Translate(str(whole), str(data / "usgs_dem.tif"), creationOptions=["TILED=YES"]).Close()
    for name, path, options, gdal_options in [
        ("contour-real-dem", source, dict(interval=25, with_z=True), ["LEVEL_INTERVAL=25"]),
        ("contour-whole-dem", whole, dict(interval=100), ["LEVEL_INTERVAL=100"]),
    ]:
        ds = gdal.Open(str(path))
        expected_ds = ogr.GetDriverByName("MEM").CreateDataSource("")
        z = options.get("with_z", False)
        layer = expected_ds.CreateLayer("contour", ds.GetSpatialRef(), ogr.wkbLineString25D if z else ogr.wkbLineString)
        layer.CreateField(ogr.FieldDefn("ID", ogr.OFTInteger))
        layer.CreateField(ogr.FieldDefn("ELEV", ogr.OFTReal))
        gdal.ContourGenerateEx(
            ds.GetRasterBand(1),
            layer,
            options=gdal_options + ["ID_FIELD=0", "ELEV_FIELD=1", "NODATA=" + str(ds.GetRasterBand(1).GetNoDataValue())],
        )
        add(name, "contour", path, options, shapes(layer), ds.GetSpatialRef().Clone(), tolerance)
        ds.Close()
    # gdal_contour -p -amin ELEV_MIN -amax ELEV_MAX, with interval levels and with fixed
    # levels bounding the bands on both sides.
    ds = gdal.Open(str(source))
    low, high = ds.GetRasterBand(1).ComputeRasterMinMax(False)
    middle = round((low + high) / 2)
    ds.Close()
    for name, path, options, gdal_options in [
        ("contour-polygons-real-dem", source, dict(interval=25, polygons=True, with_z=True), ["LEVEL_INTERVAL=25"]),
        (
            "contour-polygons-fixed-real-dem",
            source,
            dict(levels=["min", middle, "max"], polygons=True),
            [f"FIXED_LEVELS=MIN,{middle},MAX"],
        ),
        ("contour-polygons-whole-dem", whole, dict(interval=250, polygons=True), ["LEVEL_INTERVAL=250"]),
    ]:
        ds = gdal.Open(str(path))
        expected_ds = ogr.GetDriverByName("MEM").CreateDataSource("")
        z = options.get("with_z", False)
        layer = expected_ds.CreateLayer(
            "contour", ds.GetSpatialRef(), ogr.wkbMultiPolygon25D if z else ogr.wkbMultiPolygon
        )
        for field, kind in [("ID", ogr.OFTInteger), ("ELEV_MIN", ogr.OFTReal), ("ELEV_MAX", ogr.OFTReal)]:
            layer.CreateField(ogr.FieldDefn(field, kind))
        gdal.ContourGenerateEx(
            ds.GetRasterBand(1),
            layer,
            options=gdal_options
            + [
                "POLYGONIZE=YES",
                "ID_FIELD=0",
                "ELEV_FIELD_MIN=1",
                "ELEV_FIELD_MAX=2",
                "NODATA=" + str(ds.GetRasterBand(1).GetNoDataValue()),
            ],
        )
        expected = [(f.items(), ogr_parts(f.GetGeometryRef())) for f in layer]
        add(name, "contour", path, options, expected, ds.GetSpatialRef().Clone(), tolerance)
        ds.Close()
    image = root / "landsat.tif"
    ds = gdal.Translate(
        str(image),
        str(data / "landsat.tif"),
        srcWin=[600, 500, 96, 96],
        bandList=[1, 2, 3],
    )
    for index in range(1, 4):
        band = ds.GetRasterBand(index)
        band.SetNoDataValue(0)
        values = band.ReadAsArray()
        values[:, 48:50] = 0
        values[8:12, 8 * index : 8 * index + 4] = 0
        band.WriteArray(values)
    band = None
    ds.Close()
    for intersection in [False, True]:
        ds = gdal.Footprint(
            "",
            str(image),
            format="MEM",
            simplify=0,
            maxPoints="unlimited",
            combineBands="intersection" if intersection else "union",
        )
        expected = [(g, {"source": "real-imagery"}) for g, _ in shapes(ds.GetLayer(0))]
        add(
            "footprint-" + str(intersection),
            "footprint",
            image,
            dict(intersection=intersection, attributes={"source": "real-imagery"}),
            expected,
            ds.GetLayer(0).GetSpatialRef().Clone(),
            1e-12,
        )
    return cases


def main():
    import terrio

    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("data", type=Path)
    p.add_argument("--js", type=Path)
    p.add_argument("--json", action="store_true")
    args = p.parse_args()
    results = []
    with tempfile.TemporaryDirectory(prefix="terrio-analysis-bindings-") as directory:
        root = Path(directory)
        cases = fixtures(args.data.resolve(), root)
        outputs = {}
        for case in cases:
            output = getattr(terrio, case["operation"])(
                case["source"], **case["options"]
            )
            outputs["python/" + case["name"]] = dict(
                geojson=output.to_geojson(), crs=output.crs or output.crs_wkt
            )
        if args.js:
            requests = root / "requests.json"
            requests.write_text(
                json.dumps(
                    [
                        {k: case[k] for k in ["name", "operation", "source", "options"]}
                        for case in cases
                    ]
                )
            )
            process = subprocess.run(
                [
                    "node",
                    str(Path(__file__).with_name("run_analysis_bindings.mjs")),
                    str(args.js.resolve()),
                    str(requests),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            outputs.update(
                {"js/" + item["name"]: item for item in json.loads(process.stdout)}
            )
        for backend in ["python"] + (["js"] if args.js else []):
            for case in cases:
                name = backend + "/" + case["name"]
                try:
                    status, detail = compare(case, outputs[name])
                    results.append(dict(name=name, status=status, detail=detail))
                except (AssertionError, RuntimeError) as error:
                    results.append(dict(name=name, status="differs", detail=str(error)))
    print(json.dumps(results, indent=None if args.json else 2))
    return int(any(x["status"] == "differs" for x in results))


if __name__ == "__main__":
    raise SystemExit(main())
