# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Compare terrio's RFC 49 curved geometry support against GDAL 3.13.3.

Usage: python scripts/compare_curves_with_gdal.py --terrio target/release/terrio [--work-dir DIR] [--json FILE]

Compares:
- GML 3.2 / XPlanGML curved geometries (Arc, ArcString, Circle, CircleByCenterPoint,
  ArcByCenterPoint, CompositeCurve, Polygon/Ring with curveMember, Surface/PolygonPatch,
  MultiCurve, MultiSurface) read by terrio vs ogr2ogr, and written by terrio then read by GDAL.
- GeoPackage round-trips (GDAL -> terrio -> GDAL): ISO WKB equality, gpkg_extensions
  registration (gpkg_geom_*), exact circular-arc R-tree bounds, and validate-gpkg.
- set-geom-type (--linear, --curve, --multi, --single, --geometry-type) vs ``gdal vector set-geom-type``.
- Reprojection (EPSG:25832 -> EPSG:4326) preserving arc control points vs ogr2ogr.
- GeoParquet WKB round-trip readable by GDAL.
- Linear-only format coercion (GeoJSON) vs ogr2ogr.
- INTERLIS 2.3 ARC segments converted to GeoPackage and read by GDAL.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET

from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()

IDENTICAL, TOLERANCE, DIFFERS = "identical", "within tolerance", "differs"


def run_cmd(cmd: list[str]) -> tuple[int, str, str]:
    p = subprocess.run(cmd, capture_output=True, text=True)
    return p.returncode, p.stdout, p.stderr


def load_ogr(path: Path, layer: str | None = None):
    ds = ogr.Open(str(path))
    if ds is None:
        raise RuntimeError(f"GDAL could not open {path}")
    lyr = ds.GetLayerByName(layer) if layer else ds.GetLayer(0)
    if lyr is None:
        raise RuntimeError(f"GDAL could not open layer {layer!r} in {path}")
    gtype = ogr.GeometryTypeToName(lyr.GetGeomType())
    extent = lyr.GetExtent() if lyr.GetFeatureCount() > 0 else None
    feats = []
    for f in lyr:
        g = f.GetGeometryRef()
        feats.append((g.Clone() if g is not None else None, f.items()))
    return gtype, extent, feats


def collect_coords(g: ogr.Geometry) -> list[tuple[float, ...]]:
    """Recursively collect all coordinate tuples from any OGR geometry (linear or curved)."""
    out: list[tuple[float, ...]] = []
    n_sub = g.GetGeometryCount()
    if n_sub > 0:
        for i in range(n_sub):
            out.extend(collect_coords(g.GetGeometryRef(i)))
    else:
        for i in range(g.GetPointCount()):
            if g.Is3D():
                out.append(g.GetPoint(i))
            else:
                out.append(g.GetPoint_2D(i))
    return out


def max_coord_diff(a: ogr.Geometry, b: ogr.Geometry) -> float | None:
    ca, cb = collect_coords(a), collect_coords(b)
    if len(ca) != len(cb):
        return None
    mx = 0.0
    for pa, pb in zip(ca, cb):
        if len(pa) != len(pb):
            return None
        for xa, xb in zip(pa, pb):
            mx = max(mx, abs(xa - xb))
    return mx


def max_env_diff(a: tuple[float, float, float, float], b: tuple[float, float, float, float]) -> float:
    return max(abs(x - y) for x, y in zip(a, b))


def write_xplangml_fixture(path: Path) -> None:
    xml = """<?xml version="1.0" encoding="UTF-8"?>
<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml/3.2"
                       xmlns:xplan="http://www.xplanung.de/xplangml/5/4"
                       gml:id="fc1">
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f1">
      <xplan:name>arc</xplan:name>
      <xplan:geom>
        <gml:Curve gml:id="c1" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:segments>
            <gml:Arc><gml:posList>500000 5700000 500010 5700010 500020 5700000</gml:posList></gml:Arc>
          </gml:segments>
        </gml:Curve>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f2">
      <xplan:name>arcstring</xplan:name>
      <xplan:geom>
        <gml:Curve gml:id="c2" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:segments>
            <gml:ArcString><gml:posList>500000 5700000 500010 5700010 500020 5700000 500030 5699990 500040 5700000</gml:posList></gml:ArcString>
          </gml:segments>
        </gml:Curve>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f3">
      <xplan:name>compound</xplan:name>
      <xplan:geom>
        <gml:Curve gml:id="c3" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:segments>
            <gml:LineStringSegment><gml:posList>500000 5700000 500010 5700000</gml:posList></gml:LineStringSegment>
            <gml:Arc><gml:posList>500010 5700000 500020 5700010 500030 5700000</gml:posList></gml:Arc>
            <gml:LineStringSegment><gml:posList>500030 5700000 500040 5700000</gml:posList></gml:LineStringSegment>
          </gml:segments>
        </gml:Curve>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f4">
      <xplan:name>circle</xplan:name>
      <xplan:geom>
        <gml:Curve gml:id="c4" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:segments>
            <gml:Circle><gml:posList>500000 5700000 500010 5700010 500020 5700000</gml:posList></gml:Circle>
          </gml:segments>
        </gml:Curve>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f5">
      <xplan:name>circle_by_center</xplan:name>
      <xplan:geom>
        <gml:Curve gml:id="c5" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:segments>
            <gml:CircleByCenterPoint numArc="1">
              <gml:pos>500050 5700050</gml:pos>
              <gml:radius uom="m">25</gml:radius>
            </gml:CircleByCenterPoint>
          </gml:segments>
        </gml:Curve>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f6">
      <xplan:name>arc_by_center</xplan:name>
      <xplan:geom>
        <gml:Curve gml:id="c6" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:segments>
            <gml:ArcByCenterPoint numArc="1">
              <gml:pos>500050 5700050</gml:pos>
              <gml:radius uom="m">20</gml:radius>
              <gml:startAngle uom="deg">0</gml:startAngle>
              <gml:endAngle uom="deg">90</gml:endAngle>
            </gml:ArcByCenterPoint>
          </gml:segments>
        </gml:Curve>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f7">
      <xplan:name>curve_polygon</xplan:name>
      <xplan:geom>
        <gml:Polygon gml:id="p1" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:exterior>
            <gml:Ring>
              <gml:curveMember>
                <gml:Curve gml:id="cr1">
                  <gml:segments>
                    <gml:LineStringSegment><gml:posList>500000 5700000 500040 5700000</gml:posList></gml:LineStringSegment>
                    <gml:Arc><gml:posList>500040 5700000 500050 5700010 500040 5700020</gml:posList></gml:Arc>
                    <gml:LineStringSegment><gml:posList>500040 5700020 500000 5700020 500000 5700000</gml:posList></gml:LineStringSegment>
                  </gml:segments>
                </gml:Curve>
              </gml:curveMember>
            </gml:Ring>
          </gml:exterior>
          <gml:interior>
            <gml:LinearRing>
              <gml:posList>500010 5700005 500020 5700005 500020 5700015 500010 5700015 500010 5700005</gml:posList>
            </gml:LinearRing>
          </gml:interior>
        </gml:Polygon>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f8">
      <xplan:name>surface_patch</xplan:name>
      <xplan:geom>
        <gml:Surface gml:id="s1" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:patches>
            <gml:PolygonPatch>
              <gml:exterior>
                <gml:Ring>
                  <gml:curveMember>
                    <gml:Curve gml:id="sc1">
                      <gml:segments>
                        <gml:Circle><gml:posList>500100 5700000 500110 5700010 500120 5700000</gml:posList></gml:Circle>
                      </gml:segments>
                    </gml:Curve>
                  </gml:curveMember>
                </gml:Ring>
              </gml:exterior>
            </gml:PolygonPatch>
          </gml:patches>
        </gml:Surface>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f9">
      <xplan:name>multicurve</xplan:name>
      <xplan:geom>
        <gml:MultiCurve gml:id="mc1" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:curveMember>
            <gml:LineString gml:id="ls1"><gml:posList>500000 5700000 500010 5700010</gml:posList></gml:LineString>
          </gml:curveMember>
          <gml:curveMember>
            <gml:Curve gml:id="mc_c1">
              <gml:segments>
                <gml:Arc><gml:posList>500010 5700010 500020 5700020 500030 5700010</gml:posList></gml:Arc>
              </gml:segments>
            </gml:Curve>
          </gml:curveMember>
        </gml:MultiCurve>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_Objekt gml:id="f10">
      <xplan:name>multisurface</xplan:name>
      <xplan:geom>
        <gml:MultiSurface gml:id="ms1" srsName="urn:ogc:def:crs:EPSG::25832" srsDimension="2">
          <gml:surfaceMember>
            <gml:Polygon gml:id="mp1">
              <gml:exterior>
                <gml:LinearRing><gml:posList>500000 5700000 500010 5700000 500010 5700010 500000 5700000</gml:posList></gml:LinearRing>
              </gml:exterior>
            </gml:Polygon>
          </gml:surfaceMember>
          <gml:surfaceMember>
            <gml:Polygon gml:id="mp2">
              <gml:exterior>
                <gml:Ring>
                  <gml:curveMember>
                    <gml:Curve gml:id="ms_c1">
                      <gml:segments>
                        <gml:Circle><gml:posList>500200 5700000 500210 5700010 500220 5700000</gml:posList></gml:Circle>
                      </gml:segments>
                    </gml:Curve>
                  </gml:curveMember>
                </gml:Ring>
              </gml:exterior>
            </gml:Polygon>
          </gml:surfaceMember>
        </gml:MultiSurface>
      </xplan:geom>
    </xplan:BP_Objekt>
  </gml:featureMember>
</gml:FeatureCollection>
"""
    path.write_text(xml, encoding="utf-8")


def write_gdal_gpkg_fixture(path: Path) -> None:
    """Create a multi-layer GeoPackage using GDAL 3.13.3 covering all 5 curve types + 3D + 3/4 circle."""
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(25832)
    srs.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)

    drv = ogr.GetDriverByName("GPKG")
    if path.exists():
        drv.DeleteDataSource(str(path))
    ds = drv.CreateDataSource(str(path))

    specs = [
        ("circular_strings", ogr.wkbCircularString, [
            ("semi", "CIRCULARSTRING (500000 5700000, 500010 5700010, 500020 5700000)"),
            ("three_quarter", "CIRCULARSTRING (500010 5700000, 500000 5700010, 500000 5699990)"),
        ]),
        ("circular_strings_z", ogr.wkbCircularStringZ, [
            ("arc_z", "CIRCULARSTRING Z (500000 5700000 100, 500010 5700010 120, 500020 5700000 140)"),
        ]),
        ("compound_curves", ogr.wkbCompoundCurve, [
            ("cc", "COMPOUNDCURVE ((500000 5700000, 500010 5700000), CIRCULARSTRING (500010 5700000, 500020 5700010, 500030 5700000))"),
        ]),
        ("curve_polygons", ogr.wkbCurvePolygon, [
            ("circle_poly", "CURVEPOLYGON (CIRCULARSTRING (500000 5700000, 500020 5700000, 500000 5700000))"),
            ("hole_poly", "CURVEPOLYGON (COMPOUNDCURVE ((500000 5700000, 500040 5700000), CIRCULARSTRING (500040 5700000, 500050 5700010, 500040 5700020), (500040 5700020, 500000 5700020, 500000 5700000)), (500010 5700005, 500020 5700005, 500020 5700015, 500010 5700015, 500010 5700005))"),
        ]),
        ("multi_curves", ogr.wkbMultiCurve, [
            ("mc", "MULTICURVE ((500000 5700000, 500010 5700010), CIRCULARSTRING (500010 5700010, 500020 5700020, 500030 5700010))"),
        ]),
        ("multi_surfaces", ogr.wkbMultiSurface, [
            ("ms", "MULTISURFACE (((500000 5700000, 500010 5700000, 500010 5700010, 500000 5700000)), CURVEPOLYGON (CIRCULARSTRING (500100 5700000, 500120 5700000, 500100 5700000)))"),
        ]),
    ]

    for layer_name, gtype, rows in specs:
        lyr = ds.CreateLayer(layer_name, srs=srs, geom_type=gtype)
        lyr.CreateField(ogr.FieldDefn("label", ogr.OFTString))
        for label, wkt in rows:
            feat = ogr.Feature(lyr.GetLayerDefn())
            feat.SetField("label", label)
            geom = ogr.CreateGeometryFromWkt(wkt)
            assert geom is not None, f"GDAL failed to parse {wkt}"
            feat.SetGeometry(geom)
            lyr.CreateFeature(feat)
    ds = None


def write_linear_gpkg_fixture(path: Path) -> None:
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(25832)
    srs.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    drv = ogr.GetDriverByName("GPKG")
    if path.exists():
        drv.DeleteDataSource(str(path))
    ds = drv.CreateDataSource(str(path))
    for name, gtype, wkt in [
        ("lines", ogr.wkbLineString, "LINESTRING (500000 5700000, 500010 5700010, 500020 5700000)"),
        ("polygons", ogr.wkbPolygon, "POLYGON ((500000 5700000, 500020 5700000, 500020 5700020, 500000 5700020, 500000 5700000))"),
        ("multilines", ogr.wkbMultiLineString, "MULTILINESTRING ((500000 5700000, 500010 5700010), (500020 5700000, 500030 5700010))"),
        ("multipolygons", ogr.wkbMultiPolygon, "MULTIPOLYGON (((500000 5700000, 500010 5700000, 500010 5700010, 500000 5700000)))"),
    ]:
        lyr = ds.CreateLayer(name, srs=srs, geom_type=gtype)
        lyr.CreateField(ogr.FieldDefn("label", ogr.OFTString))
        feat = ogr.Feature(lyr.GetLayerDefn())
        feat.SetField("label", name)
        feat.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        lyr.CreateFeature(feat)
    ds = None


def write_interlis_arc_fixture(path: Path) -> None:
    xtf = """<?xml version="1.0" encoding="UTF-8"?>
<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3">
  <HEADERSECTION SENDER="test" VERSION="2.3">
    <MODELS><MODEL NAME="M" VERSION="1" URI="https://example.org"/></MODELS>
  </HEADERSECTION>
  <DATASECTION>
    <M.T BID="b1">
      <M.T.ArcLine TID="1">
        <Geom>
          <POLYLINE>
            <COORD><C1>2600000</C1><C2>1200000</C2></COORD>
            <ARC><C1>2600020</C1><C2>1200000</C2><A1>2600010</A1><A2>1200010</A2></ARC>
            <COORD><C1>2600040</C1><C2>1200000</C2></COORD>
          </POLYLINE>
        </Geom>
      </M.T.ArcLine>
      <M.T.ArcParcel TID="2">
        <Geom>
          <SURFACE>
            <BOUNDARY>
              <POLYLINE>
                <COORD><C1>2600000</C1><C2>1200000</C2></COORD>
                <COORD><C1>2600040</C1><C2>1200000</C2></COORD>
                <ARC><C1>2600040</C1><C2>1200020</C2><A1>2600050</A1><A2>1200010</A2></ARC>
                <COORD><C1>2600000</C1><C2>1200020</C2></COORD>
                <COORD><C1>2600000</C1><C2>1200000</C2></COORD>
              </POLYLINE>
            </BOUNDARY>
          </SURFACE>
        </Geom>
      </M.T.ArcParcel>
    </M.T>
  </DATASECTION>
</TRANSFER>
"""
    path.write_text(xtf, encoding="utf-8")


def gpkg_extensions(path: Path) -> set[tuple[str, str]]:
    with sqlite3.connect(str(path)) as con:
        rows = con.execute(
            "SELECT table_name, extension_name FROM gpkg_extensions WHERE extension_name LIKE 'gpkg_geom_%'"
        ).fetchall()
    return {(r[0], r[1]) for r in rows}


def compare_layers(
    name: str,
    terrio_path: Path,
    gdal_path: Path,
    layer: str | None = None,
    gdal_layer: str | None = None,
    coord_tol: float = 1e-9,
    check_wkb_exact: bool = False,
) -> dict:
    tg, te, tf = load_ogr(terrio_path, layer)
    gg, ge, gf = load_ogr(gdal_path, gdal_layer if gdal_layer is not None else layer)
    if len(tf) != len(gf):
        return {"name": name, "status": DIFFERS, "reason": f"feature count {len(tf)} vs {len(gf)}"}
    max_diff = 0.0
    wkb_exact = True
    for i, ((ga, _), (gb, _)) in enumerate(zip(tf, gf)):
        if (ga is None) != (gb is None):
            return {"name": name, "status": DIFFERS, "reason": f"feature {i} null mismatch"}
        if ga is None:
            continue
        ta = ogr.GeometryTypeToName(ga.GetGeometryType())
        tb = ogr.GeometryTypeToName(gb.GetGeometryType())
        if ta != tb:
            return {"name": name, "status": DIFFERS, "reason": f"feature {i} type {ta} vs {tb}"}
        if bytes(ga.ExportToIsoWkb()) != bytes(gb.ExportToIsoWkb()):
            wkb_exact = False
        diff = max_coord_diff(ga, gb)
        if diff is None:
            return {
                "name": name,
                "status": DIFFERS,
                "reason": f"feature {i} coord count {len(collect_coords(ga))} vs {len(collect_coords(gb))}",
            }
        max_diff = max(max_diff, diff)
    env_diff = max_env_diff(te, ge) if (te and ge) else 0.0
    if max_diff > coord_tol or env_diff > coord_tol:
        return {
            "name": name,
            "status": DIFFERS,
            "max_coord_diff": max_diff,
            "max_env_diff": env_diff,
            "types": f"{tg} vs {gg}",
        }
    if wkb_exact and max_diff == 0.0 and env_diff == 0.0 and (not check_wkb_exact or tg == gg):
        return {"name": name, "status": IDENTICAL}
    if check_wkb_exact and not wkb_exact:
        return {"name": name, "status": TOLERANCE, "max_coord_diff": max_diff, "max_env_diff": env_diff}
    return {"name": name, "status": IDENTICAL if max_diff == 0.0 and env_diff == 0.0 else TOLERANCE, "max_coord_diff": max_diff, "max_env_diff": env_diff}


def run_suite(terrio_bin: str, work: Path) -> list[dict]:
    cases: list[dict] = []

    # 1. XPlanGML / GML 3.2 read comparison
    xplan_gml = work / "xplan.gml"
    write_xplangml_fixture(xplan_gml)
    terrio_xplan = work / "xplan_terrio.gpkg"
    gdal_xplan = work / "xplan_gdal.gpkg"
    rc, out, err = run_cmd([terrio_bin, "convert", str(xplan_gml), str(terrio_xplan)])
    if rc != 0:
        cases.append({"name": "gml-read-xplangml", "status": DIFFERS, "reason": err.strip() or out.strip()})
    else:
        rc2, out2, err2 = run_cmd(["ogr2ogr", "-f", "GPKG", str(gdal_xplan), str(xplan_gml)])
        if rc2 != 0:
            cases.append({"name": "gml-read-xplangml", "status": DIFFERS, "reason": f"ogr2ogr: {err2.strip()}"})
        else:
            # Compare feature by feature (GML CircleByCenterPoint/ArcByCenterPoint use trig)
            cases.append(compare_layers("gml-read-xplangml", terrio_xplan, gdal_xplan, coord_tol=1e-7))

    # 2. GeoPackage round-trip (all 5 curve types + Z + exact 3/4 circle R-tree envelope + gpkg_extensions + validate-gpkg)
    gdal_curves = work / "gdal_curves.gpkg"
    write_gdal_gpkg_fixture(gdal_curves)
    terrio_curves = work / "terrio_curves.gpkg"
    rc, out, err = run_cmd([terrio_bin, "convert", str(gdal_curves), str(terrio_curves)])
    if rc != 0:
        cases.append({"name": "gpkg-roundtrip-all-types", "status": DIFFERS, "reason": err.strip() or out.strip()})
    else:
        for layer_name in ("circular_strings", "circular_strings_z", "compound_curves", "curve_polygons", "multi_curves", "multi_surfaces"):
            cases.append(compare_layers(f"gpkg-roundtrip-{layer_name}", terrio_curves, gdal_curves, layer=layer_name, coord_tol=1e-9, check_wkb_exact=True))
        ext_t = gpkg_extensions(terrio_curves)
        ext_g = gpkg_extensions(gdal_curves)
        if ext_g.issubset(ext_t):
            cases.append({"name": "gpkg-extensions-registration", "status": IDENTICAL})
        else:
            cases.append({"name": "gpkg-extensions-registration", "status": DIFFERS, "missing": sorted(ext_g - ext_t)})
        rc_v, out_v, err_v = run_cmd([terrio_bin, "gpkg-validate", str(terrio_curves)])
        cases.append(
            {"name": "gpkg-validate", "status": IDENTICAL}
            if rc_v == 0
            else {"name": "gpkg-validate", "status": DIFFERS, "reason": err_v.strip() or out_v.strip()}
        )

    # 3. GML write round-trip (terrio writes curved GML -> GDAL reads it back). The reference is
    # GDAL's own GML export of the layer, read back by GDAL, not the GeoPackage source: GDAL reads
    # a 3-point full-circle <gml:Circle> back as a closed 5-point CIRCULARSTRING whichever writer
    # produced it. GDAL writes no .xsd for the reference: its schema declares a curve layer as
    # gml:CurvePropertyType, which GDAL reads back as CompoundCurve, so the case would compare the
    # schemas rather than the geometry encoding.
    gdal_gml_refs: dict[str, Path] = {}

    def gdal_gml_reference(layer_name: str) -> Path | str:
        """Write GDAL's GML 3.2 export of a curve layer once; return its path or ogr2ogr's error."""
        if layer_name not in gdal_gml_refs:
            ref = work / f"gdal_{layer_name}.gml"
            rc, out, err = run_cmd(["ogr2ogr", "-f", "GML", "-dsco", "FORMAT=GML3.2", "-dsco", "XSISCHEMA=OFF", str(ref), str(gdal_curves), layer_name])
            if rc != 0:
                return f"ogr2ogr: {err.strip() or out.strip()}"
            gdal_gml_refs[layer_name] = ref
        return gdal_gml_refs[layer_name]

    def compare_gml_write(name: str, gml_out: Path, layer_name: str) -> dict:
        """Compare terrio's GML with GDAL's GML of the same layer, both read back by GDAL."""
        ref = gdal_gml_reference(layer_name)
        if isinstance(ref, str):
            return {"name": name, "status": DIFFERS, "reason": ref}
        return compare_layers(name, gml_out, ref, layer=None, gdal_layer=None, coord_tol=1e-7)

    for layer_name in ("circular_strings", "compound_curves", "curve_polygons", "multi_curves", "multi_surfaces"):
        gml_out = work / f"written_{layer_name}.gml"
        rc, out, err = run_cmd([terrio_bin, "convert", str(gdal_curves), str(gml_out), "--layer", layer_name])
        if rc != 0:
            cases.append({"name": f"gml-write-{layer_name}", "status": DIFFERS, "reason": err.strip() or out.strip()})
        else:
            cases.append(compare_gml_write(f"gml-write-{layer_name}", gml_out, layer_name))

    # 3b. GML write with --lco COMPOUND_CURVE=CURVE (single gml:Curve with gml:segments, no CompositeCurve)
    gml_ns = "{http://www.opengis.net/gml/3.2}"
    for layer_name in ("compound_curves", "curve_polygons", "multi_curves", "multi_surfaces"):
        gml_out = work / f"written_curve_{layer_name}.gml"
        rc, out, err = run_cmd([terrio_bin, "convert", str(gdal_curves), str(gml_out), "--layer", layer_name, "--lco", "COMPOUND_CURVE=CURVE"])
        if rc != 0:
            cases.append({"name": f"gml-write-curve-{layer_name}", "status": DIFFERS, "reason": err.strip() or out.strip()})
            continue
        text = gml_out.read_text(encoding="utf-8")
        if "CompositeCurve" in text:
            cases.append({"name": f"gml-write-curve-{layer_name}", "status": DIFFERS, "reason": "output still contains CompositeCurve"})
            continue
        if layer_name == "curve_polygons":
            try:
                root = ET.fromstring(text)
            except ET.ParseError as exc:
                cases.append({"name": f"gml-write-curve-{layer_name}", "status": DIFFERS, "reason": f"invalid XML: {exc}"})
                continue
            rings = root.findall(f".//{gml_ns}exterior/{gml_ns}Ring")
            bad_ring = None
            for ring in rings:
                members = ring.findall(f"{gml_ns}curveMember")
                if len(members) != 1 or members[0].find(f"{gml_ns}Curve/{gml_ns}segments") is None:
                    bad_ring = f"expected 1 curveMember with Curve/segments, got {len(members)}"
                    break
            if not rings or bad_ring is not None:
                cases.append({"name": f"gml-write-curve-{layer_name}", "status": DIFFERS, "reason": bad_ring or "no exterior gml:Ring found"})
                continue
        cases.append(compare_gml_write(f"gml-write-curve-{layer_name}", gml_out, layer_name))

    # 4. set-geom-type --linear, --curve, --multi, --single, --geometry-type vs gdal vector set-geom-type
    for layer_name in ("circular_strings", "compound_curves", "curve_polygons", "multi_curves", "multi_surfaces"):
        t_lin = work / f"lin_terrio_{layer_name}.gpkg"
        g_lin = work / f"lin_gdal_{layer_name}.gpkg"
        rc1, _, err1 = run_cmd([terrio_bin, "set-geom-type", str(gdal_curves), str(t_lin), "--layer", layer_name, "--linear"])
        rc2, _, err2 = run_cmd(["gdal", "vector", "set-geom-type", "--input-layer", layer_name, "--linear", str(gdal_curves), str(g_lin), "--overwrite"])
        if rc1 != 0 or rc2 != 0:
            cases.append({"name": f"set-geom-type-linear-{layer_name}", "status": DIFFERS, "reason": f"terrio={err1.strip()} gdal={err2.strip()}"})
        else:
            # GDAL's unshifted circumcenter on 5700 km UTM northings has ~2e-7 m rounding error.
            cases.append(compare_layers(f"set-geom-type-linear-{layer_name}", t_lin, g_lin, coord_tol=1e-6))

    linear_gpkg = work / "linear.gpkg"
    write_linear_gpkg_fixture(linear_gpkg)
    for layer_name in ("lines", "polygons", "multilines", "multipolygons"):
        t_cur = work / f"cur_terrio_{layer_name}.gpkg"
        g_cur = work / f"cur_gdal_{layer_name}.gpkg"
        rc1, _, err1 = run_cmd([terrio_bin, "set-geom-type", str(linear_gpkg), str(t_cur), "--layer", layer_name, "--curve"])
        rc2, _, err2 = run_cmd(["gdal", "vector", "set-geom-type", "--input-layer", layer_name, "--curve", str(linear_gpkg), str(g_cur), "--overwrite"])
        if rc1 != 0 or rc2 != 0:
            cases.append({"name": f"set-geom-type-curve-{layer_name}", "status": DIFFERS, "reason": f"terrio={err1.strip()} gdal={err2.strip()}"})
        else:
            cases.append(compare_layers(f"set-geom-type-curve-{layer_name}", t_cur, g_cur, coord_tol=1e-9, check_wkb_exact=True))

    for tag, flag, layer_name in [
        ("multi-circular", ["--multi"], "circular_strings"),
        ("multi-curvepoly", ["--multi"], "curve_polygons"),
        ("single-multicurve", ["--single"], "multi_curves"),
        ("single-multisurface", ["--single"], "multi_surfaces"),
        ("force-multisurface", ["--geometry-type", "MULTISURFACE"], "curve_polygons"),
    ]:
        t_out = work / f"sgt_terrio_{tag}.gpkg"
        g_out = work / f"sgt_gdal_{tag}.gpkg"
        rc1, _, err1 = run_cmd([terrio_bin, "set-geom-type", str(gdal_curves), str(t_out), "--layer", layer_name, *flag])
        rc2, _, err2 = run_cmd(["gdal", "vector", "set-geom-type", "--input-layer", layer_name, *flag, str(gdal_curves), str(g_out), "--overwrite"])
        if rc1 != 0 or rc2 != 0:
            cases.append({"name": f"set-geom-type-{tag}", "status": DIFFERS, "reason": f"terrio={err1.strip()} gdal={err2.strip()}"})
        else:
            cases.append(compare_layers(f"set-geom-type-{tag}", t_out, g_out, coord_tol=1e-9, check_wkb_exact=True))

    # 5. Reprojection preserving arcs (EPSG:25832 -> EPSG:4326)
    t_reproj = work / "reproj_terrio.gpkg"
    g_reproj = work / "reproj_gdal.gpkg"
    rc1, _, err1 = run_cmd([terrio_bin, "convert", str(gdal_curves), str(t_reproj), "--t-srs", "EPSG:4326"])
    rc2, _, err2 = run_cmd(["ogr2ogr", "-f", "GPKG", "-t_srs", "EPSG:4326", str(g_reproj), str(gdal_curves)])
    if rc1 != 0 or rc2 != 0:
        cases.append({"name": "reproject-curves", "status": DIFFERS, "reason": f"terrio={err1.strip()} gdal={err2.strip()}"})
    else:
        for layer_name in ("circular_strings", "compound_curves", "curve_polygons", "multi_curves", "multi_surfaces"):
            cases.append(compare_layers(f"reproject-{layer_name}", t_reproj, g_reproj, layer=layer_name, coord_tol=1e-8))

    # 6. GeoParquet WKB round-trip
    for layer_name in ("circular_strings", "compound_curves", "curve_polygons", "multi_curves", "multi_surfaces"):
        pq = work / f"curves_{layer_name}.parquet"
        back = work / f"curves_{layer_name}_back.gpkg"
        rc1, _, err1 = run_cmd([terrio_bin, "convert", str(gdal_curves), str(pq), "--layer", layer_name])
        rc2, _, err2 = run_cmd([terrio_bin, "convert", str(pq), str(back)])
        if rc1 != 0 or rc2 != 0:
            cases.append({"name": f"geoparquet-roundtrip-{layer_name}", "status": DIFFERS, "reason": f"write={err1.strip()} read={err2.strip()}"})
        else:
            cases.append(compare_layers(f"geoparquet-roundtrip-{layer_name}", back, gdal_curves, layer=None, gdal_layer=layer_name, coord_tol=1e-9, check_wkb_exact=True))

    # 7. Linear-format coercion (GeoJSON) vs ogr2ogr
    for layer_name in ("circular_strings", "curve_polygons"):
        t_gj = work / f"terrio_{layer_name}.geojson"
        g_gj = work / f"gdal_{layer_name}.geojson"
        rc1, _, err1 = run_cmd([terrio_bin, "convert", str(gdal_curves), str(t_gj), "--layer", layer_name])
        rc2, _, err2 = run_cmd(["ogr2ogr", "-f", "GeoJSON", str(g_gj), str(gdal_curves), layer_name])
        if rc1 != 0 or rc2 != 0:
            cases.append({"name": f"geojson-linearize-{layer_name}", "status": DIFFERS, "reason": f"terrio={err1.strip()} gdal={err2.strip()}"})
        else:
            cases.append(compare_layers(f"geojson-linearize-{layer_name}", t_gj, g_gj, coord_tol=1e-6))

    # 8. INTERLIS 2.3 ARC -> GeoPackage read by GDAL + validated
    xtf = work / "arcs.xtf"
    write_interlis_arc_fixture(xtf)
    xtf_gpkg = work / "arcs.gpkg"
    rc, out, err = run_cmd([terrio_bin, "convert", str(xtf), str(xtf_gpkg)])
    if rc != 0:
        cases.append({"name": "interlis-arc-gpkg", "status": DIFFERS, "reason": err.strip() or out.strip()})
    else:
        _, _, line_feats = load_ogr(xtf_gpkg, "T.ArcLine")
        _, _, poly_feats = load_ogr(xtf_gpkg, "T.ArcParcel")
        rc_v, _, err_v = run_cmd([terrio_bin, "gpkg-validate", str(xtf_gpkg)])
        ok = (
            rc_v == 0
            and len(line_feats) == 1
            and ogr.GeometryTypeToName(line_feats[0][0].GetGeometryType()) == "Multi Curve"
            and len(poly_feats) == 1
            and ogr.GeometryTypeToName(poly_feats[0][0].GetGeometryType()) == "Multi Surface"
        )
        cases.append(
            {"name": "interlis-arc-gpkg", "status": IDENTICAL}
            if ok
            else {
                "name": "interlis-arc-gpkg",
                "status": DIFFERS,
                "reason": f"validate_rc={rc_v} err={err_v.strip()} types={(ogr.GeometryTypeToName(line_feats[0][0].GetGeometryType()), ogr.GeometryTypeToName(poly_feats[0][0].GetGeometryType()))}",
            }
        )

    return cases


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--terrio", required=True, help="Path to terrio binary")
    ap.add_argument("--work-dir", help="Optional working directory (kept on exit)")
    ap.add_argument("--json", help="Write JSON report to this path")
    args = ap.parse_args()

    if args.work_dir:
        work = Path(args.work_dir)
        work.mkdir(parents=True, exist_ok=True)
        cases = run_suite(args.terrio, work)
    else:
        with tempfile.TemporaryDirectory(prefix="terrio-curves-") as tmp:
            cases = run_suite(args.terrio, Path(tmp))

    identical = sum(1 for c in cases if c["status"] == IDENTICAL)
    tol = sum(1 for c in cases if c["status"] == TOLERANCE)
    differs = sum(1 for c in cases if c["status"] == DIFFERS)
    print(f"curves: {len(cases)} cases — {identical} identical, {tol} within tolerance, {differs} differs")
    for c in cases:
        if c["status"] != IDENTICAL:
            print(f"  [{c['status']}] {c['name']}: { {k: v for k, v in c.items() if k not in ('name', 'status')} }")
    if args.json:
        Path(args.json).write_text(json.dumps({"cases": cases}, indent=2), encoding="utf-8")
    return 0 if differs == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
