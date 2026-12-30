"""Dataset-level vector operations: concat, partition, set_field_type, make_point,
export_schema and create_vector."""

import base64
import json
import os
import subprocess
import sys
import warnings
import zipfile

import pytest

import terrio


def points(name, rows, fields=("name", "n")):
    """A GeoJSON layer of points with attributes."""
    return terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": dict(zip(fields, r, strict=True)),
                    "geometry": {"type": "Point", "coordinates": [i, i]},
                }
                for i, r in enumerate(rows)
            ],
        },
        name=name,
        crs="EPSG:4326",
    )


def test_concat_modes(tmp_path):
    a = points("a", [("x", 1), ("y", 2)])
    b = points("b", [("z", 3)])
    merged = terrio.concat([a, b], mode="single", source_layer_field_name="src")
    assert merged.layer_names == ["merged"]
    layer = merged[0]
    assert len(layer) == 3
    assert list(layer.fields)[0] == "src"
    stacked = terrio.concat([a, b], mode="stack", output_layer="{LAYER_INDEX}_{LAYER_NAME}")
    assert stacked.layer_names == ["0_a", "0_b"]
    out = str(tmp_path / "all.gpkg")
    terrio.concat([a, b], out, mode="single", output_layer="all")
    assert terrio.list_layers(out) == ["all"]
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.concat([a, b], output_layer="x")


def test_partition_hive_and_flat(tmp_path):
    layer = points("places", [("TN", 1), ("NY", 2), ("TN", 3), (None, 4)], fields=("state", "n"))
    hive = tmp_path / "hive"
    written = terrio.partition(layer, str(hive), ["state"], format="GeoJSON")
    rel = sorted(os.path.relpath(p, hive).replace(os.sep, "/") for p in written)
    assert rel == [
        "places/state=NY/part_0000000001.json",
        "places/state=TN/part_0000000001.json",
        "places/state=__HIVE_DEFAULT_PARTITION__/part_0000000001.json",
    ]
    tn = terrio.open_vector(str(hive / "places/state=TN/part_0000000001.json"))[0]
    assert len(tn) == 2
    with pytest.raises(terrio.InvalidArgumentError, match="exists"):
        terrio.partition(layer, str(hive), ["state"], format="GeoJSON")
    flat = tmp_path / "flat"
    written = terrio.partition(
        layer, str(flat), ["state"], scheme="flat", feature_limit=1, format="GPKG"
    )
    names = sorted(os.path.basename(p) for p in written)
    assert names[:2] == ["places_NY_0000000001.gpkg", "places_TN_0000000001.gpkg"]
    assert "places_TN_0000000002.gpkg" in names
    # Overwrite replaces a partitioned directory; append adds parts after the existing ones.
    terrio.partition(layer, str(flat), ["state"], scheme="flat", format="GPKG", overwrite=True)
    more = terrio.partition(layer, str(flat), ["state"], scheme="flat", format="GPKG", append=True)
    assert any(p.endswith("places_TN_0000000002.gpkg") for p in more)


def test_set_field_type_conversions(tmp_path):
    layer = points("t", [("12", 1.7), ("abc", -1.7), ("3.9", 3e10)], fields=("s", "r"))
    with pytest.warns(UserWarning, match="parsed incompletely"):
        out = terrio.set_field_type(layer, "Integer", field_name="s")
    assert [feature["properties"]["s"] for feature in out[0].to_geojson()["features"]] == [
        12,
        0,
        3,
    ]
    with pytest.warns(UserWarning, match="lossy conversion"):
        out = terrio.set_field_type(layer, "Integer", src_field_type="Real")
    values = [f["properties"]["r"] for f in out[0].to_geojson()["features"]]
    assert values == [1, -1, 2147483647]
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.set_field_type(layer, "Integer", field_name="missing")
    with pytest.raises(terrio.UnsupportedError):
        terrio.set_field_type(layer, "IntegerList", field_name="s")


def test_make_point_from_fields():
    layer = points("t", [("-105.5", 40.25), ("-104", 39.0)], fields=("lon", "lat"))
    out = terrio.make_point(layer, "lon", "lat", crs="EPSG:4326")
    assert out.crs == "EPSG:4326"
    coords = [f["geometry"]["coordinates"] for f in out.to_geojson()["features"]]
    assert coords == [[-105.5, 40.25], [-104.0, 39.0]]
    with pytest.raises(terrio.InvalidArgumentError):
        terrio.make_point(layer, "nope", "lat")


# Empty FlatGeobuf layers written by GDAL 3.11.4 (`CreateLayer("empty", None, type)`, no CRS), which
# reads them back as 3D Point, Measured Point and 3D Measured Point.
EMPTY_FLATGEOBUF = {
    "PointZ": (
        "ZmdiA2ZnYgE8AAAAHAAAABgAEAAIAAAABAAFAAAAAAAAAAwA"
        "AAAGABgAAAABAQAADAAAAAQAAAAAAAAABQAAAGVtcHR5AAAA"
    ),
    "PointM": (
        "ZmdiA2ZnYgE8AAAAHAAAABgAEAAIAAAABAAAAAUAAAAAAAwA"
        "AAAGABgAAAABAQAADAAAAAQAAAAAAAAABQAAAGVtcHR5AAAA"
    ),
    "PointZM": (
        "ZmdiA2ZnYgFEAAAAIAAAAAAAAAAYABQADAAAAAcACAAJAAAAAAAQAA"
        "AACgAYAAAAAAAAAQEBAAAMAAAABAAAAAAAAAAFAAAAZW1wdHkAAAA="
    ),
}


def test_export_schema_reports_the_z_and_m_a_flatgeobuf_header_declares(tmp_path):
    """An empty FlatGeobuf layer has no features to show its Z and M: the header's declaration gives
    them, from a file, a zip archive and the archive's named member."""
    for kind, encoded in EMPTY_FLATGEOBUF.items():
        path = tmp_path / f"empty_{kind}.fgb"
        path.write_bytes(base64.b64decode(encoded))
        archive = str(tmp_path / f"empty_{kind}.zip")
        with zipfile.ZipFile(archive, "w") as z:
            z.write(path, "empty.fgb")
        for source in (str(path), archive, f"{archive}!empty.fgb"):
            schema = terrio.export_schema(source)
            assert schema["layers"][0]["geometryFields"][0]["type"] == kind, source


def test_export_schema_and_create(tmp_path):
    src = str(tmp_path / "src.gpkg")
    terrio.create_vector(
        src,
        output_layer="sites",
        geometry_type="POINT",
        crs="EPSG:32633",
        fields=["name:STRING(40)", "count:INTEGER", "total:INTEGER64", "day:DATE"],
    )
    schema = terrio.export_schema(src)
    layer = schema["layers"][0]
    assert layer["name"] == "sites"
    assert layer["fidColumnName"] == "fid"
    assert layer["geometryFields"][0]["type"] == "Point"
    assert layer["geometryFields"][0]["coordinateSystem"] == {"authid": "EPSG:32633"}
    assert [(f["name"], f["type"]) for f in layer["fields"]] == [
        ("name", "String"),
        ("count", "Integer"),
        ("total", "Integer64"),
        ("day", "Date"),
    ]
    assert layer["fields"][0]["width"] == 40
    # Round trip through a schema file and a template.
    path = tmp_path / "schema.json"
    path.write_text(json.dumps(schema))
    copy = str(tmp_path / "copy.gpkg")
    terrio.create_vector(copy, schema=path)
    # GDAL 3.13 creates schema/template fields in name order; explicit fields
    # above retain the caller's order.
    expected = json.loads(json.dumps(schema))
    expected["layers"][0]["fields"].sort(key=lambda f: f["name"])
    assert terrio.export_schema(copy) == expected
    like = str(tmp_path / "like.gpkg")
    terrio.create_vector(like, like=src, output_layer="renamed")
    assert terrio.list_layers(like) == ["renamed"]
    with pytest.raises(terrio.InvalidArgumentError, match="exists"):
        terrio.create_vector(like, like=src)
    terrio.create_vector(like, schema=schema, update=True, output_layer="second")
    assert terrio.list_layers(like) == ["renamed", "second"]


def test_rename_edit_update_bindings(tmp_path):
    """Copies preserve inputs; path edits and key updates persist into GeoPackages."""
    original = points("Café", [("x", 1), ("y", 2)])
    renamed = terrio.rename_layer(original, ascii=True, lower_case=True)
    assert renamed.layer_names == ["cafe"]
    assert original.name == "Café"
    assigned = terrio.edit_vector(renamed, crs="EPSG:3857")
    assert "3857" in assigned[0].crs
    assert "4326" in renamed[0].crs
    changes = points("changes", [("x", 9), ("z", 3)])
    result = terrio.update_vector(changes, renamed, key=["name"])
    assert len(result[0]) == 3
    assert len(renamed[0]) == 2
    assert sorted(f["properties"]["n"] for f in result[0].to_geojson()["features"]) == [
        2,
        3,
        9,
    ]
    path = tmp_path / "edit.gpkg"
    terrio.concat([renamed], str(path))
    terrio.rename_layer(path, in_place=True, output_layer="renamed")
    assert terrio.list_layers(str(path)) == ["renamed"]
    terrio.edit_vector(
        path,
        in_place=True,
        crs="EPSG:3857",
        metadata=["REVIEW=checked"],
        layer_metadata=["DESCRIPTION=review"],
    )
    persisted = terrio.update_vector(changes, path, key=["name"], mode="update-only")
    assert len(persisted[0]) == 2
    with pytest.raises(terrio.InvalidArgumentError, match="metadata edits require"):
        terrio.edit_vector(original, metadata=["A=B"])
    with pytest.raises(terrio.InvalidArgumentError, match="different"):
        terrio.update_vector(path, path)
    with pytest.raises(terrio.InvalidArgumentError, match="excludes"):
        terrio.rename_layer(path, str(path), in_place=True)


def test_partition_preserves_source_inside_overwrite_directory(tmp_path):
    """Overwriting parts must never delete the source file in their directory."""
    path = str(tmp_path / "source.gpkg")
    terrio.concat([points("points", [("x", 1)])], path)
    before = (tmp_path / "source.gpkg").read_bytes()
    with pytest.raises(terrio.InvalidArgumentError, match="contains the input"):
        terrio.partition(path, str(tmp_path), fields=["name"], scheme="flat", overwrite=True)
    assert (tmp_path / "source.gpkg").read_bytes() == before


def test_copy_operations_refuse_existing_output(tmp_path):
    src = points("data", [("x", 1)])
    dst = tmp_path / "existing.gpkg"
    dst.write_bytes(b"preserve")
    for operation in [
        lambda: terrio.concat([src], str(dst)),
        lambda: terrio.rename_layer(src, str(dst)),
        lambda: terrio.edit_vector(src, str(dst)),
    ]:
        with pytest.raises(terrio.InvalidArgumentError, match="already exists"):
            operation()
        assert dst.read_bytes() == b"preserve"


def test_package_import_without_native_partition(monkeypatch):
    import runpy
    import sys

    import terrio._terrio as extension

    monkeypatch.delattr(extension, "partition")
    monkeypatch.setattr(sys, "platform", "emscripten")
    loaded = runpy.run_path(terrio.__file__)
    assert "partition" not in loaded["__all__"]
    assert "partition" not in loaded


def test_collision_errors_are_clear():
    a = points("a", [("x", 1)])
    b = points("b", [("y", 2)])
    with pytest.raises(terrio.InvalidArgumentError, match="source-layer field.*already exists"):
        terrio.concat([a, b], mode="single", source_layer_field_name="name")
    with pytest.raises(terrio.InvalidArgumentError, match="duplicate layer name"):
        terrio.rename_layer([a, b], input_layer="a", output_layer="b")


STYLED_KML = b"""<kml><Document>
  <Style id="base"><LineStyle><color>ff0000ff</color><width>2</width></LineStyle></Style>
  <Placemark><name>shared</name><styleUrl>#base</styleUrl><Point><coordinates>30,-2</coordinates></Point></Placemark>
</Document></kml>"""
BASE_STYLE = "PEN(c:#FF0000FF,w:2.000000px)"


def ogr_style(dataset):
    return dataset[0].to_geojson()["features"][0]["properties"]["OGR_STYLE"]


LISTS_GEOJSON = {
    "type": "FeatureCollection",
    "features": [
        {
            "type": "Feature",
            "geometry": {"type": "Point", "coordinates": [0, 0]},
            "properties": {
                "ints": [1, 2],
                "reals": [1.25],
                "texts": ["a"],
                "empty": [],
                "big": [2**53 + 1],
                "flags": [True, False],
                "obj": {"a": 1},
            },
        },
        {"type": "Feature", "geometry": None, "properties": {"ints": None, "big": [-(2**53) - 1]}},
    ],
}


def test_list_types_of_layers_and_datasets(tmp_path):
    """Read list fields keep their OGR list types; other JSON fields are not listed."""
    source = tmp_path / "lists.geojson"
    source.write_text(json.dumps(LISTS_GEOJSON))
    want = {
        "ints": "IntegerList",
        "reals": "RealList",
        "texts": "StringList",
        "big": "Integer64List",
        "flags": "IntegerList(Boolean)",
    }
    for dataset in (
        terrio.open_vector(str(source)),
        terrio.open_bytes(source.read_bytes(), "lists.geojson"),
    ):
        layer = dataset[0]
        assert layer.list_types == want
        assert dataset.list_types == {layer.name: want}
        assert layer.fields["ints"] == "Json"
        columns = layer.columns()
        assert json.loads(columns["big"][0]) == [2**53 + 1]
        assert json.loads(columns["big"][1]) == [-(2**53) - 1]
        assert columns["ints"][1] is None
        assert json.loads(columns["flags"][0]) == [True, False]
        # A reprojected layer keeps them.
        assert layer.to_crs("EPSG:3857").list_types == want
    # Layers made in memory have none, and a dataset without lists lists no layer.
    assert terrio.Layer.from_geojson(json.dumps(LISTS_GEOJSON)).list_types == {}
    plain = tmp_path / "plain.geojson"
    plain.write_text(json.dumps({"type": "Feature", "geometry": None, "properties": {"n": 1}}))
    assert terrio.open_vector(str(plain)).list_types == {}


def test_kml_style_table_is_read_and_written(tmp_path):
    source = tmp_path / "a.kml"
    source.write_bytes(STYLED_KML)
    dataset = terrio.open_vector(str(source))
    assert dataset.style_table == [("base", BASE_STYLE)]
    assert dataset[0].columns()["OGR_STYLE"] == ["@base"]
    assert ogr_style(dataset) == BASE_STYLE

    # The dataset writes its own table to KML and KMZ.
    for name in ("out.kml", "out.kmz"):
        dataset.write(str(tmp_path / name))
        back = terrio.open_vector(str(tmp_path / name))
        assert back.style_table == [("base", BASE_STYLE)]
        assert back[0].columns()["OGR_STYLE"] == ["@base"]

    # A layer writes the table of its dataset, or the one given.
    assert b'<Style id="base">' in dataset[0].to_bytes("out.kml")
    other = dataset[0].to_bytes("out.kml", style_table=[("base", "PEN(c:#00FF00FF)")])
    assert b"<color>ff00ff00</color>" in other
    assert b"PEN(c:#FF0000FF" in dataset[0].to_bytes("out.geojson")
    assert b"PEN(c:#FF0000FF" in dataset[0].to_bytes("out.geojson", style_table=[])
    with pytest.raises(terrio.InvalidArgumentError, match="style_table"):
        dataset[0].to_bytes("out.geojson", style_table=dataset.style_table)

    # Other formats have no table to refer to: each feature gets its style.
    dataset.write(str(tmp_path / "out.geojson"))
    assert ogr_style(terrio.open_vector(str(tmp_path / "out.geojson"))) == BASE_STYLE


def test_kml_styles_resolve_when_a_path_is_converted(tmp_path):
    source = tmp_path / "a.kml"
    source.write_bytes(STYLED_KML)
    terrio.convert(str(source), str(tmp_path / "c.kml"))
    converted = (tmp_path / "c.kml").read_bytes()
    assert b'<Style id="base">' in converted
    assert b"<styleUrl>#base</styleUrl>" in converted
    terrio.convert(str(source), str(tmp_path / "c.geojson"))
    assert ogr_style(terrio.open_vector(str(tmp_path / "c.geojson"))) == BASE_STYLE


def kml_document(name, points):
    placemarks = "<Placemark><Point><coordinates>1,2</coordinates></Point></Placemark>" * points
    body = f"<Document><name>{name}</name>{placemarks}</Document>"
    return f'<kml xmlns="http://www.opengis.net/kml/2.2">{body}</kml>'


def kmz(path, members):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")  # zipfile warns about a duplicate name it is asked to write
        with zipfile.ZipFile(path, "w") as archive:
            for name, text in members:
                archive.writestr(name, text)
    return str(path)


def test_a_kmz_is_read_from_the_first_kml_entry_at_its_root(tmp_path):
    """OGC KML 2.3, Annex C.1: the first KML file at the root is the main one, whatever its name."""
    first, second = kml_document("first", 1), kml_document("second", 3)
    path = kmz(tmp_path / "places.kmz", [("a.kml", first), ("doc.kml", second)])
    dataset = terrio.open_vector(path)
    assert [(layer.name, len(layer)) for layer in dataset] == [("first", 1)]
    assert terrio.list_layers(path) == ["first"]
    with open(path, "rb") as f:
        in_memory = terrio.open_bytes(f.read(), "places.kmz")
    assert [(layer.name, len(layer)) for layer in in_memory] == [("first", 1)]


def test_a_kmz_with_two_entries_of_one_name_is_refused(tmp_path):
    first, second = kml_document("first", 1), kml_document("second", 3)
    path = kmz(tmp_path / "places.kmz", [("doc.kml", first), ("doc.kml", second)])
    ambiguous = "several entries with the same name"
    with pytest.raises(terrio.InvalidDataError, match=ambiguous):
        terrio.open_vector(path)
    with pytest.raises(terrio.InvalidDataError, match=ambiguous):
        terrio.list_layers(path)
    with open(path, "rb") as f, pytest.raises(terrio.InvalidDataError, match=ambiguous):
        terrio.open_bytes(f.read(), "places.kmz")


def test_geoparquet_sort_by_bbox_orders_rows_by_position(tmp_path):
    # 64 points in a scrambled order: the rows of each group of 8 are neighbours once sorted.
    order = [(k * 37) % 64 for k in range(64)]
    layer = terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"n": i},
                    "geometry": {"type": "Point", "coordinates": [(i % 8) * 10.0, (i // 8) * 10.0]},
                }
                for i in order
            ],
        },
        name="grid",
        crs="EPSG:4326",
    )
    plain, sorted_ = str(tmp_path / "plain.parquet"), str(tmp_path / "sorted.parquet")
    layer.write(plain, options={"ROW_GROUP_SIZE": "8"})
    layer.write(sorted_, options={"ROW_GROUP_SIZE": "8", "SORT_BY_BBOX": "YES"})
    plain_n = terrio.open_vector(plain)[0].columns()["n"]
    sorted_n = terrio.open_vector(sorted_)[0].columns()["n"]
    assert list(plain_n) == order
    assert sorted(sorted_n) == sorted(order) and list(sorted_n) != order
    # Each group of 8 sorted rows lies in a 2 x 4 or 4 x 2 block of the grid.
    for g in range(0, 64, 8):
        cells = [(i % 8, i // 8) for i in sorted_n[g : g + 8]]
        xs, ys = [c[0] for c in cells], [c[1] for c in cells]
        assert (max(xs) - min(xs) + 1) * (max(ys) - min(ys) + 1) <= 16
    with pytest.raises(terrio.InvalidArgumentError):
        layer.write(str(tmp_path / "bad.csv"), options={"SORT_BY_BBOX": "YES"})


def test_concat_of_geoparquet_files_keeps_the_column_types(tmp_path):
    pa = pytest.importorskip("pyarrow")
    parquet = pytest.importorskip("pyarrow.parquet")
    sources, tables = [], []
    for part in range(3):
        ids = range(part * 10, part * 10 + 10)
        features = [
            {
                "type": "Feature",
                "properties": {"n": i},
                "geometry": {"type": "Point", "coordinates": [float(i), 1.0]},
            }
            for i in ids
        ]
        collection = {"type": "FeatureCollection", "features": features}
        path = str(tmp_path / f"part{part}.parquet")
        terrio.Layer.from_geojson(collection, name="part", crs="EPSG:4326").write(path)
        table = parquet.read_table(path)
        columns = {
            "small": pa.array(ids, pa.int8()),
            "score": pa.array([i / 2 for i in ids], pa.float32()),
            "embedding": pa.array([[i, i / 4] for i in ids], pa.list_(pa.float32(), 2)),
            "seen": pa.array(ids, pa.timestamp("us", tz="UTC")),
            "kind": pa.array([f"kind {part} {i % 3}" for i in ids]).dictionary_encode(),
        }
        for name, column in columns.items():
            table = table.append_column(name, column)
        geo = parquet.read_metadata(path).metadata[b"geo"]
        parquet.write_table(table.replace_schema_metadata({"geo": geo}), path)
        sources.append(path)
        tables.append(parquet.read_table(path))
    expected = {name: sum((t[name].to_pylist() for t in tables), []) for name in columns}

    def check(path):
        written = parquet.read_table(path)
        assert written["n"].to_pylist() == list(range(30))
        for name in columns:
            assert written[name].type == tables[0][name].type, name
            assert written[name].to_pylist() == expected[name], name

    out = str(tmp_path / "out.parquet")
    merged = terrio.concat(sources, out, mode="single")
    assert list(merged[0].columns()["n"]) == list(range(30))
    check(out)
    # The command, over the file that is there.
    command = [sys.executable, "-m", "terrio", "concat", *sources, out, "--mode", "single"]
    subprocess.run([*command, "--overwrite"], check=True)
    check(out)


@pytest.mark.parametrize("extension", ["parquet", "gpkg", "fgb", "geojson"])
@pytest.mark.parametrize(
    "options",
    [
        {"mode": "single"},
        {"mode": "single", "output_layer": "all", "source_layer_field_name": "source"},
        {"mode": "single", "field_strategy": "intersection", "dst_crs": "EPSG:3857"},
        {"mode": "single", "layers": ["b"]},
        {"mode": "stack"},
        {},
    ],
)
def test_concat_without_loading_writes_the_same_file(tmp_path, extension, options):
    a = points("a", [("x", 1), ("y", 2)])
    b = points("b", [("z", 3)])
    paths = [tmp_path / "a.gpkg", tmp_path / "b.gpkg"]
    files = [str(path) for path in paths]
    for layer, path in zip((a, b), files, strict=True):
        terrio.write_vector(layer, path)
    sources = {"files": files, "paths": paths, "layers": [a, b]}
    for name, srcs in sources.items():
        loaded, written = (str(tmp_path / f"{name}{k}.{extension}") for k in range(2))
        try:
            terrio.concat(srcs, loaded, **options)
        except terrio.TerrioError as e:  # Several layers in a format that holds one.
            with pytest.raises(type(e)) as err:
                terrio.concat(srcs, written, load=False, **options)
            assert str(err.value) == str(e).replace(loaded, written)
            continue
        assert terrio.concat(srcs, written, load=False, **options) is None
        for one, two in zip(
            terrio.open_vector(loaded).layers, terrio.open_vector(written).layers, strict=True
        ):
            assert one.fields == two.fields
            assert one.columns() == two.columns()
            assert one.to_wkb() == two.to_wkb()
            assert one.crs == two.crs


def test_concat_without_loading_checks_the_output_and_its_format(tmp_path):
    a = str(tmp_path / "a.gpkg")
    terrio.write_vector(points("a", [("x", 1)]), a)
    with pytest.raises(terrio.InvalidArgumentError, match="load=False needs dst"):
        terrio.concat([a], load=False)
    out = tmp_path / "out.gpkg"
    out.write_text("mine")
    with pytest.raises(terrio.InvalidArgumentError, match="already exists"):
        terrio.concat([a], str(out), load=False)
    assert out.read_text() == "mine"
    other = tmp_path / "other"
    terrio.concat([a], str(other), format="GPKG", load=False)
    assert other.read_bytes().startswith(b"SQLite format 3")


def test_converting_geoparquet_with_sort_by_bbox_keeps_the_column_types(tmp_path):
    pa = pytest.importorskip("pyarrow")
    parquet = pytest.importorskip("pyarrow.parquet")
    points, source, out = (
        str(tmp_path / f"{name}.parquet") for name in ("points", "source", "out")
    )
    order = [(k * 37) % 64 for k in range(64)]
    features = [
        {
            "type": "Feature",
            "properties": {"n": i},
            "geometry": {"type": "Point", "coordinates": [float(i % 8), float(i // 8)]},
        }
        for i in order
    ]
    collection = {"type": "FeatureCollection", "features": features}
    terrio.Layer.from_geojson(collection, name="grid", crs="EPSG:4326").write(points)
    columns = {
        "small": pa.array(order, pa.int8()),
        "score": pa.array([i / 2 for i in order], pa.float32()),
        "embedding": pa.array([[i, i / 4] for i in order], pa.list_(pa.float32(), 2)),
        "tags": pa.array([[("k", i)] for i in order], pa.map_(pa.string(), pa.int32())),
        "kind": pa.array([f"kind {i % 5}" for i in order]).dictionary_encode(),
    }
    table = parquet.read_table(points)
    for name, column in columns.items():
        table = table.append_column(name, column)
    geo = parquet.read_metadata(points).metadata[b"geo"]
    parquet.write_table(table.replace_schema_metadata({"geo": geo}), source, row_group_size=10)

    terrio.convert(source, out, options={"SORT_BY_BBOX": "YES"})
    written = parquet.read_table(out)
    ids = written["n"].to_pylist()
    assert sorted(ids) == sorted(order) and ids != order
    rows = [order.index(i) for i in ids]
    stored = parquet.read_table(source)
    for name in columns:
        assert written[name].type == stored[name].type, name
        values = stored[name].to_pylist()
        assert written[name].to_pylist() == [values[row] for row in rows], name


@pytest.mark.parametrize("level", [None, "1", "9", "-10"])
def test_geoparquet_zstd_is_written_and_read_back(tmp_path, level):
    # ZSTD is written in every build: with the zstd C library under `libzstd`, else with zrip,
    # which writes a level outside -7 to 4 at the nearest of them.
    layer = points("pts", [(f"p{i % 3}", i) for i in range(50)])
    path = str(tmp_path / "zstd.parquet")
    options = {"COMPRESSION": "ZSTD", "ROW_GROUP_SIZE": "16"}
    if level is not None:
        options["COMPRESSION_LEVEL"] = level
    layer.write(path, options=options)
    back = terrio.open_vector(path)[0].columns()
    assert list(back["n"]) == list(range(50))
    assert list(back["name"]) == [f"p{i % 3}" for i in range(50)]
    pq = pytest.importorskip("pyarrow.parquet")
    meta = pq.ParquetFile(path).metadata
    assert meta.num_row_groups == 4
    codecs = {
        meta.row_group(r).column(c).compression for r in range(4) for c in range(meta.num_columns)
    }
    assert codecs == {"ZSTD"}


def test_geoparquet_names_the_geometry_and_covering_columns(tmp_path):
    pq = pytest.importorskip("pyarrow.parquet")
    layer = terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"n": 1},
                    "geometry": {"type": "Point", "coordinates": [1.0, 2.0]},
                }
            ],
        },
        name="pts",
        crs="EPSG:4326",
    )

    def written(name, options):
        path = str(tmp_path / name)
        layer.write(path, options=options)
        return pq.ParquetFile(path).schema_arrow.names, path

    assert written("default.parquet", {})[0] == ["n", "geometry", "geometry_bbox"]
    assert written("geom.parquet", {"GEOMETRY_NAME": "geom"})[0] == ["n", "geom", "geom_bbox"]
    assert written("bb.parquet", {"COVERING_BBOX_NAME": "bb"})[0] == ["n", "geometry", "bb"]
    names, path = written("none.parquet", {"GEOMETRY_NAME": "geom", "WRITE_COVERING_BBOX": "NO"})
    assert names == ["n", "geom"]
    assert terrio.open_vector(path)[0].columns()["n"][0] == 1
    for bad in ({"GEOMETRY_NAME": "n"}, {"GEOMETRY_NAME": ""}, {"WRITE_COVERING_BBOX": "MAYBE"}):
        with pytest.raises(terrio.InvalidArgumentError):
            layer.write(str(tmp_path / "bad.parquet"), options=bad)


def test_geoparquet_geoarrow_interleaved_keeps_a_vertex_in_a_fixed_size_list(tmp_path):
    pa = pytest.importorskip("pyarrow")
    pq = pytest.importorskip("pyarrow.parquet")
    import json

    layer = terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"n": 1},
                    "geometry": {"type": "LineString", "coordinates": [[1.0, 2.0], [3.0, 4.0]]},
                }
            ],
        },
        name="lines",
        crs="EPSG:4326",
    )
    path = str(tmp_path / "interleaved.parquet")
    layer.write(path, options={"GEOMETRY_ENCODING": "GEOARROW_INTERLEAVED"})
    table = pq.read_table(path)
    geometry = table.schema.field("geometry").type
    assert pa.types.is_list(geometry) and pa.types.is_fixed_size_list(geometry.value_type)
    assert geometry.value_type.list_size == 2
    assert table.column("geometry").to_pylist() == [[[1.0, 2.0], [3.0, 4.0]]]
    geo = json.loads(pq.read_metadata(path).metadata[b"geo"])
    assert geo["columns"]["geometry"]["encoding"] == "geoarrow.linestring"
    back = terrio.open_vector(path)[0]
    assert back.columns()["n"][0] == 1
    with pytest.raises(terrio.UnsupportedError):
        layer.write(str(tmp_path / "wkt.parquet"), options={"GEOMETRY_ENCODING": "WKT"})


def test_geoparquet_use_parquet_geo_types(tmp_path):
    # pyarrow reads Parquet's Geometry logical type and geospatial statistics from version 21;
    # the daily CI's conda environment has pyarrow 20, the Arrow of GDAL 3.12.
    pytest.importorskip("pyarrow", minversion="21.0.0")
    pq = pytest.importorskip("pyarrow.parquet")
    import json

    layer = terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"id": 0},
                    "geometry": {"type": "Point", "coordinates": [500000.0, 5000000.0]},
                },
                {
                    "type": "Feature",
                    "properties": {"id": 1},
                    "geometry": {"type": "Point", "coordinates": [600000.0, 5100000.0]},
                },
            ],
        },
        name="pts",
        crs="EPSG:32632",
    )

    yes_path = str(tmp_path / "yes.parquet")
    layer.write(yes_path, options={"USE_PARQUET_GEO_TYPES": "YES", "ROW_GROUP_SIZE": "1"})
    yes_pf = pq.ParquetFile(yes_path)
    assert yes_pf.schema_arrow.names == ["id", "geometry", "geometry_bbox"]
    assert "Geometry(" in str(yes_pf.metadata.schema.column(1).logical_type)
    assert b"geo" in (yes_pf.metadata.metadata or {})
    assert json.loads(yes_pf.metadata.metadata[b"geo"])["version"] == "1.1.0"
    gs0 = yes_pf.metadata.row_group(0).column(1).geo_statistics
    assert gs0 is not None
    assert (gs0.xmin, gs0.xmax, gs0.ymin, gs0.ymax) == (500000.0, 500000.0, 5000000.0, 5000000.0)
    assert gs0.geospatial_types == [1]

    only_path = str(tmp_path / "only.parquet")
    layer.write(only_path, options={"USE_PARQUET_GEO_TYPES": "ONLY", "ROW_GROUP_SIZE": "1"})
    only_pf = pq.ParquetFile(only_path)
    assert only_pf.schema_arrow.names == ["id", "geometry"]
    assert "Geometry(" in str(only_pf.metadata.schema.column(1).logical_type)
    assert b"geo" not in (only_pf.metadata.metadata or {})
    gs1 = only_pf.metadata.row_group(1).column(1).geo_statistics
    assert gs1 is not None
    assert (gs1.xmin, gs1.xmax, gs1.ymin, gs1.ymax) == (600000.0, 600000.0, 5100000.0, 5100000.0)

    back = terrio.open_vector(only_path, bbox=(599999.0, 5099999.0, 600001.0, 5100001.0))[0]
    assert back.crs == "EPSG:32632"
    assert back.columns()["id"] == [1]

    only_bbox_path = str(tmp_path / "only_bbox.parquet")
    layer.write(
        only_bbox_path,
        options={"USE_PARQUET_GEO_TYPES": "ONLY", "WRITE_COVERING_BBOX": "YES"},
    )
    assert pq.ParquetFile(only_bbox_path).schema_arrow.names == ["id", "geometry", "geometry_bbox"]

    for bad in (
        {"USE_PARQUET_GEO_TYPES": "MAYBE"},
        {"USE_PARQUET_GEO_TYPES": "YES", "GEOMETRY_ENCODING": "GEOARROW"},
    ):
        with pytest.raises(terrio.InvalidArgumentError):
            layer.write(str(tmp_path / "bad.parquet"), options=bad)


def test_geoparquet_2_is_read_by_pyarrow_and_geopandas(tmp_path):
    pytest.importorskip("pyarrow", minversion="21.0.0")
    pq = pytest.importorskip("pyarrow.parquet")
    import json

    point = {"type": "Point", "coordinates": [2600000.0, 1200000.0]}
    feature = {"type": "Feature", "properties": {"id": 1}, "geometry": point}
    layer = terrio.Layer.from_geojson(
        {"type": "FeatureCollection", "features": [feature]}, crs="EPSG:2056"
    )
    path = str(tmp_path / "v2.parquet")
    layer.write(path, options={"GEOPARQUET_VERSION": "2.0"})
    file = pq.ParquetFile(path)
    geo = json.loads(file.metadata.metadata[b"geo"])
    assert geo["version"] == "2.0.0"
    assert geo["columns"]["geometry"]["crs"]["id"] == {"authority": "EPSG", "code": 2056}
    assert file.schema_arrow.names == ["id", "geometry"]
    assert "Geometry(" in str(file.metadata.schema.column(1).logical_type)
    assert file.metadata.row_group(0).column(1).geo_statistics.xmin == 2600000.0
    back = terrio.open_vector(path)[0]
    assert (back.crs, back.to_wkb()) == ("EPSG:2056", layer.to_wkb())
    for bad in ({"USE_PARQUET_GEO_TYPES": "NO"}, {"GEOMETRY_ENCODING": "GEOARROW"}):
        with pytest.raises(terrio.InvalidArgumentError):
            layer.write(str(tmp_path / "bad.parquet"), options={"GEOPARQUET_VERSION": "2.0", **bad})
    geopandas = pytest.importorskip("geopandas", minversion="1.2")
    frame = geopandas.read_parquet(path)
    assert frame.crs.to_epsg() == 2056
    assert (frame.geometry[0].x, frame.geometry[0].y) == (2600000.0, 1200000.0)


def _fgb_header(path):
    """index node size, title and description of a FlatGeobuf header (a flatbuffer table)."""
    import struct

    with open(path, "rb") as f:
        data = f.read()
    h = data[12 : 12 + struct.unpack_from("<I", data, 8)[0]]
    table = struct.unpack_from("<I", h, 0)[0]
    vtable = table - struct.unpack_from("<i", h, table)[0]

    def slot(i):
        offset = (
            struct.unpack_from("<H", h, vtable + 4 + 2 * i)[0]
            if 4 + 2 * i < struct.unpack_from("<H", h, vtable)[0]
            else 0
        )
        return table + offset if offset else None

    def text(i):
        p = slot(i)
        if p is None:
            return None
        p += struct.unpack_from("<I", h, p)[0]
        return h[p + 4 : p + 4 + struct.unpack_from("<I", h, p)[0]].decode()

    node = slot(9)
    return (struct.unpack_from("<H", h, node)[0] if node else 16), text(11), text(12)


def test_flatgeobuf_layer_creation_options_set_index_title_and_description(tmp_path):
    order = [(k * 37) % 64 for k in range(64)]
    layer = terrio.Layer.from_geojson(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"n": i},
                    "geometry": {"type": "Point", "coordinates": [(i % 8) * 10.0, (i // 8) * 10.0]},
                }
                for i in order
            ],
        },
        name="grid",
        crs="EPSG:4326",
    )

    def written(name, options):
        path = str(tmp_path / name)
        layer.write(path, options=options)
        return path

    default = written("default.fgb", {})
    assert _fgb_header(default) == (16, None, None)
    assert list(terrio.open_vector(default)[0].columns()["n"]) != order
    flat = written(
        "flat.fgb", {"SPATIAL_INDEX": "NO", "TITLE": "Grid", "DESCRIPTION": "A grid of points"}
    )
    assert _fgb_header(flat) == (0, "Grid", "A grid of points")
    assert list(terrio.open_vector(flat)[0].columns()["n"]) == order
    for bad in ({"SPATIAL_INDEX": "MAYBE"}, {"TEMPORARY_DIR": "/tmp"}):
        with pytest.raises(terrio.InvalidArgumentError):
            layer.write(str(tmp_path / "bad.fgb"), options=bad)
    with pytest.raises(terrio.InvalidArgumentError):
        layer.write(str(tmp_path / "bad.csv"), options={"SPATIAL_INDEX": "NO"})
