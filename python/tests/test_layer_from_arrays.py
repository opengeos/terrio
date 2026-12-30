"""Layers made from NumPy arrays of coordinates and offsets (Layer.from_arrays)."""

import numpy as np
import pytest

import terrio

TRIANGLES = np.array([[[0, 0], [4, 0], [4, 4]], [[5, 5], [9, 5], [9, 9]]], dtype="f8")


def same_geometries(layer, *expected):
    assert layer.to_wkb() == [terrio.Geometry.from_wkt(text).to_wkb() for text in expected]


def test_triangles_and_their_values_need_no_offsets():
    fields = {
        "k": np.array([7, -8], "i4"),
        "z": np.array([1.5, np.nan], "f4"),
        "ok": np.array([True, False]),
        "name": ["é", None],
    }
    layer = terrio.Layer.from_arrays(TRIANGLES, fields=fields, crs="EPSG:2056", name="tin")
    same_geometries(layer, "POLYGON ((0 0, 4 0, 4 4, 0 0))", "POLYGON ((5 5, 9 5, 9 9, 5 5))")
    assert (layer.name, layer.crs, layer.geometry_type) == ("tin", "EPSG:2056", "Polygon")
    assert layer.fields == {"k": "Integer", "z": "Float", "ok": "Boolean", "name": "Text"}
    columns = layer.columns()
    assert (columns["k"], columns["ok"], columns["name"]) == ([7, -8], [True, False], ["é", None])
    assert columns["z"][0] == 1.5


@pytest.mark.parametrize("closed", [False, True])
@pytest.mark.parametrize("dtype", ["f8", "f4", "i2", ">f8"])
def test_rings_are_parted_by_offsets(closed, dtype):
    rings = [
        [(0, 0), (9, 0), (9, 9), (0, 9)],
        [(1, 1), (1, 2), (2, 2)],
        [(20, 0), (21, 0), (21, 1)],
    ]
    rings = [r + r[:1] for r in rings] if closed else rings
    coords = np.array([c for r in rings for c in r], dtype)
    offsets = np.cumsum([0] + [len(r) for r in rings])
    holed = "((0 0, 9 0, 9 9, 0 9, 0 0), (1 1, 1 2, 2 2, 1 1))"
    triangle = "((20 0, 21 0, 21 1, 20 0))"
    for given in (
        offsets,
        offsets.astype("u4"),
        list(offsets),
        tuple(offsets.tolist()),
        (offsets,),
    ):
        assert len(terrio.Layer.from_arrays(coords, given)) == 3
    layer = terrio.Layer.from_arrays(coords, (offsets, [0, 2, 3]))
    same_geometries(layer, f"POLYGON {holed}", f"POLYGON {triangle}")
    layer = terrio.Layer.from_arrays(
        coords, (offsets, [0, 2, 3], [0, 2]), geometry_type="MultiPolygon"
    )
    same_geometries(layer, f"MULTIPOLYGON ({holed}, {triangle})")
    # Every other row of a larger array, in Fortran order.
    spread = np.asfortranarray(np.repeat(coords, 2, axis=0))[::2]
    assert (
        terrio.Layer.from_arrays(spread, offsets).to_wkb()
        == terrio.Layer.from_arrays(coords, offsets).to_wkb()
    )


def test_points_lines_and_heights():
    xyz = np.array([[0, 0, 1], [1, 0, 2], [1, 1, 3]], "f8")
    points = terrio.Layer.from_arrays(xyz, geometry_type="Point")
    same_geometries(points, "POINT Z (0 0 1)", "POINT Z (1 0 2)", "POINT Z (1 1 3)")
    same_geometries(
        terrio.Layer.from_arrays(xyz, [0, 3], geometry_type="LineString"),
        "LINESTRING Z (0 0 1, 1 0 2, 1 1 3)",
    )
    same_geometries(
        terrio.Layer.from_arrays(xyz[None], geometry_type="linestring"),
        "LINESTRING Z (0 0 1, 1 0 2, 1 1 3)",
    )


def test_masked_values_are_null():
    fields = {
        "k": np.ma.masked_equal([3, 0], 0),
        "s": np.ma.array(["a", "b"], mask=[True, False]),
        "whole": np.ma.array([1, 2]),
    }
    assert terrio.Layer.from_arrays(TRIANGLES, fields=fields).columns() == {
        "k": [3, None],
        "s": [None, "b"],
        "whole": [1, 2],
    }


def test_no_geometries_make_an_empty_layer():
    layer = terrio.Layer.from_arrays(np.empty((0, 3, 2)), fields={"k": np.empty(0, "i4")})
    assert (len(layer), layer.fields, layer.geometry_type) == (0, {"k": "Integer"}, "Polygon")
    assert len(terrio.Layer.from_arrays(np.empty((0, 2)), [0])) == 0


def test_empty_points_keep_their_attributes_with_no_bounds():
    """Map the ragged empty-point sentinel to null geometries."""
    coords = np.array([[np.nan, np.nan], [np.nan, np.nan]])
    layer = terrio.Layer.from_arrays(coords, fields={"id": [7, 8]}, geometry_type="Point")
    assert len(layer) == 2
    assert layer.columns() == {"id": [7, 8]}
    assert layer.to_wkb() == [None, None]
    assert layer.bounds is None


def test_explicit_text_arrays_keep_their_text_values():
    """Keep text from an array whose dtype was selected by the caller."""
    layer = terrio.Layer.from_arrays(TRIANGLES, fields={"code": np.array(["A1", 7], dtype="U")})
    assert layer.columns() == {"code": ["A1", "7"]}


def test_masked_payloads_are_ignored_before_validation():
    """Treat masked unsigned and object payloads as null while validating visible values."""
    unsigned = np.array([7, 2**64 - 1], dtype="u8")
    objects = np.array(["kept", 23], dtype=object)
    fields = {
        "unsigned": np.ma.array(unsigned, mask=[False, True]),
        "text": np.ma.array(objects, mask=[False, True]),
        "missing": np.ma.array(unsigned, mask=True),
    }
    layer = terrio.Layer.from_arrays(TRIANGLES, fields=fields)
    assert layer.fields == {"unsigned": "Integer", "text": "Text", "missing": "Integer"}
    assert layer.columns() == {
        "unsigned": [7, None],
        "text": ["kept", None],
        "missing": [None, None],
    }
    for payload, message in [(unsigned, "exceeds int64"), (objects, "mixes types")]:
        with pytest.raises(terrio.InvalidArgumentError, match=message):
            terrio.Layer.from_arrays(
                TRIANGLES, fields={"bad": np.ma.array(payload, mask=[True, False])}
            )


@pytest.mark.parametrize(
    ("args", "options", "message"),
    [
        ((TRIANGLES[0],), {}, "takes 1 or 2 arrays of offsets, not 0"),
        ((TRIANGLES, [0, 3]), {}, "take no offsets"),
        ((TRIANGLES[0], [0, 2]), {}, "from 0 to 3"),
        ((np.empty((0, 2)), []), {}, "offsets 0 are empty"),
        ((TRIANGLES[0], [0, -1, 3]), {}, "offset -1"),
        ((TRIANGLES[0], [0.0, 3.0]), {}, "offsets are an array of float64"),
        ((TRIANGLES[0], [[0, 3]]), {}, "2 dimensions"),
        ((TRIANGLES[0].T,), {}, "takes 1 or 2|shape"),
        ((np.zeros((3, 4)), [0, 3]), {}, "shape"),
        ((np.array([["a", "b"]]), [0, 1]), {}, "coordinates are an array of"),
        ((np.ma.masked_equal(TRIANGLES, 0),), {}, "coordinates have masked values"),
        ((TRIANGLES,), {"fields": {"k": [1]}}, "one value for each of the 2"),
        ((TRIANGLES,), {"fields": {"k": 1}}, "one value for each of the 2"),
        ((TRIANGLES,), {"fields": {"k": [1, None]}}, "'k' mixes types"),
        ((TRIANGLES,), {"fields": {"k": ["A1", 7]}}, "'k' mixes types"),
        ((TRIANGLES,), {"fields": {"k": ["x", np.nan]}}, "'k' mixes types"),
        ((TRIANGLES,), {"fields": {"k": np.array([1, 2**64 - 1], "u8")}}, "exceeds int64"),
        ((TRIANGLES,), {"fields": {"k": np.array(["2020-01-01"] * 2, "M8[D]")}}, "datetime64"),
        ((np.empty((0, 2)), [0]), {"fields": {"k": np.empty(0, "M8[D]")}}, "datetime64"),
        ((np.empty((0, 2)), [0]), {"fields": {"k": np.empty(0, "c8")}}, "complex64"),
        ((TRIANGLES,), {"geometry_type": "CurvePolygon"}, "unknown geometry type"),
    ],
)
def test_arrays_that_do_not_fit_are_refused(args, options, message):
    with pytest.raises(terrio.InvalidArgumentError, match=message):
        terrio.Layer.from_arrays(*args, **options)


def test_the_layer_rasterizes_as_its_arrow_twin():
    pa = pytest.importorskip("pyarrow")
    rng = np.random.default_rng(1)
    triangles = rng.uniform(0, 100, (2000, 1, 2)) + rng.uniform(-6, 6, (2000, 3, 2))
    values = np.arange(2000, dtype="i4")
    layer = terrio.Layer.from_arrays(triangles, fields={"k": values}, crs="EPSG:2056")
    twin = terrio.from_arrow(pa.table(layer.to_arrow()))
    grid = {"attribute": "k", "te": (0, 0, 100, 100), "ts": (250, 200), "ot": "Int32", "nodata": -1}
    drawn = terrio.rasterize(layer, **grid)
    assert drawn.crs == "EPSG:2056"
    pixels = drawn.read(1)
    np.testing.assert_array_equal(pixels, terrio.rasterize(twin, **grid).read(1))
    # The last triangle drawn over a pixel's centre is the one kept.
    x, y = np.meshgrid(np.arange(250) * 0.4 + 0.2, 100 - np.arange(200) * 0.5 - 0.25)
    expected = np.full(pixels.shape, -1)
    for k, t in enumerate(triangles):
        side = [
            (b[0] - a[0]) * (y - a[1]) - (b[1] - a[1]) * (x - a[0])
            for a, b in zip(t, np.roll(t, -1, axis=0), strict=False)
        ]
        expected[np.all(np.greater(side, 0), axis=0) | np.all(np.less(side, 0), axis=0)] = k
    np.testing.assert_array_equal(pixels, expected)
