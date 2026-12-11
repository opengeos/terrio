# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Public CRS strings are definitions, never implicit requests to read another file."""

import json
import os
import subprocess
import sys
import warnings

import numpy as np
import pytest

import terrio
from terrio.rio.crs import CRS


@pytest.mark.parametrize("contents", ["EPSG:32633", "CONTROLLED_PRIVATE_CRS_MARKER"])
@pytest.mark.parametrize("constructor", ["from_user_input", "from_string", "from_wkt"])
def test_rio_crs_constructors_do_not_open_files(tmp_path, contents, constructor):
    """Reject a file name independently of whether its contents happen to be a valid CRS.

    Args:
        tmp_path: Temporary directory holding the controlled input file.
        contents: Valid CRS text or a private marker.
        constructor: Rasterio-compatible CRS constructor.
    """
    path = tmp_path / "definition.prj"
    path.write_text(contents)
    with pytest.raises(Exception) as raised:
        getattr(CRS, constructor)(str(path))
    assert "CONTROLLED_PRIVATE_CRS_MARKER" not in str(raised.value)


@pytest.mark.parametrize("contents", ["EPSG:32633", "CONTROLLED_PRIVATE_CRS_MARKER"])
@pytest.mark.parametrize("api", ["info", "points", "array", "warp", "bounds"])
def test_native_crs_inputs_are_literal(tmp_path, contents, api):
    """Refuse implicit file reads through native and facade operations.

    Args:
        tmp_path: Temporary directory holding the controlled input file.
        contents: Valid CRS text or a private marker.
        api: Entry point accepting a CRS string.
    """
    from terrio.rio.warp import transform_bounds

    path = tmp_path / "definition.prj"
    path.write_text(contents)
    pixels = np.ones((2, 2), dtype="uint8")
    source = terrio.Raster.from_array(pixels, (0, 1, 0, 2, 0, -1), crs="EPSG:4326")
    calls = {
        "info": lambda: terrio._terrio.crs_info(str(path)),
        "points": lambda: terrio.transform_points([0.0], [0.0], str(path), "EPSG:4326"),
        "array": lambda: terrio.Raster.from_array(pixels, (0, 1, 0, 2, 0, -1), crs=str(path)),
        "warp": lambda: terrio.warp(source, t_srs=str(path)),
        "bounds": lambda: transform_bounds(str(path), "EPSG:4326", 0, 0, 1, 1),
    }
    with pytest.raises(Exception) as raised:
        calls[api]()
    assert "CONTROLLED_PRIVATE_CRS_MARKER" not in str(raised.value)


@pytest.mark.parametrize("contents", ["EPSG:32633", "CONTROLLED_PRIVATE_CRS_MARKER"])
def test_cityjson_crs_text_cannot_read_a_file(tmp_path, contents):
    """Reject a stored filename as CRS metadata without disclosing its contents.

    Args:
        tmp_path: Temporary directory holding the controlled dataset and file.
        contents: Valid CRS text or a private marker.
    """
    secret = tmp_path / "settings.txt"
    secret.write_text(contents)
    path = tmp_path / "building.city.json"
    path.write_text(
        json.dumps(
            {
                "type": "CityJSON",
                "version": "2.0",
                "CityObjects": {},
                "vertices": [],
                "metadata": {"referenceSystem": str(secret)},
            }
        )
    )
    with pytest.raises(Exception) as raised:
        terrio.open_vector(str(path))
    assert "CONTROLLED_PRIVATE_CRS_MARKER" not in str(raised.value)


@pytest.mark.parametrize("contents", ["EPSG:32633", "CONTROLLED_PRIVATE_CRS_MARKER"])
@pytest.mark.parametrize("driver", ["csv", "parquet"])
def test_stored_crs_text_does_not_adopt_another_file(tmp_path, contents, driver):
    """Read stored CRS text literally while retaining its normal unsupported-metadata policy.

    Args:
        tmp_path: Temporary directory holding the controlled dataset and file.
        contents: Valid CRS text or a private marker.
        driver: CSV sidecar or GeoParquet metadata.
    """
    secret = tmp_path / "definition.txt"
    secret.write_text(contents)
    if driver == "csv":
        path = tmp_path / "points.csv"
        path.write_text('id,WKT\n1,"POINT (1 2)"\n')
        path.with_suffix(".prj").write_text(str(secret))
    else:
        arrow = pytest.importorskip("pyarrow")
        parquet = pytest.importorskip("pyarrow.parquet")
        path = tmp_path / "points.parquet"
        geo = {
            "version": "1.0.0",
            "primary_column": "geometry",
            "columns": {
                "geometry": {"encoding": "WKB", "geometry_types": ["Point"], "crs": str(secret)}
            },
        }
        point = bytes.fromhex("0101000000000000000000f03f0000000000000040")
        table = arrow.table({"id": [1], "geometry": [point]}).replace_schema_metadata(
            {"geo": json.dumps(geo)}
        )
        parquet.write_table(table, path)
    layer = terrio.open_vector(str(path)).layers[0]
    assert len(layer) == 1
    assert layer.crs is None or CRS.from_user_input(layer.crs).to_epsg() != 32633


@pytest.mark.parametrize("contents", ["EPSG:32633", "CONTROLLED_PRIVATE_CRS_MARKER"])
def test_xarray_crs_attribute_is_literal(tmp_path, contents):
    """Reject a CRS attribute naming a local file without reading its definition.

    Args:
        tmp_path: Temporary directory holding the controlled file.
        contents: Valid CRS text or a private marker.
    """
    xarray = pytest.importorskip("xarray")
    import terrio.xarray  # noqa: F401

    path = tmp_path / "definition.txt"
    path.write_text(contents)
    dataset = xarray.Dataset({"v": (("y", "x"), np.ones((2, 2)))}, attrs={"crs": str(path)})
    with pytest.raises(Exception) as raised:
        _ = dataset.terrio.crs
    assert "CONTROLLED_PRIVATE_CRS_MARKER" not in str(raised.value)


# A PROJ init file defining `demo` on the Bessel 1841 ellipsoid.
INIT_FILE = "<demo> +proj=longlat +ellps=bessel +no_defs <>\n"
POINT = {
    "type": "FeatureCollection",
    "features": [
        {
            "type": "Feature",
            "properties": {"id": 1},
            "geometry": {"type": "Point", "coordinates": [1, 2]},
        }
    ],
}
# Answers each open of a named pipe for reading with a file's text, and counts the opens. A
# process of its own: a read blocked in PROJ's open holds the GIL.
PIPE_WRITER = """
import os, sys, time
pipe, log, text = sys.argv[1], sys.argv[2], sys.argv[3].encode()
while True:
    try:
        fd = os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
    except OSError:
        time.sleep(0.005)
        continue
    with open(log, "a") as f:
        f.write("opened\\n")
    try:
        os.set_blocking(fd, True)
        os.write(fd, text)
    except OSError:
        pass
    os.close(fd)
"""


# An export that keeps a CRS it gives no reader of here (the Arrow stream without pyarrow).
UNREAD = object()

# GeoParquet `crs` PROJ strings whose `init` PROJ finds past a separator: `;` between parameters,
# `+` or `;` before `=`, or a quote that opens no string (PROJ opens one only after `=`).
SEPARATED = {
    "geoparquet-semicolon": "+proj=longlat;init={init}",
    "geoparquet-plus-before-equals": "+proj=longlat +init+={init}",
    "geoparquet-semicolon-before-equals": "+proj=longlat +init;={init}",
    "geoparquet-quote-before-init": '+proj=longlat +x "abc +init={init}"',
}
GEOGCS = (
    'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,'
    'AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0],'
    'UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],'
    'AXIS["Longitude",EAST]'
)


def projjson_method(init):
    """PROJJSON of a projected CRS whose PROJ-based method names an init after a tab.

    Args:
        init: The `init` value.

    Returns:
        dict: The PROJJSON.
    """
    import pyproj

    return pyproj.CRS(
        'PROJCRS["x",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",'
        '6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],'
        f'CONVERSION["x",METHOD["PROJ-based operation method: +proj=tmerc\tinit={init}"]],'
        'CS[Cartesian,2],AXIS["e",east],AXIS["n",north],UNIT["metre",1]]'
    ).to_json_dict()


def projjson_remarks(init):
    """PROJJSON of a custom geographic CRS whose PROJ4 extension, kept as a remark, names an init.

    Args:
        init: The `init` value.

    Returns:
        dict: The PROJJSON.
    """
    import pyproj

    wkt = (
        'GEOGCS["Custom",DATUM["D_Custom",SPHEROID["Custom",6371000,298.257]],'
        'PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],'
        f'EXTENSION["PROJ4","+proj=longlat +init={init} +no_defs"]]'
    )
    return pyproj.CRS(wkt).to_json_dict()


# GeoParquet `crs` WKT and PROJJSON whose PROJ string names an init: PROJ parses a projected CRS's
# PROJ4 extension when it reads the WKT, and uses an extension or a PROJ-based method when it
# builds an operation from the CRS.
EMBEDDED = {
    "geoparquet-wkt-projected-extension": lambda init: (
        f'PROJCS["x",{GEOGCS}],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],'
        'PARAMETER["central_meridian",9.5],PARAMETER["scale_factor",0.9996],'
        'PARAMETER["false_easting",500000],PARAMETER["false_northing",0],'
        'UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],'
        'EXTENSION["PROJ4","+proj=tmerc +lat_0=0 +lon_0=9.5 +k=0.9996 +x_0=500000 +y_0=0 '
        f'+init={init} +no_defs"]]'
    ),
    "geoparquet-wkt-geographic-extension": lambda init: (
        f'{GEOGCS},EXTENSION["PROJ4","+proj=longlat +init={init} +no_defs"]]'
    ),
    "geoparquet-projjson-method": projjson_method,
    "geoparquet-projjson-remarks": projjson_remarks,
    # terrio identifies this one as EPSG:3857, and passes the stored text on as it is.
    "geoparquet-wkt-identified-extension": lambda init: (
        f'PROJCS["x",{GEOGCS}],PROJECTION["Mercator_1SP"],PARAMETER["central_meridian",0],'
        'PARAMETER["scale_factor",1],PARAMETER["false_easting",0],PARAMETER["false_northing",0],'
        'UNIT["metre",1],AXIS["Easting",EAST],AXIS["Northing",NORTH],'
        'EXTENSION["PROJ4","+proj=merc +a=6378137 +b=6378137 +lat_ts=0 +lon_0=0 +x_0=0 +y_0=0 +k=1 '
        f'+units=m +init={init} +wktext +no_defs"]]'
    ),
}


@pytest.mark.parametrize(
    "surface",
    [
        "stream",
        "read_info",
        "to_geopandas",
        "read_dataframe",
        "geoparquet-stream",
        "geoparquet-json",
        "geoparquet-json-embedded",
        "proj-spaced-init",
        "proj-with-brace",
        *SEPARATED,
        *EMBEDDED,
    ],
)
def test_a_stored_init_file_is_never_opened(tmp_path, surface):
    """A stored definition whose `init` names a file (`+proj=longlat +init=FILE:KEY` in a `.prj`
    or a GeoParquet column's `crs`, or the same PROJ parameters as a JSON object) is exported
    without a CRS and with the usual warning, and FILE is never opened: pyproj would make PROJ open
    it (a FIFO or the process's own pipes block) and adopt its definition. FILE is a named pipe
    whose opens another process answers with a definition. An `init` of `epsg:<code>` keeps its CRS.

    Args:
        tmp_path: Temporary directory holding the datasets and the pipe.
        surface: The export that reads the stored definition.
    """
    pytest.importorskip("pyproj")
    if surface == "read_info":
        pytest.importorskip("shapely")
    if surface in ("to_geopandas", "read_dataframe"):
        pytest.importorskip("geopandas")
    if surface.startswith("geoparquet"):
        pytest.importorskip("pyarrow")
    if not hasattr(os, "mkfifo"):
        pytest.skip("no named pipes")
    pipe, log = tmp_path / "init", tmp_path / "opens.log"
    os.mkfifo(pipe)

    def dataset(name, init):
        if surface.startswith("geoparquet"):
            import pyarrow as pa
            import pyarrow.parquet as parquet

            path = tmp_path / f"{name}.parquet"
            crs = {"proj": "longlat", "init": init}
            if surface == "geoparquet-stream":
                crs = f"+proj=longlat +init={init}"
            elif surface == "geoparquet-json-embedded":
                crs = {"proj": f"longlat +init={init}"}
            elif surface in SEPARATED:
                crs = SEPARATED[surface].format(init=init)
            elif surface in EMBEDDED:
                crs = EMBEDDED[surface](init)
            geo = {
                "version": "1.0.0",
                "primary_column": "geometry",
                "columns": {
                    "geometry": {"encoding": "WKB", "geometry_types": ["Point"], "crs": crs}
                },
            }
            point = bytes.fromhex("0101000000000000000000f03f0000000000000040")
            table = pa.table({"id": [1], "geometry": [point]}).replace_schema_metadata(
                {"geo": json.dumps(geo)}
            )
            parquet.write_table(table, path)
            return path
        path = tmp_path / f"{name}.shp"
        terrio.Layer.from_geojson(POINT, name=name, crs="EPSG:4326").write(str(path))
        if surface == "proj-spaced-init":
            prj = f"+proj=longlat +init  ={init}"
        elif surface == "proj-with-brace":
            prj = f"+proj=longlat +init={init} +t={{"
        else:
            prj = f"+proj=longlat +init={init}"
        path.with_suffix(".prj").write_text(prj)
        return path

    def exported_crs(path):
        from terrio import pyogrio

        if surface == "to_geopandas":
            return terrio.open_vector(str(path))[0].to_geopandas().crs
        if surface == "read_dataframe":
            return pyogrio.read_dataframe(path).crs
        if surface == "read_info":
            return pyogrio.read_info(path)["crs"]
        stream = terrio.open_stream(str(path))
        try:
            import pyarrow as pa
        except ImportError:
            stream.__arrow_c_stream__()  # What every Arrow consumer calls.
            return UNREAD
        reader = pa.RecordBatchReader.from_stream(stream)
        meta = reader.schema.field("geometry").metadata or {}
        return json.loads(meta.get(b"ARROW:extension:metadata") or b"{}").get("crs")

    writer = subprocess.Popen([sys.executable, "-c", PIPE_WRITER, str(pipe), str(log), INIT_FILE])
    try:
        path = dataset("named", f"{pipe}:demo")
        with pytest.warns(UserWarning, match="CRS definition cannot be parsed"):
            crs = exported_crs(path)
    finally:
        writer.kill()
        writer.wait()
    assert not log.exists(), log.read_text()
    assert crs is None or crs is UNREAD
    # No control where `epsg:4326` cannot be read either: pyproj refuses invalid JSON, PROJ resolves
    # an EPSG `init` only when `init=` is written as such, and the quote would end the value.
    no_control = (
        "proj-with-brace",
        "geoparquet-semicolon-before-equals",
        "geoparquet-quote-before-init",
    )
    if surface not in (*no_control, "proj-spaced-init"):
        with warnings.catch_warnings():
            warnings.simplefilter("error", UserWarning)
            assert exported_crs(dataset("registry", "epsg:4326")) is not None
    elif surface == "proj-spaced-init":
        from terrio._crs import names_init_file

        assert not names_init_file("+proj=longlat +init  =epsg:4326")


def test_wkt_proj4_extension_is_preserved(tmp_path):
    """A WKT definition whose `EXTENSION["PROJ4", ...]` has no `init` parameter, such as the
    extension written for Web Mercator, keeps its CRS without warning; a malformed WKT prefix
    carrying trailing PROJ parameters is rejected by PROJ without opening a named pipe.
    """
    pytest.importorskip("pyproj")
    from terrio._crs import dataframe_crs, names_init_file

    wkt = (
        'PROJCS["WGS 84 / Pseudo-Mercator",GEOGCS["WGS 84",DATUM["WGS_1984",'
        'SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],'
        'UNIT["degree",0.0174532925199433]],PROJECTION["Mercator_1SP"],'
        'PARAMETER["central_meridian",0],PARAMETER["scale_factor",1],PARAMETER["false_easting",0],'
        'PARAMETER["false_northing",0],UNIT["metre",1],AXIS["Easting",EAST],AXIS["Northing",NORTH],'
        'EXTENSION["PROJ4","+proj=merc +a=6378137 +b=6378137 +lat_ts=0 +lon_0=0 +x_0=0 +y_0=0 +k=1 '
        '+units=m +nadgrids=@null +wktext +no_defs"]]'
    )
    assert not names_init_file(wkt)
    with warnings.catch_warnings():
        warnings.simplefilter("error", UserWarning)
        normalized = dataframe_crs(wkt)
    assert normalized is not None
    assert "6378137" in normalized

    if hasattr(os, "mkfifo"):
        pipe, log = tmp_path / "wkt_init", tmp_path / "wkt_opens.log"
        os.mkfifo(pipe)
        writer = subprocess.Popen(
            [sys.executable, "-c", PIPE_WRITER, str(pipe), str(log), INIT_FILE]
        )
        try:
            with pytest.warns(UserWarning, match="CRS definition cannot be parsed"):
                assert dataframe_crs(f'GEOGCS["x"] +proj=longlat +init={pipe}:demo]') is None
        finally:
            writer.kill()
            writer.wait()
        assert not log.exists(), log.read_text()


def test_quoted_proj_value_and_long_whitespace_are_handled():
    """Quoted non-`init` parameter values containing `+init=...` stay valid, quoted `init`
    values naming a file are still rejected, long whitespace runs scan in linear time, and
    deeply nested JSON does not raise `RecursionError`.
    """
    import time

    from terrio._crs import dataframe_crs, names_init_file

    quoted_title = '+proj=longlat +a=6371000 +rf=298.257 +title="Example +init=custom:demo"'
    assert not names_init_file(quoted_title)
    assert names_init_file('+proj=longlat +init="/tmp/custom:demo"')
    assert names_init_file('+proj=longlat +init  =  "/tmp/custom:demo"')
    assert not names_init_file('{"a":' + "[" * 5000)

    t0 = time.monotonic()
    assert not names_init_file("unknown" + " " * 40000 + "x")
    assert time.monotonic() - t0 < 1.0

    pytest.importorskip("pyproj")
    with warnings.catch_warnings():
        warnings.simplefilter("error", UserWarning)
        normalized = dataframe_crs(quoted_title)
    assert normalized is not None
    assert "6371000" in normalized


WITHOUT_PYPROJ = """
import json, sys, warnings
sys.modules["pyproj"] = None
import terrio
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    stream = terrio.open_stream(sys.argv[1])
    try:
        import pyarrow as pa
    except ImportError:
        stream.__arrow_c_stream__()
        crs = None
    else:
        meta = pa.RecordBatchReader.from_stream(stream).schema.field("geometry").metadata or {}
        crs = json.loads(meta.get(b"ARROW:extension:metadata") or b"{}").get("crs")
print(json.dumps({"warnings": [str(w.message) for w in caught], "crs": crs}))
"""


def test_a_stored_init_file_is_not_passed_on_without_pyproj(tmp_path):
    """Without pyproj, the Arrow stream does not pass on a stored definition whose `init` names a
    file either, for a consumer's PROJ to open: it warns and drops the CRS. In a child process,
    where pyproj cannot be imported.

    Args:
        tmp_path: Temporary directory holding the dataset.
    """
    path = tmp_path / "named.shp"
    terrio.Layer.from_geojson(POINT, name="named", crs="EPSG:4326").write(str(path))
    path.with_suffix(".prj").write_text(f"+proj=longlat +init={tmp_path / 'init'}:demo")
    p = subprocess.run(
        [sys.executable, "-c", WITHOUT_PYPROJ, str(path)],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert p.returncode == 0, p.stderr[-600:]
    result = json.loads(p.stdout)
    assert any("CRS definition cannot be parsed" in w for w in result["warnings"]), result
    assert result["crs"] is None


# A projected grid mapping that pyproj builds, as its `projected_crs_name` keeps terrio from
# rendering it.
TRANSVERSE_MERCATOR = {
    "grid_mapping_name": "transverse_mercator",
    "projected_crs_name": "x",
    "scale_factor_at_central_meridian": 0.9996,
    "longitude_of_central_meridian": 9.5,
    "latitude_of_projection_origin": 0.0,
    "false_easting": 500000.0,
    "false_northing": 0.0,
}


@pytest.mark.parametrize(
    ("key", "shape"),
    [
        ("geographic_crs_name", "text"),
        ("spatial_ref", "text"),
        ("crs_wkt", "text"),
        ("crs_wkt", "mapping"),
        ("geographic_crs_name", "pair"),
        ("geopotential_datum_name", "text"),
    ],
)
def test_cf_attributes_naming_an_init_file_never_open_it(tmp_path, key, shape):
    """The xarray accessor reads the CRS of CF grid-mapping attributes through pyproj, when it is
    installed, for CF names and for a `spatial_ref` or `crs_wkt` that terrio refuses. A value whose
    `init` names a file, as text, PROJ parameters or an `auth:code` pair, gives no CRS and the file
    is never opened: the test names a pipe that another process answers and counts its opens. A
    plain CF name still gives a CRS.

    Args:
        tmp_path: Temporary directory holding the pipe.
        key: The attribute holding the definition.
        shape: How the attribute holds it.
    """
    pytest.importorskip("pyproj")
    xarray = pytest.importorskip("xarray")
    import terrio.xarray  # noqa: F401

    if not hasattr(os, "mkfifo"):
        pytest.skip("no named pipes")
    pipe, log = tmp_path / "init", tmp_path / "opens.log"
    os.mkfifo(pipe)

    from terrio.rio.errors import CRSError as RioCRSError

    def crs(attrs, *, allow_crs_error=False):
        data = xarray.DataArray(
            np.zeros((2, 2), "float32"), dims=("y", "x"), coords={"x": [0.5, 1.5], "y": [1.5, 0.5]}
        )
        data = data.assign_coords(spatial_ref=xarray.DataArray(0, attrs=attrs))
        if allow_crs_error:
            try:
                return data.terrio.crs
            except (terrio.CRSError, RioCRSError):
                return None
        return data.terrio.crs

    lonlat = {"grid_mapping_name": "latitude_longitude"}
    value = {
        "text": f"+init={pipe}:demo",
        "mapping": {"proj": "longlat", "init": f"{pipe}:demo"},
        "pair": [f"+proj=longlat\tinit={pipe}", "demo"],
    }[shape]
    base = TRANSVERSE_MERCATOR if key == "geopotential_datum_name" else lonlat
    writer = subprocess.Popen([sys.executable, "-c", PIPE_WRITER, str(pipe), str(log), INIT_FILE])
    try:
        found = crs({**base, key: value}, allow_crs_error=True)
    finally:
        writer.kill()
        writer.wait()
    assert not log.exists(), log.read_text()
    assert found is None
    assert crs({**lonlat, "geographic_crs_name": "WGS 84"}) is not None
    assert (
        crs(
            {
                **lonlat,
                "geographic_crs_name": "WGS 84",
                "comment": "Example +init=custom:demo",
            }
        )
        is not None
    )


def test_projjson_of_a_crs_attribute_never_opens_an_init_file(tmp_path):
    """A `crs` attribute whose PROJ string has `+init=epsg:<code>` and another `init` naming a file
    gives a CRS whose PROJJSON is written from terrio's reading of it: pyproj is never given the
    stored text, whose last `init` PROJ would open. The test names a pipe that another process
    answers and counts its opens.

    Args:
        tmp_path: Temporary directory holding the pipe.
    """
    pytest.importorskip("pyproj")
    xarray = pytest.importorskip("xarray")
    import terrio.xarray  # noqa: F401

    if not hasattr(os, "mkfifo"):
        pytest.skip("no named pipes")
    pipe, log = tmp_path / "init", tmp_path / "opens.log"
    os.mkfifo(pipe)
    attrs = {"crs": f"+init=epsg:4326 +init={pipe}:demo"}
    dataset = xarray.Dataset({"v": (("y", "x"), np.ones((2, 2)))}, attrs=attrs)
    writer = subprocess.Popen([sys.executable, "-c", PIPE_WRITER, str(pipe), str(log), INIT_FILE])
    try:
        projjson = dataset.terrio.crs.to_dict(projjson=True)
    finally:
        writer.kill()
        writer.wait()
    assert not log.exists(), log.read_text()
    assert projjson


def test_wkt_embedded_terminal_epsg_init_is_accepted_without_warning():
    """A WKT PROJ4 extension, remark, or PROJ-based method ending with `+init=epsg:<code>`
    must be tokenized without its closing WKT delimiters (`"]]`), so both terminal and
    `+no_defs`-terminated EPSG forms pass without warning while file-backed `init` values
    (including after escaped WKT quotes or a safe earlier extension) are still rejected.
    """
    pytest.importorskip("pyproj")
    from terrio._crs import dataframe_crs, names_init_file

    wkt_terminal = f'{GEOGCS},EXTENSION["PROJ4","+init=epsg:4326"]]'
    wkt_no_defs = f'{GEOGCS},EXTENSION["PROJ4","+init=epsg:4326 +no_defs"]]'
    wkt_remark_terminal = f'{GEOGCS},REMARK["PROJ CRS string: +proj=longlat +init=epsg:4326"]]'
    wkt_method_terminal = (
        'PROJCRS["x",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",'
        '6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],'
        'CONVERSION["x",METHOD["PROJ-based operation method: +proj=tmerc\tinit=epsg:4326"]],'
        'CS[Cartesian,2],AXIS["e",east],AXIS["n",north],UNIT["metre",1]]'
    )

    for safe in (wkt_terminal, wkt_no_defs, wkt_remark_terminal, wkt_method_terminal):
        assert not names_init_file(safe), safe

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        assert dataframe_crs(wkt_terminal) is not None
        assert dataframe_crs(wkt_no_defs) is not None
    assert not caught

    wkt_escaped_quotes = (
        f'{GEOGCS},EXTENSION["PROJ4","+proj=longlat +title=""a"" +init=custom:demo"]]'
    )
    wkt_second_ext = (
        f'{GEOGCS},EXTENSION["PROJ4","+init=epsg:4326"],EXTENSION["PROJ4","+init=custom:demo"]]'
    )
    wkt_remark_file = f'{GEOGCS},REMARK["PROJ CRS string: +proj=longlat +init=custom:demo"]]'
    for unsafe in (wkt_escaped_quotes, wkt_second_ext, wkt_remark_file):
        assert names_init_file(unsafe), unsafe
