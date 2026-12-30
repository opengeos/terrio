"""Tests on small data made in the tests, that always run."""

import json

import numpy as np
import pytest

import terrio

TRANSFORM = (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0)

POLYGONS = {
    "type": "FeatureCollection",
    "features": [
        {
            "type": "Feature",
            "properties": {"name": "west", "value": 3, "area": 1.5},
            "geometry": {
                "type": "Polygon",
                "coordinates": [[[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]]],
            },
        },
        {
            "type": "Feature",
            "properties": {"name": "east", "value": 7, "area": None},
            "geometry": {
                "type": "Polygon",
                "coordinates": [[[20, 0], [30, 0], [30, 10], [20, 10], [20, 0]]],
            },
        },
    ],
}


def make_raster(dtype="int16", bands=2):
    nodata = 127 if dtype.startswith("u") else -1
    data = np.arange(bands * 6 * 8, dtype=dtype).reshape(bands, 6, 8)
    return data, terrio.Raster.from_array(data, TRANSFORM, crs="EPSG:32610", nodata=nodata)


def test_version():
    assert isinstance(terrio.__version__, str)


@pytest.mark.parametrize(
    "dtype", ["uint8", "int8", "uint16", "int16", "uint32", "int32", "int64", "float32", "float64"]
)
def test_from_array_properties(dtype):
    data, r = make_raster(dtype)
    assert (r.count, r.height, r.width) == (2, 6, 8)
    assert r.shape == data.shape
    assert r.dtype == dtype
    assert r.nodata == (127 if dtype.startswith("u") else -1)
    assert r.crs == "EPSG:32610"
    assert "UTM zone 10N" in r.crs_wkt
    assert r.transform == TRANSFORM
    assert r.res == (30.0, 30.0)
    assert r.bounds == (500000.0, 4100000.0 - 6 * 30, 500000.0 + 8 * 30, 4100000.0)
    assert not r.is_lazy
    out = r.read()
    assert out.dtype == np.dtype(dtype)
    np.testing.assert_array_equal(out, data)
    np.testing.assert_array_equal(np.asarray(r), data)


def test_read_bands_and_windows():
    data, r = make_raster()
    np.testing.assert_array_equal(r.read(2), data[1])
    np.testing.assert_array_equal(r.read([2, 1]), data[[1, 0]])
    np.testing.assert_array_equal(r.read(1, window=(2, 1, 3, 4)), data[0, 1:5, 2:5])
    with pytest.raises(terrio.InvalidArgumentError):
        r.read(3)
    with pytest.raises(ValueError):
        r.read(window=(6, 0, 4, 1))
    with pytest.raises(terrio.InvalidArgumentError):
        r.read(overview=0)


def test_from_array_2d_and_bool():
    r = terrio.Raster.from_array(np.ones((3, 4), dtype=bool), TRANSFORM)
    assert r.count == 1
    assert r.dtype == "uint8"
    assert r.crs is None
    assert r.nodata is None
    assert r.read(1).sum() == 12


@pytest.mark.parametrize(
    "view",
    [
        lambda a: a[:, ::-1, ::2],
        lambda a: np.asfortranarray(a),
        lambda a: a.transpose(0, 2, 1),
    ],
    ids=["reversed_strided", "fortran", "transposed"],
)
@pytest.mark.parametrize("dtype", ["float32", "int16", "uint64"])
def test_from_array_non_contiguous(view, dtype):
    a = np.arange(2 * 6 * 8, dtype=dtype).reshape(2, 6, 8)
    v = view(a)
    out = terrio.Raster.from_array(v, (0, 1, 0, 0, 0, -1)).read()
    assert out.dtype == v.dtype
    np.testing.assert_array_equal(out, np.ascontiguousarray(v))


def test_from_array_rejects_bad_input():
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.Raster.from_array(np.zeros(5), TRANSFORM)
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.Raster.from_array(np.zeros((2, 2)), (0, 1, 2, 0, 0.5, 1))
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.Raster.from_array(np.zeros((2, 2), dtype="U1"), TRANSFORM)
    with pytest.raises(terrio.CRSError):
        terrio.Raster.from_array(np.zeros((2, 2)), TRANSFORM, crs="not a crs")


@pytest.mark.parametrize("ext", ["tif", "asc"])
def test_write_and_reopen(tmp_path, ext):
    data, r = make_raster("float32", bands=1 if ext == "asc" else 2)
    path = tmp_path / f"out.{ext}"
    r.write(str(path))
    back = terrio.open(str(path))
    assert isinstance(back, terrio.Raster)
    np.testing.assert_allclose(back.read(), data)
    assert back.transform == pytest.approx(TRANSFORM)


def test_write_compressed_tiled_and_lazy(tmp_path):
    data, r = make_raster("uint16")
    path = tmp_path / "tiled.tif"
    terrio.write_raster(r, str(path), compress="DEFLATE", tile_size=16)
    lazy = terrio.open_raster(str(path), lazy=True)
    assert lazy.is_lazy
    assert lazy.nodata == 127
    np.testing.assert_array_equal(lazy.read(2, window=(1, 1, 3, 2)), data[1, 1:3, 1:4])
    assert "lazy" in repr(lazy)


def test_bytes_round_trip():
    data, r = make_raster("int32")
    tif = r.to_bytes("x.tif")
    assert tif[:4] in (b"II*\x00", b"MM\x00*")
    back = terrio.open_bytes(tif, "x.tif")
    np.testing.assert_array_equal(back.read(), data)
    lazy = terrio.open_bytes(tif, "x.tif", lazy=True)
    assert lazy.is_lazy
    np.testing.assert_array_equal(lazy.read(1, window=(0, 0, 2, 2)), data[0, :2, :2])


def test_vector_from_geojson_and_back():
    layer = terrio.Layer.from_geojson(POLYGONS, name="squares")
    assert layer.name == "squares"
    assert len(layer) == 2
    assert layer.crs == "EPSG:4326"
    assert layer.geometry_type == "Polygon"
    assert layer.fields == {"name": "Text", "value": "Integer", "area": "Float"}
    assert layer.bounds == (0, 0, 30, 10)
    cols = layer.columns()
    assert cols["name"] == ["west", "east"]
    assert cols["area"] == [1.5, None]
    fc = layer.to_geojson()
    assert fc["type"] == "FeatureCollection"
    assert [f["properties"]["value"] for f in fc["features"]] == [3, 7]
    assert layer.__geo_interface__["type"] == "FeatureCollection"
    wkb = layer.to_wkb()
    assert len(wkb) == 2 and all(isinstance(w, bytes) for w in wkb)
    # From a JSON string too.
    assert len(terrio.Layer.from_geojson(json.dumps(POLYGONS))) == 2
    layer.name = "renamed"
    assert layer.name == "renamed"


@pytest.mark.parametrize("ext", ["geojson", "fgb", "gpkg", "kml"])
def test_write_vector_formats(tmp_path, ext):
    path = tmp_path / f"squares.{ext}"
    terrio.write_vector(POLYGONS, str(path))
    ds = terrio.open_vector(str(path))
    assert isinstance(ds, terrio.VectorDataset)
    layer = ds[0]
    assert len(layer) == 2
    assert layer.name == "squares"
    assert terrio.list_layers(str(path)) == ["squares"]


@pytest.mark.parametrize("ext", ["gpkg", "fgb"])
def test_write_vector_of_a_dataset_or_layer_reads_back_the_same(tmp_path, ext):
    """A layer, a dataset of one layer and a list of one layer write the same.

    Writing leaves the source as it was.
    """
    src = tmp_path / f"squares.{ext}"
    terrio.write_vector(POLYGONS, str(src))
    ds = terrio.open_vector(str(src))
    before = ds[0].to_geojson()
    for name, data in (("dataset", ds), ("layer", ds[0]), ("list", [ds[0]])):
        out = tmp_path / f"{name}.{ext}"
        terrio.write_vector(data, str(out))
        back = terrio.open_vector(str(out))
        assert back[0].to_geojson() == before
    assert ds[0].to_geojson() == before


def test_write_vector_warnings_are_issued_after_the_layer_is_released(tmp_path):
    """A warning handler may change the layer being written, as when the layer was copied first."""
    import warnings

    layer = terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"geom": "a"},
                    "geometry": {"type": "Point", "coordinates": [1, 2]},
                }
            ],
        },
        name="points",
    )
    seen = []

    def show(message, *args, **kwargs):
        seen.append(str(message))
        layer.name = "renamed"

    with warnings.catch_warnings():
        warnings.simplefilter("always")
        warnings.showwarning = show
        terrio.write_vector(layer, str(tmp_path / "out.gpkg"))
    assert seen, "writing the field named as the geometry column warns"
    assert layer.name == "renamed"


def test_vector_dataset_access(tmp_path):
    a = terrio.Layer.from_geojson(POLYGONS, name="a")
    b = terrio.Layer.from_geojson(POLYGONS, name="b")
    path = tmp_path / "two.gpkg"
    terrio.write_vector([a, b], str(path))
    ds = terrio.open_vector(str(path))
    assert ds.layer_names == ["a", "b"]
    assert ds.driver == "GPKG"
    assert len(ds) == 2
    assert ds["b"].name == "b"
    assert ds[-1].name == "b"
    assert [layer.name for layer in ds] == ["a", "b"]
    assert [layer.name for layer in ds.layers] == ["a", "b"]
    with pytest.raises(KeyError):
        ds["c"]
    with pytest.raises(IndexError):
        ds[2]
    only_b = terrio.open_vector(str(path), layers=["b"])
    assert only_b.layer_names == ["b"]
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.write_vector(ds, str(tmp_path / "two.geojson"))


def test_layer_bytes_and_to_crs():
    layer = terrio.Layer.from_geojson(POLYGONS, name="squares")
    fgb = layer.to_bytes("squares.fgb")
    back = terrio.open_bytes(fgb, "squares.fgb")
    assert len(back[0]) == 2
    projected = layer.to_crs("EPSG:3857")
    assert projected.crs == "EPSG:3857"
    assert projected.bounds[2] == pytest.approx(30 * 20037508.342789244 / 180)


def test_convert_with_filters(tmp_path):
    src = tmp_path / "squares.geojson"
    terrio.write_vector(POLYGONS, str(src))
    dst = tmp_path / "east.gpkg"
    terrio.convert(str(src), str(dst), where="value > 5", select=["name"], t_srs="EPSG:32631")
    layer = terrio.open_vector(str(dst))[0]
    assert len(layer) == 1
    assert layer.fields == {"name": "Text"}
    assert layer.crs == "EPSG:32631"
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.convert(str(src), str(tmp_path / "x.fgb"), nlt="NOT_A_TYPE")


def test_nlt_none_drops_the_geometry(tmp_path):
    """nlt="NONE" drops the geometry, as ogr2ogr -nlt NONE, in convert and sql."""
    src = tmp_path / "squares.parquet"
    terrio.write_vector(POLYGONS, str(src))
    dst = tmp_path / "east.csv"
    terrio.convert(str(src), str(dst), where="value > 5", select=["name"], nlt="NONE")
    assert dst.read_text() == "name\neast\n"
    query = "SELECT name FROM squares WHERE value > 5"
    table = terrio.sql(str(src), query, nlt="NONE")
    assert table.to_geojson()["features"][0]["geometry"] is None
    assert table.crs is None
    # As in GDAL's OGR SQL, the geometry the query does not name is kept without nlt.
    kept = terrio.sql(str(src), query)
    assert kept.to_geojson()["features"][0]["geometry"]["type"] == "Polygon"
    assert terrio.sql(POLYGONS, "SELECT name FROM layer", nlt="NONE").crs is None


def test_convert_raster_window(tmp_path):
    data, r = make_raster("uint8")
    src = tmp_path / "src.tif"
    r.write(str(src))
    dst = tmp_path / "win.tif"
    terrio.convert(str(src), str(dst), srcwin=(2, 1, 4, 3))
    np.testing.assert_array_equal(terrio.open_raster(str(dst)).read(), data[:, 1:4, 2:6])
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.convert(str(src), str(tmp_path / "x.tif"), where="a = 1")


def test_rasterize_and_polygonize(tmp_path):
    layer = terrio.Layer.from_geojson(POLYGONS, name="squares", crs="EPSG:32610")
    r = terrio.rasterize(layer, attribute="value", tr=(1, 1), ot="Byte")
    # As gdal_rasterize -tr 1 1 makes it.
    assert (r.width, r.height) == (31, 11)
    a = r.read(1)
    assert a.dtype == np.uint8
    assert (a == 3).sum() == (a == 7).sum() > 0
    out = tmp_path / "burned.tif"
    terrio.rasterize(layer, str(out), burn=1, ts=(15, 5), nodata=255)
    written = terrio.open_raster(str(out))
    assert written.nodata == 255
    values = written.read(1)
    assert set(np.unique(values)) == {1, 255}
    assert 0 < np.count_nonzero(values != 255) < 75
    polys = terrio.polygonize(r, field="v")
    assert polys.geometry_type == "Polygon"
    assert sorted(polys.columns()["v"]) == [3, 7]
    path = tmp_path / "polys.gpkg"
    terrio.polygonize(r, str(path), connectedness=8)
    assert len(terrio.open_vector(str(path))[0]) == 2
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.rasterize(layer, tr=(1, 1))


def test_info_and_drivers(tmp_path):
    _, r = make_raster()
    path = tmp_path / "i.tif"
    r.write(str(path))
    summary = terrio.info(str(path), stats=True)
    assert summary["size"] == [8, 6]
    assert summary["band_count"] == 2
    assert summary["bands"][0]["statistics"]["min"] == 0
    names = {d["name"] for d in terrio.drivers()}
    assert {"GTiff", "COG", "GPKG", "GeoJSON"} <= names


def test_transform_points():
    xs, ys = terrio.transform_points([0, 180], [0, 0], "EPSG:4326", "EPSG:3857")
    assert xs == pytest.approx([0, 20037508.342789244])
    assert ys == pytest.approx([0, 0], abs=1e-6)
    x, y = terrio.transform_points(np.array([699960.0]), [3900000], "EPSG:32610", "EPSG:4326")
    assert x[0] == pytest.approx(-120.8029, abs=1e-4)
    assert y[0] == pytest.approx(35.2231, abs=1e-4)
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.transform_points([1, 2], [1], "EPSG:4326", "EPSG:3857")


def test_transform_points_with_heights_and_epochs():
    """Heights come back with `zs`; coordinate epochs drive time-dependent transformations."""
    # Heights are kept between 2D CRSs, as GDAL keeps them.
    xs, ys, zs = terrio.transform_points([0], [0], "EPSG:4326", "EPSG:3857", [100.0])
    assert zs[0] == 100.0
    # ITRF2014 coordinates at epoch 2010.0 to GDA2020, a time-dependent transformation: GDAL's
    # result with the source CRS's coordinate epoch set.
    xs, ys, zs = terrio.transform_points(
        [135.0], [-25.0], "EPSG:9000", "EPSG:7844", [0.0], s_coord_epoch=2010.0
    )
    assert xs[0] == pytest.approx(135.0000030617912, abs=1e-11)
    assert ys[0] == pytest.approx(-24.999994698869124, abs=1e-11)
    assert zs[0] == pytest.approx(-0.0015074610710144043, abs=1e-6)
    xs, ys = terrio.transform_points([135.0], [-25.0], "EPSG:9000", "EPSG:7844")
    assert xs[0] == pytest.approx(135.0, abs=1e-11)
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.transform_points([1, 2], [1, 2], "EPSG:4326", "EPSG:3857", [1])


def test_errors():
    with pytest.raises(terrio.NotFoundError) as e:
        terrio.open("does/not/exist.tif")
    assert isinstance(e.value, FileNotFoundError)
    assert isinstance(e.value, OSError)
    assert isinstance(e.value, terrio.TerrioError)
    with pytest.raises(terrio.CRSError) as e:
        terrio.transform_points([0], [0], "EPSG:4326", "nonsense")
    assert isinstance(e.value, ValueError)
    with pytest.raises(terrio.UnsupportedError):
        terrio.open_bytes(b"not a dataset", "x.unknown")


def test_local_open_errors_name_the_path(tmp_path):
    """`open_raster` (eager or lazy) and `validate_cog` name a missing file in their errors, and
    `validate_cog` a directory, which it reads as a file; the exception classes are unchanged."""
    missing = str(tmp_path / "missing.tif")
    directory = tmp_path / "directory.tif"
    directory.mkdir()
    cases = [
        (terrio.open_raster, missing, terrio.NotFoundError),
        (lambda path: terrio.open_raster(path, lazy=True), missing, terrio.NotFoundError),
        (terrio.validate_cog, missing, terrio.NotFoundError),
        (terrio.validate_cog, str(directory), terrio.TerrioIOError),
    ]
    for function, path, error in cases:
        with pytest.raises(terrio.TerrioError) as e:
            function(path)
        assert type(e.value) is error and path in str(e.value), e.value


def test_to_geopandas():
    gpd = pytest.importorskip("geopandas")
    layer = terrio.Layer.from_geojson(POLYGONS, name="squares")
    gdf = layer.to_geopandas()
    assert isinstance(gdf, gpd.GeoDataFrame)
    assert list(gdf["name"]) == ["west", "east"]
    assert gdf.crs.to_epsg() == 4326
    assert gdf.geometry.iloc[0].area == 100
    # And back, keeping the CRS.
    back = terrio.Layer.from_geojson(gdf.to_crs(3857))
    assert back.crs == "EPSG:3857"


def test_translate():
    data, r = make_raster("int16")
    out = terrio.translate(r, srcwin=(2, 1, 4, 3), bands=[2], ot="Float32")
    assert out.dtype == "float32"
    np.testing.assert_array_equal(out.read(1), data[1, 1:4, 2:6].astype("float32"))
    assert out.transform == pytest.approx((500060.0, 30.0, 0.0, 4099970.0, 0.0, -30.0))
    half = terrio.translate(r, outsize=("50%", "50%"), resampling="average")
    assert (half.width, half.height) == (4, 3)
    scaled = terrio.translate(r, scale=(0, 95, 0, 255), ot="Byte", a_nodata="none")
    assert scaled.nodata is None
    assert scaled.read(2).max() == 255


def test_translate_copies_dataset_items_as_gdal_translate(tmp_path):
    """Dataset items are copied as gdal_translate copies them (GDAL 3.13.3), whole or by window."""
    gdal = pytest.importorskip("osgeo.gdal")
    src = tmp_path / "items.tif"
    ds = gdal.GetDriverByName("GTiff").Create(str(src), 16, 16, 2, gdal.GDT_Float32)
    ds.SetGeoTransform(TRANSFORM)
    ds.SetMetadata({"DS_KEY": "ds_value", "NITF_BLOCKA_X": "b", "NODATA_VALUES": "0 0"})
    ds = None
    copy = dict(terrio.translate(str(src)).metadata)
    assert {k: copy[k] for k in ("DS_KEY", "NITF_BLOCKA_X", "NODATA_VALUES")} == {
        "DS_KEY": "ds_value",
        "NITF_BLOCKA_X": "b",
        "NODATA_VALUES": "0 0",
    }
    # A window drops NITF_BLOCKA_*, one band of two NODATA_VALUES.
    window = dict(terrio.translate(str(src), srcwin=(1, 1, 8, 8), bands=[1]).metadata)
    assert window["DS_KEY"] == "ds_value"
    assert "NITF_BLOCKA_X" not in window and "NODATA_VALUES" not in window
    out = tmp_path / "window.tif"
    terrio.translate(str(src), str(out), srcwin=(1, 1, 8, 8), bands=[1])
    assert dict(terrio.open_raster(str(out)).metadata) == window


def test_warp_and_mosaic(tmp_path):
    data, r = make_raster("float32", bands=1)
    geo = terrio.warp(r, t_srs="EPSG:4326")
    assert geo.crs == "EPSG:4326"
    west, south, east, north = geo.bounds
    assert -123.01 < west < east < -122.99 and 37.0 < south < north < 37.1
    out = tmp_path / "w.tif"
    terrio.warp([r], str(out), tr=(15, 15), resampling="bilinear")
    assert terrio.open_raster(str(out)).res == (15, 15)
    # Split in two and mosaic back.
    left = terrio.translate(r, srcwin=(0, 0, 4, 6))
    right = terrio.translate(r, srcwin=(4, 0, 4, 6))
    whole = terrio.mosaic([left, right])
    np.testing.assert_array_equal(whole.read(1), data[0])
    assert whole.transform == pytest.approx(TRANSFORM)
    paths = []
    for name, part in [("l.tif", left), ("r.tif", right)]:
        part.write(str(tmp_path / name))
        paths.append(str(tmp_path / name))
    assert terrio.mosaic(paths, str(tmp_path / "m.vrt")) is None
    np.testing.assert_array_equal(terrio.open_raster(str(tmp_path / "m.vrt")).read(1), data[0])
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.mosaic([left, right], str(tmp_path / "x.vrt"))


def test_a_virtual_mosaic_reads_only_the_headers_of_its_sources(tmp_path):
    """A file cut after its header is enough: its pixels are not read."""
    data = np.random.default_rng(0).integers(0, 255, (1, 512, 512), dtype="uint8")
    paths = [tmp_path / "whole.tif", tmp_path / "cut.tif"]
    for path in paths:
        raster = terrio.Raster.from_array(data, TRANSFORM, crs="EPSG:32610")
        terrio.translate(raster, str(path), format="COG")
    paths[1].write_bytes(paths[1].read_bytes()[:4096])
    with pytest.raises(terrio.TerrioError):
        terrio.open_raster(str(paths[1]))
    assert terrio.mosaic(paths, str(tmp_path / "m.vrt")) is None
    assert (tmp_path / "m.vrt").read_text().count("<SourceFilename") == 2


def test_dem_products(tmp_path):
    """Checks hillshade, slope, aspect and color relief on a tilted plane."""
    cols = np.arange(8, dtype="float32")
    plane = np.tile(cols * 30.0, (6, 1))  # rises 1 m per metre eastward
    r = terrio.Raster.from_array(plane, TRANSFORM, crs="EPSG:32610", nodata=-9999)
    slope = terrio.dem(r, "slope").read(1)
    assert slope.dtype == np.float32
    assert slope[2, 3] == pytest.approx(45.0, abs=1e-4)
    assert slope[0, 0] == -9999
    aspect = terrio.dem(r, "aspect", trigonometric=True).read(1)
    assert aspect[2, 3] == pytest.approx(180.0)
    shade = terrio.dem(r, "hillshade", compute_edges=True, dst=str(tmp_path / "h.tif")).read(1)
    assert shade.dtype == np.uint8 and shade.min() > 0
    colors = tmp_path / "colors.txt"
    colors.write_text("0 0 0 255\n210 255 0 0\n")
    rgb = terrio.dem(r, "color-relief", color_file=str(colors), alpha=True)
    assert rgb.count == 4
    assert tuple(rgb.read()[:, 0, 7]) == (255, 0, 0, 255)
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.dem(r, "slope", multidirectional=True)


@pytest.mark.parametrize(
    ("option", "value", "products"),
    [
        ("z", 2.0, {"hillshade"}),
        ("azimuth", 315.0, {"hillshade"}),
        ("altitude", 45.0, {"hillshade"}),
        ("combined", True, {"hillshade"}),
        ("multidirectional", True, {"hillshade"}),
        ("igor", True, {"hillshade"}),
        ("scale", 1.0, {"hillshade", "slope"}),
        ("percent", True, {"slope"}),
        ("trigonometric", True, {"aspect"}),
        ("zero_for_flat", True, {"aspect"}),
        ("alpha", True, {"color-relief"}),
        ("exact_color_entry", True, {"color-relief"}),
        ("nearest_color_entry", True, {"color-relief"}),
        ("compute_edges", True, {"hillshade", "slope", "aspect", "TRI", "TPI", "roughness"}),
    ],
)
def test_dem_refuses_options_the_product_does_not_use(tmp_path, option, value, products):
    """An option set for a product that ignores it is an error that names it."""
    r = terrio.Raster.from_array(
        np.arange(48, dtype="float32").reshape(6, 8), TRANSFORM, crs="EPSG:32610"
    )
    colors = tmp_path / "colors.txt"
    colors.write_text("0 0 0 255\n50 255 0 0\n")
    for product in ["hillshade", "slope", "aspect", "TRI", "TPI", "roughness", "color-relief"]:
        kwargs = {"color_file": str(colors)} if product == "color-relief" else {}
        if product in products:
            terrio.dem(r, product, **{option: value}, **kwargs)
        else:
            with pytest.raises(terrio.InvalidArgumentError, match=f"{option} applies to"):
                terrio.dem(r, product, **{option: value}, **kwargs)


def test_dem_accepts_default_values_for_every_product(tmp_path):
    """The signature's own defaults may be passed whatever the product."""
    r = terrio.Raster.from_array(
        np.arange(48, dtype="float32").reshape(6, 8), TRANSFORM, crs="EPSG:32610"
    )
    defaults = {"z": 1.0, "azimuth": None, "percent": False, "alpha": False}
    defaults |= {"compute_edges": False, "kernel_version": "3.12"}
    terrio.dem(r, "TPI", **defaults)
    colors = tmp_path / "colors.txt"
    colors.write_text("0 0 0 255\n50 255 0 0\n")
    terrio.dem(r, "color-relief", color_file=str(colors), **defaults)
    with pytest.raises(terrio.InvalidArgumentError, match="kernel_version applies to"):
        terrio.dem(r, "color-relief", color_file=str(colors), kernel_version="3.13")
    for product in ["aspect", "TRI", "TPI", "roughness"]:
        with pytest.raises(terrio.UnsupportedError, match="supports slope and standard hillshade"):
            terrio.dem(r, product, kernel_version="3.13")
    for product in ["hillshade", "slope"]:
        terrio.dem(r, product, kernel_version="3.13")


def test_warp_refuses_unsupported_warp_options():
    """`wo` takes the options terrio has, and refuses the others rather than ignore them."""
    r = terrio.Raster.from_array(np.ones((6, 8), dtype="float32"), TRANSFORM, crs="EPSG:32610")
    terrio.warp(r, wo={"source_extra": "2", "SAMPLE_STEPS": "all"})
    for wo, message in [
        ({"NUM_THREADS": "2"}, "unsupported warp option 'NUM_THREADS'"),
        ({"SAMPLE_STEPS": "21"}, "SAMPLE_STEPS must be ALL"),
        ({"CUTLINE_ALL_TOUCHED": "maybe"}, "CUTLINE_ALL_TOUCHED must be YES or NO"),
        (
            {"CUTLINE_ALL_TOUCHED": "YES", "cutline_all_touched": "NO"},
            "duplicate warp option 'CUTLINE_ALL_TOUCHED'",
        ),
        ({"SOURCE_EXTRA": "3", "source_extra": "7"}, "duplicate warp option 'SOURCE_EXTRA'"),
    ]:
        with pytest.raises(terrio.InvalidArgumentError, match=message):
            terrio.warp(r, wo=wo)


def test_warp_refuses_transformer_options_it_does_not_read():
    """An unknown key of `to` is an error, like one of `wo`, not a lost safeguard."""
    r = terrio.Raster.from_array(
        np.ones((6, 8), dtype="float32"), (0.0, 30.0, 0.0, 180.0, 0.0, -30.0), crs="EPSG:32610"
    )
    for name in ["COORDINATE_OPERATION", "NOT_AN_OPTION", "ONLYBEST"]:
        with pytest.raises(
            terrio.InvalidArgumentError, match=f"unsupported transformer option '{name}'"
        ):
            terrio.warp(r, t_srs="EPSG:4326", to={name: "YES"})
    for to in [{"only_best": "YES"}, {"ALLOW_BALLPARK": "NO"}, {"RPC_HEIGHT": "10"}, {}]:
        assert terrio.warp(r, t_srs="EPSG:4326", to=to).read(1).size


def test_warp_option_cutline_all_touched_is_the_keyword():
    """`wo={"CUTLINE_ALL_TOUCHED": ...}` sets what `cutline_all_touched` does."""
    r = terrio.Raster.from_array(
        np.ones((6, 8), dtype="float32"), (0.0, 30.0, 0.0, 180.0, 0.0, -30.0), crs="EPSG:32610"
    )
    # Touches the pixels around the 2 x 2 whose centres it covers.
    cutline = "POLYGON ((55 55, 125 55, 125 125, 55 125, 55 55))"
    centres, touched = (
        terrio.warp(r, cutline=cutline, dstnodata=0, cutline_all_touched=v).read(1)
        for v in (False, True)
    )
    assert touched.sum() > centres.sum()
    for value, expected in [("YES", touched), ("NO", centres)]:
        got = terrio.warp(r, cutline=cutline, dstnodata=0, wo={"CUTLINE_ALL_TOUCHED": value})
        np.testing.assert_array_equal(got.read(1), expected)
    with pytest.raises(terrio.InvalidArgumentError, match="contradict"):
        terrio.warp(r, cutline=cutline, cutline_all_touched=True, wo={"CUTLINE_ALL_TOUCHED": "NO"})


def test_rio_reproject_still_ignores_other_warp_options():
    """`terrio.rio` follows rasterio, which takes any warp option."""
    from terrio.rio.warp import _warp_extras

    options = {"NUM_THREADS": 2, "SAMPLE_STEPS": 21, "source_extra": 3}
    assert _warp_extras(options) == {"SOURCE_EXTRA": "3"}
    assert _warp_extras({"sample_steps": "all"}) == {"SAMPLE_STEPS": "ALL"}


def test_dem_path_to_path_matches_in_memory(tmp_path):
    """A DEM path to an output path gives the values of the in-memory computation, and is
    returned opened lazily from the output."""
    rows, cols = np.mgrid[0:60, 0:45]
    dem = ((rows * 7 + cols * 13) % 37 + rows * 2.5).astype("float32")
    dem[0, 0] = dem[20, 30] = -9999
    src = tmp_path / "dem.tif"
    terrio.Raster.from_array(dem, TRANSFORM, crs="EPSG:32610", nodata=-9999).write(str(src))
    colors = tmp_path / "colors.txt"
    colors.write_text("0% 0 0 255\n50 0 255 0 200\n100% 255 0 0\nnv 1 2 3 0\n")
    cases = [
        ("hillshade", {"multidirectional": True, "compute_edges": True}),
        ("slope", {"compute_edges": True}),
        ("color-relief", {"color_file": str(colors), "alpha": True}),
    ]
    for processing, kwargs in cases:
        whole = terrio.dem(terrio.open_raster(str(src)), processing, **kwargs)
        for budget in [None, 0.001]:
            out = tmp_path / f"{processing}.tif"
            r = terrio.dem(str(src), processing, dst=str(out), max_memory_mib=budget, **kwargs)
            assert r.is_lazy
            np.testing.assert_array_equal(r.read(), whole.read())
            assert r.nodata == whole.nodata and r.count == whole.count
            assert r.crs == whole.crs
            assert r.transform == whole.transform
    # A pathlib.Path source takes the same path to path route, and so the budget.
    r = terrio.dem(src, "slope", dst=str(tmp_path / "path.tif"), max_memory_mib=0.001)
    assert r.is_lazy
    np.testing.assert_array_equal(
        r.read(), terrio.dem(terrio.open_raster(str(src)), "slope").read()
    )
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.dem(str(src), "slope", max_memory_mib=10)
    with pytest.raises(terrio.InvalidArgumentError, match="VRT output"):
        terrio.dem(
            str(src),
            "color-relief",
            color_file=str(colors),
            dst=str(tmp_path / "x.vrt"),
            max_memory_mib=10,
        )
    # An output that is also the input is read whole: a budget cannot apply.
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.dem(str(src), "slope", dst=str(src), max_memory_mib=10)


def test_calc_numpy_typing():
    """Checks that calc follows NumPy's typing rules, as gdal_calc.py does."""
    a = np.array([[200, 3], [0, 100]], dtype="uint8")
    b = np.array([[100, 7], [5, 0]], dtype="uint8")
    ra = terrio.Raster.from_array(a, TRANSFORM, crs="EPSG:32610", nodata=0)
    rb = terrio.Raster.from_array(b, TRANSFORM, crs="EPSG:32610", nodata=0)
    out = terrio.calc("A + B", A=ra, B=rb)
    assert out.read(1).dtype == np.uint8
    assert out.nodata == 255
    np.testing.assert_array_equal(out.read(1), [[44, 10], [255, 255]])
    ndvi = terrio.calc(
        "(B.astype(float32) - A) / (B.astype(float32) + A)", A=ra, B=rb, type="Float32", nodata=-1
    )
    np.testing.assert_allclose(ndvi.read(1), [[-1 / 3, 0.4], [-1, -1]], rtol=1e-6)
    two = terrio.calc(["A", "where(B > 4, 1, 0)"], A=ra, B=rb, hide_nodata=True)
    assert two.count == 2 and two.nodata is None
    np.testing.assert_array_equal(two.read(2), [[1, 1], [1, 0]])
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.calc("A + C", A=ra)


def test_proximity_and_sieve():
    """Checks distances to target pixels and the merging of small areas."""
    data = np.zeros((5, 5), dtype="uint8")
    data[2, 2] = 1
    r = terrio.Raster.from_array(data, TRANSFORM, crs="EPSG:32610")
    dist = terrio.proximity(r).read(1)
    assert dist[2, 4] == 2.0 and dist[2, 2] == 0.0
    geo = terrio.proximity(r, distunits="GEO", maxdist=45, nodata=-1).read(1)
    assert geo[2, 3] == 30.0 and geo[0, 0] == -1
    sieved = terrio.sieve(r, threshold=2).read(1)
    assert sieved[2, 2] == 0
    assert terrio.sieve(r, threshold=1).read(1)[2, 2] == 1


def test_proximity_geo_non_square_pixels():
    """GEO proximity on non-square pixels returns exact Euclidean distances and honors maxdist."""
    dx, dy = 10.0, 20.0
    data = np.zeros((1, 5, 5), dtype=np.uint8)
    data[0, 2, 2] = 1
    r = terrio.Raster.from_array(data, (0.0, dx, 0.0, 100.0, 0.0, -dy), crs="EPSG:32633")

    got = terrio.proximity(r, values=[1], distunits="GEO").read(1)
    rows, cols = np.mgrid[0:5, 0:5]
    want = np.hypot((rows - 2) * dy, (cols - 2) * dx).astype(np.float32)
    np.testing.assert_allclose(got, want, rtol=1e-6, atol=0)

    clipped = terrio.proximity(r, values=[1], distunits="GEO", maxdist=15.0, nodata=-1.0).read(1)
    assert clipped[2, 2] == 0.0
    assert clipped[2, 3] == 10.0
    assert clipped[3, 2] == -1.0

    px = terrio.proximity(r, values=[1], distunits="PIXEL").read(1)
    assert px[3, 2] == 1.0 and px[2, 3] == 1.0


def test_sql_expressions_distinct_summary():
    src = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "geometry": {"type": "Point", "coordinates": [0, 0]},
                "properties": {"v": value},
            }
            for value in [2, 2, None]
        ],
    }
    result = terrio.sql(src, "SELECT v*2 AS doubled FROM layer")
    assert result.to_geojson()["features"][0]["properties"]["doubled"] == 4
    summary = terrio.sql(src, "SELECT COUNT(*) AS n, SUM(v) AS total FROM layer")
    feature = summary.to_geojson()["features"][0]
    assert feature["properties"] == {"n": 3, "total": 4}
    assert feature["geometry"] is None
    assert len(terrio.sql(src, "SELECT DISTINCT v FROM layer")) == 2
    for statement in [
        "SELECT v,v AS v FROM layer",
        "SELECT v AS n,COUNT(*) AS n FROM layer GROUP BY v",
    ]:
        with pytest.raises(ValueError, match="duplicate output field"):
            terrio.sql(src, statement)
    grouped = terrio.sql(
        src, "SELECT v, COUNT(*) AS n, SUM(v) AS total FROM layer GROUP BY v ORDER BY v"
    ).to_geojson()["features"]
    assert [f["properties"] for f in grouped] == [
        {"v": None, "n": 1, "total": None},
        {"v": 2, "n": 2, "total": 4},
    ]
    assert all(f["geometry"] is None for f in grouped)
    spatial = terrio.sql(
        src,
        "SELECT ST_Centroid(ST_Buffer(geometry,1)) AS shape, "
        "ST_Area(geometry) AS area FROM layer LIMIT 1",
    ).to_geojson()["features"][0]
    assert spatial["properties"] == {"area": 0.0}
    assert spatial["geometry"]["type"] == "Point"
    assert spatial["geometry"]["coordinates"] == pytest.approx([0, 0], abs=1e-12)


@pytest.mark.parametrize("center", [False, True])
@pytest.mark.parametrize("step", [1.0, 2.0])
def test_geolocation_arrays_match_gdal(gdal, tmp_path, center, step):
    """Center offsets are measured in array steps, including subsampled arrays."""
    values = np.arange(48, dtype="float64").reshape(6, 8)
    source = terrio.Raster.from_array(values, (0, 1, 0, 6, 0, -1))
    lon = np.array([[10, 12, 14], [10.1, 12.1, 14.1], [10.2, 12.2, 14.2]], dtype="float64")
    lat = np.array([[50, 50.1, 50.2], [48, 48.1, 48.2], [46, 46.1, 46.2]], dtype="float64")
    geo = {"pixel_step": step, "line_step": step, "pixel_center": center, "x_band": 2, "y_band": 2}
    paths = []
    for name, data in [
        ("source", values),
        ("lon", np.stack([np.zeros_like(lon), lon])),
        ("lat", np.stack([np.zeros_like(lat), lat])),
    ]:
        path = str(tmp_path / f"{name}.tif")
        terrio.Raster.from_array(data, (0, 1, 0, data.shape[-2], 0, -1)).write(path)
        paths.append(path)
    ref_source = gdal.Open(paths[0])
    from osgeo import osr

    srs = osr.SpatialReference()
    srs.ImportFromEPSG(4326)
    ref_source.SetMetadata(
        {
            "SRS": srs.ExportToWkt(),
            "X_DATASET": paths[1],
            "Y_DATASET": paths[2],
            "X_BAND": "2",
            "Y_BAND": "2",
            "PIXEL_OFFSET": "0",
            "LINE_OFFSET": "0",
            "PIXEL_STEP": str(step),
            "LINE_STEP": str(step),
            "GEOREFERENCING_CONVENTION": "PIXEL_CENTER" if center else "TOP_LEFT_CORNER",
        },
        "GEOLOCATION",
    )
    ref = gdal.Warp(
        "",
        ref_source,
        format="MEM",
        geoloc=True,
        dstSRS="EPSG:4326",
        outputBounds=(10.2, 46.4, 13.8, 49.7),
        width=31,
        height=29,
        dstNodata=-9999,
        errorThreshold=0,
    )
    actual = terrio.warp(
        source,
        geolocation={"x": paths[1], "y": paths[2], **geo},
        te=(10.2, 46.4, 13.8, 49.7),
        ts=(31, 29),
        dstnodata=-9999,
        t_srs="EPSG:4326",
        et=0,
    )
    np.testing.assert_array_equal(actual.read(1), ref.ReadAsArray())


@pytest.mark.parametrize(
    "geometry",
    [
        {"type": "Point", "coordinates": [8.5, 47.4]},
        {"type": "Point", "coordinates": [8.5, 47.4, 123.5]},
        {"type": "LineString", "coordinates": [[0, 0], [2, 3], [5, 1]]},
        {"type": "Polygon", "coordinates": [[[0, 0], [0, 5], [5, 5], [5, 0], [0, 0]]]},
    ],
)
def test_shapefile_zip_bytes(geometry):
    import io
    import zipfile

    source = {
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "geometry": geometry,
                "properties": {"name": "Zürich", "id": 12345678901, "real": 2.5, "flag": True},
            },
            {
                "type": "Feature",
                "geometry": None,
                "properties": {"name": None, "id": None, "real": None, "flag": None},
            },
        ],
    }
    layer = terrio.Layer.from_geojson(source, name="source")
    archive = layer.to_bytes("places.shp.zip")
    with zipfile.ZipFile(io.BytesIO(archive)) as members:
        assert sorted(members.namelist()) == [
            "places.cpg",
            "places.dbf",
            "places.prj",
            "places.shp",
            "places.shx",
        ]
        assert members.read("places.cpg") == b"UTF-8"
    back = terrio.open_bytes(archive, "places.shp.zip")[0]
    assert back.crs == "EPSG:4326"
    assert back.columns() == {
        "name": ["Zürich", None],
        "id": [12345678901, None],
        "real": [2.5, None],
        "flag": [True, None],
    }
    with pytest.raises(terrio.InvalidArgumentError, match="shp.zip"):
        layer.to_bytes("places.shp")
    source["features"][0]["properties"]["name"] = "https://example.org/" + "x" * 254
    with pytest.raises(terrio.UnsupportedError, match="254 UTF-8 bytes"):
        terrio.Layer.from_geojson(source).to_bytes("long.shp.zip")


def test_geojson_utf8_text_uses_shared_parser():
    source = (
        '{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},'
        '"properties":{"name":"Zürich 東京 🌍"}}'
    )
    layer = terrio.Layer.from_geojson(source)
    assert layer.columns()["name"] == ["Zürich 東京 🌍"]


@pytest.mark.parametrize("fmt", [None, "VRT", "vrt", "GTiff", "COG"])
@pytest.mark.parametrize("ext", [".vrt", ".tif"])
def test_mosaic_format_wins_over_the_extension_as_the_cli(tmp_path, fmt, ext):
    """`format` decides a virtual mosaic, else the extension, as `terrio mosaic -f` does."""
    src = tmp_path / "s.tif"
    terrio.translate(
        terrio.Raster.from_array(np.ones((16, 16), "uint8"), TRANSFORM, crs="EPSG:32610"), str(src)
    )
    out = tmp_path / f"out{ext}"
    is_vrt = fmt.upper() == "VRT" if fmt else ext == ".vrt"
    if is_vrt:
        with pytest.raises(terrio.InvalidArgumentError, match="VRT"):
            terrio.mosaic([str(src)], str(out), format=fmt, options={"X": "1"})
        result = terrio.mosaic([str(src)], str(out), format=fmt)
        assert result is None
    else:
        result = terrio.mosaic([str(src)], str(out), format=fmt, options={"COMPRESS": "DEFLATE"})
        assert result is not None
    head = out.read_bytes()[:16]
    assert head.startswith(b"<VRTDataset") == is_vrt
    assert (head[:2] in (b"II", b"MM")) != is_vrt


def test_mosaic_unknown_format_and_in_memory_vrt_errors(tmp_path):
    """Unknown format with `.vrt` errors; in-memory sources error for `format='VRT'`."""
    raster = terrio.Raster.from_array(np.ones((16, 16), "uint8"), TRANSFORM, crs="EPSG:32610")
    src = tmp_path / "s.tif"
    terrio.translate(raster, str(src))
    with pytest.raises(terrio.InvalidArgumentError, match="unknown raster format"):
        terrio.mosaic([str(src)], str(tmp_path / "out.vrt"), format="NOPE")
    with pytest.raises(terrio.InvalidArgumentError, match="virtual mosaic"):
        terrio.mosaic([raster], str(tmp_path / "out.tif"), format="VRT")


def test_mosaic_refuses_virtual_output_over_its_source(tmp_path):
    """A virtual mosaic refuses to overwrite one of its sources, preserving its bytes."""
    src = tmp_path / "s.tif"
    terrio.translate(
        terrio.Raster.from_array(np.ones((16, 16), "uint8"), TRANSFORM, crs="EPSG:32610"), str(src)
    )
    original_tif = src.read_bytes()
    with pytest.raises(terrio.InvalidArgumentError, match="overwrite"):
        terrio.mosaic([str(src)], str(src), format="VRT")
    assert src.read_bytes() == original_tif

    sub = tmp_path / "sub"
    sub.mkdir()
    alias = sub / ".." / "s.tif"
    with pytest.raises(terrio.InvalidArgumentError, match="overwrite"):
        terrio.mosaic([str(src)], str(alias), format="VRT")
    assert src.read_bytes() == original_tif

    vrt = tmp_path / "m.vrt"
    terrio.mosaic([str(src)], str(vrt))
    original_vrt = vrt.read_bytes()
    with pytest.raises(terrio.InvalidArgumentError, match="overwrite"):
        terrio.mosaic([str(vrt)], str(vrt))
    assert vrt.read_bytes() == original_vrt
