"""Shared vector clipping across in-memory data, templates and file inputs."""

import json
import os
import subprocess
import sys

import numpy as np
import pytest

import terrio


def feature(kind, coordinates, name):
    return {
        "type": "Feature",
        "properties": {"name": name},
        "geometry": {"type": kind, "coordinates": coordinates},
    }


def source():
    return {
        "type": "FeatureCollection",
        "features": [
            feature("LineString", [[-1, 1, 0], [3, 1, 40]], "road"),
            feature("Point", [0, 2, 7], "boundary"),
            feature("Point", [5, 5], "outside"),
        ],
    }


def rows(layer):
    return layer.to_geojson()["features"]


@pytest.mark.parametrize(
    "options",
    [
        {"bbox": [0, 0, 2, 2]},
        {"geometry": "POLYGON ((0 0,2 0,2 2,0 2,0 0))"},
        {
            "geometry": json.dumps(
                {"type": "Polygon", "coordinates": [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]]}
            )
        },
    ],
)
def test_bbox_and_geometry_keep_attributes_boundaries_and_interpolated_z(options):
    output = rows(terrio.clip_vector(source(), **options))
    assert [f["properties"]["name"] for f in output] == ["road", "boundary"]
    assert output[0]["geometry"] == {"type": "LineString", "coordinates": [[0, 1, 10], [2, 1, 30]]}
    assert output[1]["geometry"] == {"type": "Point", "coordinates": [0, 2, 7]}


def test_a_template_without_polygons_is_refused():
    # GDAL 3.13.3: "No clipping geometry found"; points are skipped with a warning.
    points = {"type": "FeatureCollection", "features": [feature("Point", [1, 1], "p")]}
    with pytest.warns(UserWarning), pytest.raises(ValueError, match="no clipping geometry found"):
        terrio.clip_vector(source(), like=points)
    square = feature("Polygon", [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]], "keep")
    mask = {"type": "FeatureCollection", "features": [square]}
    with pytest.raises(ValueError, match="no clipping geometry found"):
        terrio.clip_vector(source(), like=mask, like_where="name='none'")


def test_vector_template_filter_and_paths(tmp_path):
    mask = {
        "type": "FeatureCollection",
        "features": [
            feature("Polygon", [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]], "keep"),
            feature("Polygon", [[[4, 4], [6, 4], [6, 6], [4, 6], [4, 4]]], "drop"),
        ],
    }
    expected = rows(terrio.clip_vector(source(), bbox=[0, 0, 2, 2]))
    assert rows(terrio.clip_vector(source(), like=mask, like_where="name='keep'")) == expected
    assert len(rows(terrio.clip_vector(source(), like=mask))) == 3
    assert (
        rows(
            terrio.clip_vector(
                json.dumps(source()), like=json.dumps(mask), like_where="name='keep'"
            )
        )
        == expected
    )
    path = tmp_path / "source.geojson"
    path.write_text(json.dumps(source()))
    template = tmp_path / "mask.geojson"
    template.write_text(json.dumps(mask))
    assert rows(terrio.clip_vector(path, like=template, like_where="name='keep'")) == expected


def test_raster_template_and_lazy_path(tmp_path):
    raster = terrio.Raster.from_array(
        np.zeros((2, 2), dtype="uint8"), [0, 1, 0, 2, 0, -1], crs="EPSG:4326"
    )
    expected = rows(terrio.clip_vector(source(), bbox=[0, 0, 2, 2]))
    assert rows(terrio.clip_vector(source(), like=raster)) == expected
    path = tmp_path / "bounds.tif"
    raster.write(str(path))
    lazy = terrio.open_raster(str(path), lazy=True)
    assert rows(terrio.clip_vector(source(), like=lazy)) == expected
    assert rows(terrio.clip_vector(source(), like=path)) == expected


def test_region_reprojection_preserves_input_coordinates():
    # Transform arithmetic can move the exact upper boundary by a few ULPs.
    # Test coordinate preservation with an interior point; the boundary ambiguity
    # has its own GDAL conformance case.
    src = source()
    src["features"][1]["geometry"]["coordinates"] = [0, 1.5, 7]
    expected = rows(terrio.clip_vector(src, bbox=[0, 0, 2, 2]))
    output = rows(
        terrio.clip_vector(
            src, bbox=[0, 0, 222638.98158654713, 222684.20850554405], crs="EPSG:3857"
        )
    )
    assert [f["properties"] for f in output] == [f["properties"] for f in expected]
    np.testing.assert_allclose(
        output[0]["geometry"]["coordinates"], expected[0]["geometry"]["coordinates"], atol=1e-10
    )
    assert output[1]["geometry"] == expected[1]["geometry"]


@pytest.mark.parametrize(
    "options",
    [
        {},
        {"bbox": [0, 0, 1, 1], "geometry": "POINT (0 0)"},
        {"bbox": [0, 0, 0, 1]},
        {"geometry": "POINT (0 0)"},
        {"bbox": [0, 0, 1, 1], "like_where": "x=1"},
    ],
)
def test_invalid_options_fail(options):
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.clip_vector(source(), **options)


def test_geopackage_raster_template(tmp_path, gdal):
    from osgeo import gdal as api
    from osgeo import osr

    dataset = api.GetDriverByName("MEM").Create("", 64, 64, 1, api.GDT_Byte)
    dataset.SetGeoTransform([0, 2 / 64, 0, 2, 0, -2 / 64])
    crs = osr.SpatialReference()
    crs.ImportFromEPSG(4326)
    dataset.SetProjection(crs.ExportToWkt())
    path = tmp_path / "bounds.gpkg"
    api.Translate(str(path), dataset, format="GPKG").Close()
    expected = rows(terrio.clip_vector(source(), bbox=[0, 0, 2, 2]))
    assert rows(terrio.clip_vector(source(), like=path)) == expected


def test_existing_brace_prefixed_paths_are_not_inline_geojson(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    src = "{source}.geojson"
    mask = "{mask}.geojson"
    (tmp_path / src).write_text(json.dumps(source()))
    (tmp_path / mask).write_text(
        json.dumps({"type": "Polygon", "coordinates": [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]]})
    )
    assert rows(terrio.clip_vector(src, like=mask)) == rows(
        terrio.clip_vector(source(), bbox=[0, 0, 2, 2])
    )


def _near_region_layers():
    """Features inside, across, touching and outside the box (0, 0, 2, 2), and one with none."""
    ring = lambda x0, y0, x1, y1: [[[x0, y0], [x1, y0], [x1, y1], [x0, y1], [x0, y0]]]  # noqa: E731
    cases = {
        "LineString": [
            ([[0.5, 0.5], [1.5, 1.5]], "inside"),
            ([[-1, 1], [3, 1]], "across"),
            ([[2, 2], [4, 4]], "touching a corner"),
            ([[2, -1], [2, 3]], "along the edge"),
            ([[3, 3], [5, 5]], "outside"),
        ],
        "LineString Z": [([[-1, 1, 0], [3, 1, 40]], "across"), ([[5, 5, 1], [6, 6, 2]], "outside")],
        "MultiLineString": [
            ([[[0.5, 0.5], [1, 1]], [[8, 8], [9, 9]]], "one part inside"),
            ([[[3, 3], [4, 4]], [[-1, 1], [3, 1]]], "one part across"),
            ([[[3, 3], [4, 4]], [[5, 5], [6, 6]]], "outside"),
        ],
        "Polygon": [
            (ring(0.5, 0.5, 1.5, 1.5), "inside"),
            (ring(1, 1, 3, 3), "across"),
            (ring(2, 0, 4, 2), "sharing an edge"),
            (ring(3, 3, 5, 5), "outside"),
        ],
        "MultiPolygon": [
            ([ring(0.5, 0.5, 1, 1), ring(8, 8, 9, 9)], "one part inside"),
            ([ring(1, 1, 3, 3), ring(5, 5, 6, 6)], "one part across"),
            ([ring(5, 5, 6, 6), ring(7, 7, 8, 8)], "outside"),
        ],
        "Point": [([1, 1], "inside"), ([2, 2], "on the corner"), ([2.5, 1], "outside")],
        "MultiPoint": [([[1, 1], [9, 9]], "one inside"), ([[9, 9], [8, 8]], "outside")],
    }
    out = {}
    for name, parts in cases.items():
        kind = name.split()[0]
        features = [feature(kind, c, n) for c, n in parts]
        features.append(
            {"type": "Feature", "properties": {"name": "no geometry"}, "geometry": None}
        )
        out[name] = {"type": "FeatureCollection", "features": features}
    return out


def _same_layer(a, b):
    assert (a.name, a.geometry_type, a.crs_wkt, a.fields) == (
        b.name,
        b.geometry_type,
        b.crs_wkt,
        b.fields,
    )
    assert a.to_geojson() == b.to_geojson()
    assert a.to_wkb() == b.to_wkb()


@pytest.mark.parametrize("kind", list(_near_region_layers()))
@pytest.mark.parametrize(
    "name, options",
    [
        ("indexed.fgb", {}),
        ("flat.fgb", {"SPATIAL_INDEX": "NO"}),
        ("layer.gpkg", {}),
        ("layer.parquet", {}),
        ("layer.geojson", {}),
    ],
)
def test_clip_of_a_path_equals_the_clip_of_its_whole_layer(tmp_path, kind, name, options):
    """A file is read near the region only; its clip is the whole layer's, in every format."""
    path = str(tmp_path / name)
    terrio.Layer.from_geojson(_near_region_layers()[kind], name="data", crs="EPSG:4326").write(
        path, options=options
    )
    whole = terrio.open_vector(path).layers[0]
    for bbox in ([0, 0, 2, 2], [1, 1, 2, 2], [-5, -5, 10, 10], [50, 50, 60, 60]):
        expected = terrio.clip_vector(whole, bbox=bbox)
        _same_layer(terrio.clip_vector(path, bbox=bbox), expected)
        x0, y0, x1, y1 = bbox
        polygon = f"POLYGON(({x0} {y0},{x1} {y0},{x1} {y1},{x0} {y1},{x0} {y0}))"
        _same_layer(terrio.clip_vector(path, geometry=polygon), expected)
    assert len(expected) == 0  # the last box holds nothing: the schema and CRS stay
    assert len(terrio.clip_vector(path, bbox=[-5, -5, 10, 10])) > 0
    # What is written and read back is the same too.
    for k, src in enumerate((path, whole)):
        terrio.clip_vector(src, bbox=[0, 0, 2, 2]).write(str(tmp_path / f"out{k}.gpkg"))
    _same_layer(*(terrio.open_vector(str(tmp_path / f"out{k}.gpkg")).layers[0] for k in (0, 1)))


def test_clip_of_a_path_reads_the_selected_layer_and_curves(tmp_path):
    csv = tmp_path / "curves.csv"
    csv.write_text(
        'WKT,name\n"CIRCULARSTRING (0.9397 0.342,0.5 0.866,-0.9397 0.342)",arc\n'
        '"CIRCULARSTRING (10.9397 10.342,10.5 10.866,9.0603 10.342)",far\n'
    )
    arcs = terrio.open_vector(str(csv)).layers[0]
    roads = terrio.Layer.from_geojson(
        _near_region_layers()["LineString"], name="roads", crs="EPSG:4326"
    )
    path = str(tmp_path / "two.gpkg")
    terrio.write_vector(arcs, path, layer_name="curves", preserve_declared_geometry_type=True)
    terrio.write_vector(roads, path, append=True)
    layers = {layer.name: layer for layer in terrio.open_vector(path).layers}
    assert set(layers) == {"curves", "roads"}
    assert "CIRCULAR" in str(layers["curves"].geometry_type).upper()
    for name, whole in layers.items():
        # The arc reaches y = 1 at x = 0, past its control points (0.866): the box meets it there.
        for bbox in ([0, 0, 2, 2], [-0.1, 0.95, 0.1, 1.05], [-5, -5, 20, 20]):
            _same_layer(
                terrio.clip_vector(path, bbox=bbox, layer=name),
                terrio.clip_vector(whole, bbox=bbox),
            )
    assert len(terrio.clip_vector(path, bbox=[-0.1, 0.95, 0.1, 1.05], layer="curves")) == 1


def test_clip_of_a_path_does_not_read_an_invalid_feature_out_of_the_region(tmp_path):
    """Intended: an invalid feature left out of the read is not refused; one near the region is."""
    bowtie = lambda x, y: [[[x, y], [x + 2, y + 2], [x + 2, y], [x, y + 2], [x, y]]]  # noqa: E731
    outside = {"type": "FeatureCollection", "features": [feature("Polygon", bowtie(10, 10), "far")]}
    near = {
        "type": "FeatureCollection",
        "features": outside["features"] + [feature("Polygon", bowtie(0, 0), "near")],
    }
    for name, data in (("outside.fgb", outside), ("near.fgb", near)):
        terrio.Layer.from_geojson(data, name="data").write(str(tmp_path / name))
    assert len(terrio.clip_vector(str(tmp_path / "outside.fgb"), bbox=[0, 0, 2, 2])) == 0
    with pytest.raises(terrio.InvalidArgumentError, match="invalid"):
        terrio.clip_vector(str(tmp_path / "near.fgb"), bbox=[0, 0, 2, 2])


def test_clip_of_a_path_holds_only_features_near_the_region(tmp_path):
    """The peak of the clip of a small area of a file is far under that of reading the file."""
    if not os.path.exists("/proc/self/status"):
        pytest.skip("reads peak RSS from /proc/self/status")
    rng = np.random.default_rng(1)
    starts = rng.uniform(0, 100, (40_000, 2))
    # Each line runs on in x, so that it does not cross itself.
    steps = np.cumsum(
        rng.uniform(0.001, 0.01, (40_000, 40, 1)) * [1, 0]
        + rng.uniform(-0.002, 0.002, (40_000, 40, 2)) * [0, 1],
        axis=1,
    )
    lines = (starts[:, None, :] + steps).round(6).tolist()
    features = [feature("LineString", c, str(i)) for i, c in enumerate(lines)]
    path = tmp_path / "lines.fgb"
    terrio.Layer.from_geojson({"type": "FeatureCollection", "features": features}).write(str(path))
    del features, lines
    script = (
        "import sys, terrio\n"
        "def hwm():\n"
        "    lines = open('/proc/self/status').read().splitlines()\n"
        "    return next(int(x.split()[1]) for x in lines if x.startswith('VmHWM')) / 1024\n"
        "base = hwm()\n"
        "n = len(terrio.clip_vector(sys.argv[1], bbox=[40, 40, 50, 50]))\n"
        "clip = hwm()\n"
        "terrio.open_vector(sys.argv[1])\n"
        "print(n, clip - base, hwm() - base)\n"
    )
    out = subprocess.run(
        [sys.executable, "-c", script, str(path)], capture_output=True, text=True, check=True
    )
    n, clip, whole = out.stdout.split()
    assert int(n) > 100
    assert float(clip) < 0.5 * float(whole), out.stdout
