"""Raster/vector analysis is available without going through the CLI."""

import numpy as np
import pytest

import terrio


def features(layer):
    return layer.to_geojson()["features"]


@pytest.mark.parametrize("kind", ["loaded", "lazy", "path"])
def test_contour_band_options_and_3d_output(tmp_path, kind):
    values = np.array([[[0, 10], [0, 10]], [[0, 20], [0, 20]]], dtype="float32")
    source = terrio.Raster.from_array(values, (0, 1, 0, 2, 0, -1), crs="EPSG:4326")
    if kind != "loaded":
        path = tmp_path / "source.tif"
        source.write(str(path))
        source = path if kind == "path" else terrio.open_raster(str(path), lazy=True)
    lines = terrio.contour(source, band=2, levels=[10], with_z=True, field_name="height")
    result = features(lines)
    assert len(result) == 1
    assert result[0]["properties"]["height"] == 10
    coords = np.asarray(result[0]["geometry"]["coordinates"])
    np.testing.assert_allclose(coords[:, 0], 1, atol=1e-6)
    np.testing.assert_array_equal(coords[:, 2], 10)
    np.testing.assert_allclose((coords[:, 1].min(), coords[:, 1].max()), (0, 2), atol=1e-6)
    with pytest.raises(ValueError, match="interval or"):
        terrio.contour(source)
    with pytest.raises(ValueError, match="cannot be used together"):
        terrio.contour(source, interval=10, nodata=-9999, ignore_nodata=True)


def test_contour_polygons_between_levels():
    values = np.array([[[0, 0, 0], [0, 10, 0], [0, 0, 0]]], dtype="float64")
    source = terrio.Raster.from_array(values, (0, 1, 0, 3, 0, -1), crs="EPSG:4326")
    # gdal_contour -p -amin lo -amax hi -fl MIN 5 MAX (GDAL 3.13.2).
    bands = features(
        terrio.contour(
            source,
            levels=["min", 5, "MAX"],
            polygons=True,
            with_z=True,
            min_field_name="lo",
            max_field_name="hi",
        )
    )
    assert [
        (f["properties"]["ID"], f["properties"]["lo"], f["properties"]["hi"]) for f in bands
    ] == [
        (0, 0, 5),
        (1, 5, 10),
    ]
    assert all(f["geometry"]["type"] == "MultiPolygon" for f in bands)
    for f in bands:
        rings = [ring for part in f["geometry"]["coordinates"] for ring in part]
        assert all(point[2] == f["properties"]["hi"] for ring in rings for point in ring)
    upper = features(terrio.contour(source, exp_base=2, polygons=True))
    assert [f["properties"]["ELEV_MAX"] for f in upper] == [1, 2, 4, 8, 10]
    with pytest.raises(ValueError, match="invalid contour level"):
        terrio.contour(source, levels=["lowest"], polygons=True)
    with pytest.raises(ValueError, match="exponential base"):
        terrio.contour(source, interval=2, exp_base=2)


def test_footprint_band_union_intersection_mask_and_attributes():
    source = terrio.Raster.from_array(
        np.array([[[1, 0], [0, 0]], [[0, 1], [0, 0]]], dtype="uint8"),
        (0, 1, 0, 2, 0, -1),
        crs="EPSG:4326",
        nodata=0,
    )
    both = features(terrio.footprint(source, singlepart=True, attributes={"source": "test"}))
    assert len(both) == 1 and both[0]["properties"] == {"source": "test"}
    assert features(terrio.footprint(source, intersection=True)) == []
    mask = terrio.Raster.from_array(
        np.array([[[1, 0], [0, 0]]], dtype="uint8"), (0, 1, 0, 2, 0, -1), crs="EPSG:4326"
    )
    selected = features(terrio.footprint(source, mask=mask, bands=[1]))
    ring = selected[0]["geometry"]["coordinates"][0][0]
    assert {tuple(p) for p in ring} == {(0, 1), (1, 1), (1, 2), (0, 2)}


def test_footprint_per_band_nodata_and_path_lazy_streaming(tmp_path):
    """Honor per-band nodata values when streaming a VRT path lazily."""
    b1 = tmp_path / "b1.tif"
    b2 = tmp_path / "b2.tif"
    terrio.write_raster(
        terrio.Raster.from_array(
            np.array([[[0.0, 1.0], [0.0, 0.0]]], dtype="float64"),
            (0, 1, 0, 2, 0, -1),
            crs="EPSG:4326",
            nodata=0.0,
        ),
        str(b1),
    )
    terrio.write_raster(
        terrio.Raster.from_array(
            np.array([[[-1.0, -1.0], [5.0, -1.0]]], dtype="float64"),
            (0, 1, 0, 2, 0, -1),
            crs="EPSG:4326",
            nodata=-1.0,
        ),
        str(b2),
    )
    vrt = tmp_path / "per_band.vrt"
    vrt.write_text(
        f'<VRTDataset rasterXSize="2" rasterYSize="2">'
        f"<GeoTransform>0, 1, 0, 2, 0, -1</GeoTransform>"
        f'<VRTRasterBand dataType="Float64" band="1"><NoDataValue>0</NoDataValue>'
        f'<SimpleSource><SourceFilename relativeToVRT="0">{b1}</SourceFilename>'
        f"<SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>"
        f'<VRTRasterBand dataType="Float64" band="2"><NoDataValue>-1</NoDataValue>'
        f'<SimpleSource><SourceFilename relativeToVRT="0">{b2}</SourceFilename>'
        f"<SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>",
        encoding="utf-8",
    )
    only_b2 = features(terrio.footprint(str(vrt), bands=[2]))
    assert len(only_b2) == 1
    ring = only_b2[0]["geometry"]["coordinates"][0][0]
    assert {tuple(p) for p in ring} == {(0, 0), (1, 0), (1, 1), (0, 1)}
    assert features(terrio.footprint(str(vrt), intersection=True)) == []


def polygon(coordinates):
    return {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"group": "a"},
                "geometry": {"type": "Polygon", "coordinates": [coordinates]},
            }
        ],
    }


def test_geometry_diagnostics_and_repairs_preserve_attributes():
    source = polygon([[0, 0], [2, 2], [0, 2], [2, 0], [0, 0]])
    before = features(terrio.check_geometry(source))[0]
    assert before["properties"]["is_valid"] is False
    assert before["properties"]["valid_reason"] != "Valid Geometry"
    repaired = terrio.make_valid(source)
    after = features(terrio.check_geometry(repaired))[0]
    assert after["properties"]["is_valid"] is True
    assert after["properties"]["group"] == "a"
    assert before["geometry"] == source["features"][0]["geometry"]


def test_buffer_and_grouped_dissolve():
    points = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"group": group},
                "geometry": {"type": "Point", "coordinates": [x, 0]},
            }
            for x, group in [(0, "a"), (1, "a"), (5, "b")]
        ],
    }
    buffered = terrio.buffer(points, 1, quadrant_segments=4)
    assert len(features(buffered)) == 3
    assert len(features(terrio.dissolve(buffered, fields=["group"]))) == 2
    assert all(f["properties"]["is_valid"] for f in features(terrio.check_geometry(buffered)))
    with pytest.raises(ValueError):
        terrio.buffer(points, 1, quadrant_segments=0)


def test_centroid_vertices_and_clean():
    square = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"name": "box"},
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[0, 0], [4, 0], [4, 2], [0, 2], [0, 0]]],
                },
            }
        ],
    }
    c = features(terrio.centroid(square))
    assert len(c) == 1
    assert c[0]["properties"]["name"] == "box"
    assert c[0]["geometry"] == {"type": "Point", "coordinates": [2.0, 1.0]}

    verts = features(terrio.vertices(square))
    assert len(verts) == 5
    assert verts[0]["properties"]["vertex_index"] == 0
    assert verts[0]["geometry"]["type"] == "Point"

    dirty = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"id": 1},
                "geometry": {
                    "type": "LineString",
                    "coordinates": [[0.01, 0.0], [0.02, 0.0], [1.0, 0.0]],
                },
            }
        ],
    }
    cleaned = features(terrio.clean(dirty, snap_grid=0.1))
    assert len(cleaned) == 1
    assert cleaned[0]["geometry"]["coordinates"] == [[0.0, 0.0], [1.0, 0.0]]
    with pytest.raises(ValueError):
        terrio.clean(dirty, snap_grid=-1.0)


def test_overlay_operations():
    a = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"name": "left"},
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]],
                },
            }
        ],
    }
    b = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"zone": "right"},
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[1, 0], [3, 0], [3, 2], [1, 2], [1, 0]]],
                },
            }
        ],
    }
    inter = features(terrio.overlay(a, b))
    assert len(inter) == 1
    assert inter[0]["properties"]["a_name"] == "left"
    assert inter[0]["properties"]["b_zone"] == "right"

    diff = features(terrio.overlay(a, b, "difference"))
    assert len(diff) == 1
    assert diff[0]["properties"]["a_name"] == "left"
    assert diff[0]["properties"]["b_zone"] is None

    sym = features(terrio.overlay(a, b, "symmetric_difference"))
    assert len(sym) == 2

    union = features(terrio.overlay(a, b, "union"))
    assert len(union) == 3

    with pytest.raises(ValueError):
        terrio.overlay(a, b, "unknown")


def test_overlay_multilayer_right_error_names_overlay_layer(tmp_path):
    a = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"name": "left"},
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]],
                },
            }
        ],
    }
    gpkg = str(tmp_path / "two.gpkg")
    l1 = terrio.Layer.from_geojson(a, name="first", crs="EPSG:4326")
    l2 = terrio.Layer.from_geojson(a, name="second", crs="EPSG:4326")
    terrio.write_vector([l1, l2], gpkg)
    with pytest.raises(ValueError, match="overlay_layer="):
        terrio.overlay(a, gpkg)


def test_sample_points_across_bands_and_options():
    arr = np.array(
        [[[10.125, 20.5], [30.75, 40.0]], [[100.0, 200.0], [300.0, 400.0]]],
        dtype=np.float32,
    )
    raster = terrio.Raster.from_array(arr, (0.0, 1.0, 0.0, 2.0, 0.0, -1.0), crs="EPSG:4326")
    pts = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {"site": "nw"},
                "geometry": {"type": "Point", "coordinates": [0.5, 1.5]},
            },
            {
                "type": "Feature",
                "properties": {"site": "se"},
                "geometry": {"type": "Point", "coordinates": [1.5, 0.5]},
            },
        ],
    }
    default_out = features(terrio.sample(pts, raster))
    assert default_out[0]["properties"]["raster1_b1"] == pytest.approx(10.125)
    assert "raster1_b2" not in default_out[0]["properties"]

    multi_out = terrio.sample(
        pts,
        [raster],
        bands=[1, 2],
        prefixes=["dem"],
        dst_srs="EPSG:3857",
        decimal_places=1,
    )
    assert multi_out.crs is not None
    assert "3857" in multi_out.crs
    rows = features(multi_out)
    assert rows[0]["properties"]["dem_b1"] == pytest.approx(10.1)
    assert rows[0]["properties"]["dem_b2"] == pytest.approx(100.0)
    assert rows[1]["properties"]["dem_b1"] == pytest.approx(40.0)
    assert rows[1]["properties"]["dem_b2"] == pytest.approx(400.0)

    with pytest.raises(ValueError):
        terrio.sample(pts, [])
    with pytest.raises(ValueError):
        terrio.sample(pts, raster, prefixes=["a", "b"])
    with pytest.raises(ValueError):
        terrio.sample(pts, raster, prefixes=[" "])
    with pytest.raises(ValueError):
        terrio.sample(pts, raster, decimal_places=-1)
    with pytest.raises(ValueError):
        terrio.sample(pts, raster, decimal_places=16)
    with pytest.raises(ValueError):
        terrio.sample(pts, raster, bands=[0])
    with pytest.raises(ValueError):
        terrio.sample(pts, raster, bands=[-1])


def test_list_types_preserved_across_new_vector_ops(tmp_path):
    geojson_path = tmp_path / "lists.geojson"
    geojson_path.write_text(
        '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"ints":[1,2]},'
        '"geometry":{"type":"Polygon","coordinates":[[[0,0],[2,0],[2,2],[0,2],[0,0]]]}}]}'
    )
    src = terrio.open_vector(str(geojson_path)).layers[0]
    assert src.list_types == {"ints": "IntegerList"}
    assert terrio.centroid(src).list_types == {"ints": "IntegerList"}
    assert terrio.vertices(src).list_types == {"ints": "IntegerList"}
    assert terrio.clean(src).list_types == {"ints": "IntegerList"}
    assert terrio.buffer(src, 0.1, quadrant_segments=4).list_types == {"ints": "IntegerList"}
    assert terrio.dissolve(src).list_types == {}
    assert terrio.overlay(src, src).list_types == {
        "a_ints": "IntegerList",
        "b_ints": "IntegerList",
    }
    arr = np.array([[10.0, 20.0], [30.0, 40.0]], dtype=np.float32)
    raster = terrio.Raster.from_array(arr, (0.0, 1.0, 0.0, 2.0, 0.0, -1.0), crs="EPSG:4326")
    assert terrio.sample(terrio.centroid(src), raster).list_types == {"ints": "IntegerList"}


def test_sample_lazy_paths_open_rasters_and_per_band_nodata(tmp_path):
    """Sample file paths, lazy Raster handles and per-band VRT nodata."""
    b1_path = tmp_path / "b1.tif"
    b2_path = tmp_path / "b2.tif"
    r1 = terrio.Raster.from_array(
        np.array([[0.0, 12.5], [0.0, 25.0]], dtype=np.float32),
        (0.0, 1.0, 0.0, 2.0, 0.0, -1.0),
        crs="EPSG:4326",
        nodata=0.0,
    )
    r2 = terrio.Raster.from_array(
        np.array([[0.0, -1.0], [50.0, -1.0]], dtype=np.float32),
        (0.0, 1.0, 0.0, 2.0, 0.0, -1.0),
        crs="EPSG:4326",
        nodata=-1.0,
    )
    terrio.write_raster(r1, str(b1_path))
    terrio.write_raster(r2, str(b2_path))

    vrt_path = tmp_path / "stack.vrt"
    vrt_path.write_text(
        '<VRTDataset rasterXSize="2" rasterYSize="2">'
        "<SRS>EPSG:4326</SRS>"
        "<GeoTransform>0, 1, 0, 2, 0, -1</GeoTransform>"
        '<VRTRasterBand dataType="Float32" band="1"><NoDataValue>0</NoDataValue>'
        f'<SimpleSource><SourceFilename relativeToVRT="0">{b1_path}</SourceFilename>'
        "<SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>"
        '<VRTRasterBand dataType="Float32" band="2"><NoDataValue>-1</NoDataValue>'
        f'<SimpleSource><SourceFilename relativeToVRT="0">{b2_path}</SourceFilename>'
        "<SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>"
        "</VRTDataset>"
    )

    pts = {
        "type": "FeatureCollection",
        "crs": {"type": "name", "properties": {"name": "EPSG:4326"}},
        "features": [
            {
                "type": "Feature",
                "properties": {},
                "geometry": {"type": "Point", "coordinates": [0.5, 1.5]},
            },
            {
                "type": "Feature",
                "properties": {},
                "geometry": {"type": "Point", "coordinates": [1.5, 1.5]},
            },
            {
                "type": "Feature",
                "properties": {},
                "geometry": {"type": "Point", "coordinates": [0.5, 0.5]},
            },
        ],
    }

    by_path = features(terrio.sample(pts, str(vrt_path), bands=[1, 2], prefixes=["s"]))
    lazy_handle = terrio.open_raster(str(vrt_path), lazy=True)
    by_handle = features(terrio.sample(pts, lazy_handle, bands=[1, 2], prefixes=["s"]))
    assert by_path == by_handle
    # (0, 0): band 1 = 0.0 (nodata -> None), band 2 = 0.0 (valid -> 0.0)
    assert by_path[0]["properties"] == {"s_b1": None, "s_b2": pytest.approx(0.0)}
    # (1, 0): band 1 = 12.5 (valid), band 2 = -1.0 (nodata -> None)
    assert by_path[1]["properties"] == {"s_b1": pytest.approx(12.5), "s_b2": None}
    # (0, 1): band 1 = 0.0 (nodata -> None), band 2 = 50.0 (valid)
    assert by_path[2]["properties"] == {"s_b1": None, "s_b2": pytest.approx(50.0)}
