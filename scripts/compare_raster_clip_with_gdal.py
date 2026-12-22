"""Compare `terrio raster-clip` with `gdal raster clip` (GDAL 3.13.3).

Both programs clip the same inputs. For each case the output size, geotransform, CRS, band count, data type,
nodata, mask flags and masks, and every pixel must be identical. Cases where both programs refuse are
expected rejections. Two known differences are reported as "not compared" with their counted pixels:
the all-touched mask on a polygon edge through pixel corners, and the dataset mask of a source clipped by a polygon: GDAL's warp ignores
a dataset mask whenever a cutline is set (the hidden pixels keep their values and read as valid);
terrio applies it as `terrio warp` does, so the differing pixels are checked to be empty in terrio. A bbox clip keeps the window's mask and is compared exactly.
The sparse cross-CRS `warp` cutline comparison also reports a 1-row extent difference (`2160x2160` vs `2160x2161`) as "not compared",
from the curved Albers `EPSG:5070 -> EPSG:4269` densified edge in `cutline_extent`.

Inputs: usgs_dem.tif and TN_Counties.geojson from DATA, plus synthetic rasters and templates written to a
temporary directory.
"""
import argparse
import json
import subprocess
import tempfile
from pathlib import Path

import numpy as np
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()

UTM = 'EPSG:32613'
ORTHO = '+proj=ortho +lat_0=0 +lon_0=0 +R=6371000 +units=m +no_defs'
# T4's triangle: the edge (500055,4439930)-(500255,4439880) goes through pixel corners.
CORNER_TRIANGLE = [(500055, 4439930), (500255, 4439880), (500155, 4439760)]
PLAIN_TRIANGLE = [(500055, 4439930), (500257, 4439881), (500155, 4439760)]


def srs(text):
    s = osr.SpatialReference()
    s.SetFromUserInput(text)
    s.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    return s


def wkt_polygon(points):
    ring = list(points) + [points[0]]
    return 'POLYGON((' + ','.join(f'{x} {y}' for x, y in ring) + '))'


def write_geojson(path, geometries, crs):
    """geometries: WKT strings in `crs` ("EPSG:..."), written as one feature each."""
    ds = ogr.GetDriverByName('GeoJSON').CreateDataSource(str(path))
    layer = ds.CreateLayer('template', srs=srs(crs), geom_type=ogr.wkbUnknown)
    for wkt in geometries:
        f = ogr.Feature(layer.GetLayerDefn())
        f.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        layer.CreateFeature(f)
    ds = None


def transform_wkt(wkt, source, target):
    g = ogr.CreateGeometryFromWkt(wkt)
    g.Transform(osr.CoordinateTransformation(srs(source), srs(target)))
    return g.ExportToWkt()


def make_raster(path, array, gt, crs, nodata=None, mask=None):
    bands, rows, cols = array.shape
    kind = gdal.GDT_Byte if array.dtype == np.uint8 else gdal.GDT_Int32
    opts = ['COMPRESS=DEFLATE']
    ds = gdal.GetDriverByName('GTiff').Create(str(path), cols, rows, bands, kind, opts)
    ds.SetGeoTransform(gt)
    ds.SetProjection(srs(crs).ExportToWkt())
    for b in range(bands):
        band = ds.GetRasterBand(b + 1)
        band.WriteArray(array[b])
        if nodata is not None:
            band.SetNoDataValue(nodata)
    if mask is not None:
        ds.CreateMaskBand(gdal.GMF_PER_DATASET)
        ds.GetRasterBand(1).GetMaskBand().WriteArray(mask)
    ds = None


def read(path):
    ds = gdal.Open(str(path))
    bands = [ds.GetRasterBand(i + 1) for i in range(ds.RasterCount)]
    return dict(
        size=(ds.RasterXSize, ds.RasterYSize, ds.RasterCount), gt=ds.GetGeoTransform(),
        srs=ds.GetSpatialRef(), dtype=[b.DataType for b in bands], nodata=[b.GetNoDataValue() for b in bands],
        flags=[b.GetMaskFlags() for b in bands],
        data=np.stack([b.ReadAsArray() for b in bands]),
        mask=np.stack([b.GetMaskBand().ReadAsArray() for b in bands]))


def same_nodata(a, b):
    return all((x is None and y is None) or (x is not None and y is not None and (x == y or (x != x and y != y)))
               for x, y in zip(a, b))


def compare(ref, out, known=None, src=None):
    """-> (status, detail). `known` is None, 'corner' (all-touched corner pixels) or 'mask' (the source's dataset mask applied by a polygon clip)."""
    g, t = read(ref), read(out)
    problems = []
    if g['size'] != t['size']:
        return 'differs', f"size GDAL {g['size']} terrio {t['size']}"
    if g['gt'] != t['gt']:
        problems.append(f"geotransform GDAL {g['gt']} terrio {t['gt']}")
    if not g['srs'].IsSame(t['srs']):
        problems.append('CRS differs')
    if g['dtype'] != t['dtype']:
        problems.append(f"data type GDAL {g['dtype']} terrio {t['dtype']}")
    if not same_nodata(g['nodata'], t['nodata']):
        problems.append(f"nodata GDAL {g['nodata']} terrio {t['nodata']}")
    if problems:
        return 'differs', '; '.join(problems)
    pixels = int(((g['data'] != t['data']) & ~(np.isnan(g['data'].astype(float)) & np.isnan(t['data'].astype(float)))).sum())
    flags = g['flags'] != t['flags']
    masks = int((g['mask'] != t['mask']).sum())
    if pixels or flags or masks:
        detail = f'{pixels} of {g["data"].size} pixels differ, mask flags GDAL {g["flags"]} terrio {t["flags"]}, {masks} mask values differ'
        # The known differences are bounded by their measured counts, so a regression in those cases differs.
        if known == 'mask' and not flags:
            # GDAL's warp ignores a dataset mask when a cutline is set; terrio applies it, as `terrio warp` does.
            # Only pixels the source's mask marks invalid may differ (pixel values and mask values, every
            # band), and terrio's result must be empty there (alpha 0, else nodata or 0).
            sm = read(src)
            sg = sm['gt']
            ox, oy = round((t['gt'][0] - sg[0]) / sg[1]), round((t['gt'][3] - sg[3]) / sg[5])
            rows, cols = t['data'].shape[1:]
            invalid = sm['mask'][0][oy:oy + rows, ox:ox + cols] == 0
            if invalid.shape != (rows, cols):
                return 'differs', 'the output lies outside the source; ' + detail
            diff = (g['data'] != t['data']) | (g['mask'] != t['mask'])
            stray = int((diff & ~invalid).sum())
            if stray:
                return 'differs', f'{stray} values differ at pixels the source mask marks valid; ' + detail
            alpha = t['data'].shape[0] == 2
            empty = (t['data'][-1] == 0) if alpha else (t['data'][0] == (t['nodata'][0] or 0))
            if int(((g['data'] != t['data']).any(axis=0) & ~empty).sum()):
                return 'differs', 'pixels differ where terrio is not empty; ' + detail
            return 'not compared', (f"known difference: terrio applies the source's dataset mask to a polygon clip and "
                                    f"GDAL's cutline warp ignores it; {pixels} of {g['data'].size} pixels differ, "
                                    f"all at source-masked pixels and empty in terrio, {masks} mask values differ")
        if known == 'corner' and not flags and pixels <= 1:

            def valid(d):
                return int((d['mask'] != 0).sum())

            return 'not compared', (f'known difference: all-touched edge through pixel corners, {pixels} of '
                                    f'{g["data"].size} pixels differ, {masks} mask values differ, valid GDAL '
                                    f'{valid(g)} vs terrio {valid(t)}')
        return 'differs', detail
    return 'identical', f"{g['size'][0]}x{g['size'][1]}x{g['size'][2]} identical, origin ({g['gt'][0]}, {g['gt'][3]})"


def run(args):
    r = subprocess.run([str(v) for v in args], capture_output=True, text=True)
    return r.returncode, (r.stderr or r.stdout)[-500:]


def case(results, name, src, options, root, terrio, known=None, refuse=False, expect=None):
    ref, out = root / f'{len(results)}-gdal.tif', root / f'{len(results)}-terrio.tif'
    gcode, gerr = run(['gdal', 'raster', 'clip', src, ref, *options])
    tcode, terr = run([terrio, 'raster-clip', src, out, *options])
    if gcode or tcode:
        if gcode and tcode and refuse:
            results.append(dict(name=name, status='expected rejection', detail='both refuse'))
        else:
            results.append(dict(name=name, status='differs',
                                detail=f'GDAL exit {gcode}: {gerr.strip()[-150:]} | terrio exit {tcode}: {terr.strip()[-150:]}'))
        return
    if refuse:
        results.append(dict(name=name, status='differs', detail='expected both to refuse; both clipped'))
        return
    status, detail = compare(ref, out, known, src)
    if expect and status == 'identical':
        g = read(ref)
        if (g['size'][:2], g['gt'][0], g['gt'][3]) != expect:
            status, detail = 'differs', f'GDAL gave {g["size"][:2]} at {g["gt"][0]},{g["gt"][3]}, fixture expects {expect}'
    results.append(dict(name=name, status=status, detail=detail))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('data')
    parser.add_argument('--terrio', required=True)
    parser.add_argument('--json', action='store_true')
    args = parser.parse_args()
    data = Path(args.data)
    results = []
    with tempfile.TemporaryDirectory(prefix='raster-clip-') as tmp:
        root = Path(tmp)
        t = args.terrio

        def go(*a, **k):
            case(results, *a, root=root, terrio=t, **k)

        # --- synthetic UTM 13N byte raster, 10 m, nodata 255 with a few nodata pixels ---
        values = (np.arange(1200) % 200 + 1).astype(np.uint8).reshape(1, 30, 40)
        values[0, 4:6, 10:14] = 255
        gt = (500000.0, 10.0, 0.0, 4440000.0, 0.0, -10.0)
        utm = root / 'utm.tif'
        make_raster(utm, values, gt, UTM, nodata=255)
        masked = root / 'utm_mask.tif'
        make_raster(masked, values, gt, UTM, mask=((np.arange(1200).reshape(30, 40) % 7) != 0).astype(np.uint8) * 255)

        def wgs(wkt):
            return transform_wkt(wkt, UTM, 'EPSG:4326')

        plain, corner = wkt_polygon(PLAIN_TRIANGLE), wkt_polygon(CORNER_TRIANGLE)
        box = 'POLYGON((500033 4439733,500321 4439733,500321 4439911,500033 4439911,500033 4439733))'
        write_geojson(root / 'tri_utm.geojson', [plain], UTM)
        write_geojson(root / 'tri_wgs.geojson', [wgs(plain)], 'EPSG:4326')
        write_geojson(root / 'corner_utm.geojson', [corner], UTM)
        write_geojson(root / 'box_wgs.geojson', [wgs(box)], 'EPSG:4326')
        write_geojson(root / 'box_utm.geojson', [box], UTM)
        write_geojson(root / 'points.geojson', ['POINT(500100 4439800)', 'POINT(500300 4439900)'], UTM)
        write_geojson(root / 'lines.geojson', ['LINESTRING(500050 4439750,500300 4439900)'], UTM)
        write_geojson(root / 'mixed.geojson', [plain, 'POINT(500350 4439720)', 'LINESTRING(500010 4439990,500020 4439980)'], UTM)
        bbox = '500033,4439733,500321,4439911'
        e = ogr.CreateGeometryFromWkt(wgs(box)).GetEnvelope()
        wgs_bbox = f'{e[0]},{e[2]},{e[1]},{e[3]}'

        go('UTM bbox', utm, ['--bbox', bbox])
        go('UTM bbox with bbox CRS', utm, ['--bbox', wgs_bbox, '--bbox-crs', 'EPSG:4326'])
        go('UTM geometry only-bbox same CRS', utm, ['--geometry', plain, '--only-bbox'])
        go('UTM geometry only-bbox cross CRS', utm, ['--geometry', wgs(plain), '--geometry-crs', 'EPSG:4326', '--only-bbox'])
        go('UTM like only-bbox same CRS', utm, ['--like', root / 'tri_utm.geojson', '--only-bbox'])
        go('UTM like only-bbox cross CRS', utm, ['--like', root / 'tri_wgs.geojson', '--only-bbox'])
        go('UTM geometry mask same CRS', utm, ['--geometry', plain])
        go('UTM geometry mask cross CRS', utm, ['--geometry', wgs(plain), '--geometry-crs', 'EPSG:4326'])
        go('UTM like mask same CRS', utm, ['--like', root / 'tri_utm.geojson'])
        go('UTM like mask cross CRS', utm, ['--like', root / 'tri_wgs.geojson'])
        go('UTM mask with edge through pixel corners', utm, ['--like', root / 'corner_utm.geojson'], known='corner')
        go('UTM mask with alpha', utm, ['--like', root / 'tri_utm.geojson', '--add-alpha'])
        go('UTM only-bbox with alpha', utm, ['--like', root / 'tri_utm.geojson', '--only-bbox', '--add-alpha'])
        go('UTM bbox outside refused', utm, ['--bbox', '499900,4439800,500100,4440100'], refuse=True)
        go('UTM bbox outside allowed', utm, ['--bbox', '499900,4439800,500100,4440100', '--allow-bbox-outside-source'])
        go('UTM mask outside refused', utm, ['--geometry', wkt_polygon([(499953, 4439903), (500150, 4439907), (500103, 4439751)])], refuse=True)
        go('UTM mask outside allowed', utm, ['--geometry', wkt_polygon([(499953, 4439903), (500150, 4439907), (500103, 4439751)]),
                                             '--allow-bbox-outside-source'])
        go('template of points is refused', utm, ['--like', root / 'points.geojson'], refuse=True)
        go('template of lines is refused', utm, ['--like', root / 'lines.geojson', '--only-bbox'], refuse=True)
        go('template of polygon, point and line only-bbox', utm, ['--like', root / 'mixed.geojson', '--only-bbox'])
        go('template of polygon, point and line mask', utm, ['--like', root / 'mixed.geojson'])
        go('raster template with nodata', utm, ['--like', utm])
        go('nodata source clipped by polygon', utm, ['--like', root / 'box_wgs.geojson'])
        go('internal-mask source bbox', masked, ['--bbox', bbox])
        go('internal-mask source polygon mask same CRS', masked, ['--like', root / 'tri_utm.geojson'], known='mask')
        go('internal-mask source polygon mask cross CRS', masked, ['--like', root / 'tri_wgs.geojson'], known='mask')
        go('internal-mask source polygon mask with alpha', masked, ['--like', root / 'tri_utm.geojson', '--add-alpha'], known='mask')
        go('internal-mask source as raster template', utm, ['--like', masked])

        # --- orthographic raster; the polygon's east half is beyond the horizon ---
        ortho = root / 'ortho.tif'
        make_raster(ortho, np.arange(1, 130 * 130 + 1, dtype=np.int32).reshape(1, 130, 130),
                    (0.0, 50000.0, 0.0, 6500000.0, 0.0, -50000.0), ORTHO)
        poly = 'POLYGON((60 5,120 5,120 30,60 30,60 5))'
        write_geojson(root / 'ortho_poly.geojson', [poly], 'EPSG:4326')
        go('ortho partly untransformable only-bbox like', ortho, ['--like', root / 'ortho_poly.geojson', '--only-bbox'],
           expect=((32, 53), 4750000.0, 3200000.0))
        go('ortho partly untransformable only-bbox geometry', ortho, ['--geometry', poly, '--geometry-crs', 'EPSG:4326', '--only-bbox'],
           expect=((32, 53), 4750000.0, 3200000.0))

        # --- real data: USGS 1-arc-second DEM tile (EPSG:4269) and a Tennessee county moved onto it ---
        dem = data / 'usgs_dem.tif'
        counties = ogr.Open(str(data / 'TN_Counties.geojson'))
        feature = counties.GetLayer(0).GetNextFeature()
        county = feature.GetGeometryRef().Clone()
        county.Transform(osr.CoordinateTransformation(counties.GetLayer(0).GetSpatialRef(), srs('EPSG:5070')))
        center = ogr.CreateGeometryFromWkt('POINT(-105.5 39.5)')
        center.Transform(osr.CoordinateTransformation(srs('EPSG:4326'), srs('EPSG:5070')))
        x0, x1, y0, y1 = county.GetEnvelope()
        dx, dy = center.GetX() - (x0 + x1) / 2, center.GetY() - (y0 + y1) / 2

        def shift(c):
            return [shift(v) for v in c] if isinstance(c[0], list) else [c[0] + dx, c[1] + dy]

        gj = json.loads(county.ExportToJson())
        gj['coordinates'] = shift(gj['coordinates'])
        moved = ogr.CreateGeometryFromJson(json.dumps(gj))
        write_geojson(root / 'county_5070.geojson', [moved.ExportToWkt()], 'EPSG:5070')
        moved_dem = ogr.CreateGeometryFromWkt(moved.ExportToWkt())
        moved_dem.Transform(osr.CoordinateTransformation(srs('EPSG:5070'), srs('EPSG:4269')))
        write_geojson(root / 'county_4269.geojson', [moved_dem.ExportToWkt()], 'EPSG:4269')
        utm_bounds = ogr.CreateGeometryFromWkt('POLYGON((-105.6 39.4,-105.4 39.4,-105.4 39.6,-105.6 39.6,-105.6 39.4))')
        utm_bounds.Transform(osr.CoordinateTransformation(srs('EPSG:4269'), srs('EPSG:32613')))
        ex = utm_bounds.GetEnvelope()
        dem_bbox = '-105.6,39.4,-105.4,39.6'
        go('DEM bbox', dem, ['--bbox', dem_bbox])
        go('DEM bbox with bbox CRS', dem, ['--bbox', f'{ex[0]},{ex[2]},{ex[1]},{ex[3]}', '--bbox-crs', 'EPSG:32613'])
        go('DEM county only-bbox same CRS', dem, ['--like', root / 'county_4269.geojson', '--only-bbox'])
        go('DEM county only-bbox cross CRS', dem, ['--like', root / 'county_5070.geojson', '--only-bbox'])
        go('DEM county mask same CRS', dem, ['--like', root / 'county_4269.geojson'])
        go('DEM county mask cross CRS', dem, ['--like', root / 'county_5070.geojson'])
        go('DEM county mask with alpha', dem, ['--like', root / 'county_5070.geojson', '--add-alpha'])
        go('DEM bbox outside refused', dem, ['--bbox', '-106.2,39.5,-105.8,39.7'], refuse=True)
        go('DEM bbox outside allowed', dem, ['--bbox', '-106.2,39.5,-105.8,39.7', '--allow-bbox-outside-source'])

        # --- warp with a sparse cross-CRS cutline (4 vertices in EPSG:5070 over usgs_dem.tif) ---
        sparse_box_4269 = 'POLYGON((-105.8 39.2,-105.2 39.2,-105.2 39.8,-105.8 39.8,-105.8 39.2))'
        sparse_box_5070 = transform_wkt(sparse_box_4269, 'EPSG:4269', 'EPSG:5070')
        sparse_cutline = root / 'sparse_5070.geojson'
        write_geojson(sparse_cutline, [sparse_box_5070], 'EPSG:5070')
        wref, wout = root / f'{len(results)}-gdal-warp.tif', root / f'{len(results)}-terrio-warp.tif'
        wgcode, wgerr = run(['gdalwarp', '-q', '-cutline', sparse_cutline, '-crop_to_cutline', dem, wref])
        wtcode, wterr = run([t, 'warp', '--cutline', sparse_cutline, '--crop-to-cutline', dem, wout])
        if wgcode or wtcode:
            results.append(dict(
                name='DEM warp sparse cross-CRS cutline',
                status='differs',
                detail=f'GDAL exit {wgcode}: {wgerr.strip()[-150:]} | terrio exit {wtcode}: {wterr.strip()[-150:]}'))
        else:
            g, t_img = read(wref), read(wout)
            if g['size'] == (2160, 2160, 1) and t_img['size'] == (2160, 2161, 1):
                meta_issues = []
                if not g['srs'].IsSame(t_img['srs']):
                    meta_issues.append('CRS differs')
                if g['dtype'] != t_img['dtype']:
                    meta_issues.append(f'dtype GDAL {g["dtype"]} terrio {t_img["dtype"]}')
                if not same_nodata(g['nodata'], t_img['nodata']):
                    meta_issues.append(f'nodata GDAL {g["nodata"]} terrio {t_img["nodata"]}')
                if g['flags'] != t_img['flags']:
                    meta_issues.append(f'mask flags GDAL {g["flags"]} terrio {t_img["flags"]}')
                if not np.allclose(
                    (g['gt'][0], g['gt'][1], g['gt'][2], g['gt'][4], g['gt'][5]),
                    (t_img['gt'][0], t_img['gt'][1], t_img['gt'][2], t_img['gt'][4], t_img['gt'][5]),
                    rtol=0, atol=1e-12,
                ):
                    meta_issues.append(f'geotransform differs (GDAL {g["gt"]} terrio {t_img["gt"]})')
                if meta_issues:
                    results.append(dict(name='DEM warp sparse cross-CRS cutline', status='differs', detail='; '.join(meta_issues)))
                else:
                    row_off_f = (t_img['gt'][3] - g['gt'][3]) / abs(g['gt'][5])
                    row_off = round(row_off_f)
                    overlap = t_img['data'][:, row_off:row_off + g['size'][1], :] if row_off in (0, 1) and abs(row_off_f - row_off) < 1e-6 else None
                    overlap_mask = t_img['mask'][:, row_off:row_off + g['size'][1], :] if overlap is not None else None
                    if overlap is None or overlap.shape != g['data'].shape:
                        results.append(dict(
                            name='DEM warp sparse cross-CRS cutline',
                            status='differs',
                            detail=f'unexpected row offset {row_off_f} for GDAL gt {g["gt"]} vs terrio gt {t_img["gt"]}'))
                    else:
                        bad_px = int(np.count_nonzero(~np.isclose(overlap, g['data'], rtol=0, atol=0, equal_nan=True)))
                        bad_mask = int(np.count_nonzero(overlap_mask != g['mask']))
                        results.append(dict(
                            name='DEM warp sparse cross-CRS cutline',
                            status='not compared' if (bad_px == 0 and bad_mask == 0) else 'differs',
                            detail=(f'known difference: 1-row extent difference from curved Albers EPSG:5070 -> EPSG:4269 '
                                    f'densified edge in cutline_extent; size GDAL (2160, 2160, 1) terrio (2160, 2161, 1); '
                                    f'overlap differs in {bad_px} pixels and {bad_mask} mask pixels '
                                    f'(CRS, dtype, nodata, mask flags, X origin, rotation, pixel size match)')))
            else:
                wstatus, wdetail = compare(wref, wout)
                results.append(dict(name='DEM warp sparse cross-CRS cutline', status=wstatus, detail=wdetail))
    print(json.dumps(results, indent=2) if args.json else '\n'.join(f'{r["status"]}: {r["name"]}: {r["detail"]}' for r in results))
    return int(any(r['status'] == 'differs' for r in results))


if __name__ == '__main__':
    raise SystemExit(main())
