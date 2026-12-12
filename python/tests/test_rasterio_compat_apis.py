"""The APIs an application written for rasterio needs from terrio: driver allow-lists per kind,
`terrio.compat`, network statistics with GDAL's counters, and thread-option enumeration.

Allow-lists last for the process and `install()` changes the import system, so those tests run in
a fresh interpreter each.
"""

import http.server
import importlib.util
import inspect
import io
import subprocess
import sys
import textwrap
import threading
import zipfile

import numpy as np
import pytest

import terrio
import terrio.rio as rio


def _run(code: str) -> str:
    """Runs `code` in a fresh interpreter and returns its standard output; fails on an error."""
    result = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(code)], capture_output=True, text=True, timeout=120
    )
    assert result.returncode == 0, result.stdout + result.stderr
    return result.stdout


def _write_tif(path, driver="GTiff"):
    with rio.open(
        path,
        "w",
        driver=driver,
        width=16,
        height=16,
        count=1,
        dtype="uint8",
        crs="EPSG:32631",
        transform=rio.transform.from_origin(0, 16, 1, 1),
    ) as dst:
        dst.write(np.full((1, 16, 16), 7, "uint8"))


@pytest.fixture
def files(tmp_path):
    _write_tif(tmp_path / "a.tif")
    _write_tif(tmp_path / "a.png", driver="PNG")
    (tmp_path / "a.geojson").write_text(
        '{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"v":1},'
        '"geometry":{"type":"Point","coordinates":[1,2]}}]}'
    )
    (tmp_path / "a.csv").write_text("x,y,v\n1,2,3\n")
    return tmp_path


def test_a_later_broader_call_cannot_re_enable_a_driver(files):
    """The first call for a kind sets its list, later calls only narrow it, and
    lifting it raises, as a de-registered GDAL driver stays de-registered."""
    _run(
        f"""
        import pytest, terrio, terrio.rio as rio
        from terrio.errors import InvalidArgumentError
        d = {str(files)!r}
        assert terrio.allowed_drivers() is None and terrio.allowed_drivers("raster") is None
        terrio.set_allowed_drivers(None)  # lifting no list is a no-op
        terrio.set_allowed_drivers(["GTiff", "COG"], kind="raster")
        assert terrio.allowed_drivers("raster") == ["GTIFF", "COG"]
        assert terrio.allowed_drivers("vector") is None
        with pytest.raises(rio.errors.RasterioIOError):
            rio.open(d + "/a.png")
        terrio.set_allowed_drivers(["GTiff", "PNG", "VRT"], kind="raster")
        assert terrio.allowed_drivers("raster") == ["GTIFF"], "PNG and VRT are not re-enabled"
        with pytest.raises(rio.errors.RasterioIOError):
            rio.open(d + "/a.png")
        with rio.open(d + "/a.tif") as src:
            assert src.read(1)[0, 0] == 7
        for kind in ("raster", None):
            with pytest.raises(InvalidArgumentError, match="cannot be lifted"):
                terrio.set_allowed_drivers(None, kind=kind)
        with pytest.raises(ValueError, match="kind must be"):
            terrio.set_allowed_drivers(["GTiff"], kind="table")
        assert terrio.allowed_drivers("raster") == ["GTIFF"]
        """
    )


def test_the_vector_allow_list_refuses_other_drivers(files):
    """The vector list decides which vector drivers open, and
    leaves rasters alone."""
    _run(
        f"""
        import pytest, terrio, terrio.rio as rio
        d = {str(files)!r}
        terrio.set_allowed_drivers(["GeoJSON", "ESRI Shapefile"], kind="vector")
        assert terrio.allowed_drivers("raster") is None
        assert len(terrio.open_vector(d + "/a.geojson").layers[0]) == 1
        with pytest.raises(ValueError, match="not allowed"):
            terrio.open_vector(d + "/a.csv")
        with rio.open(d + "/a.png") as src:
            assert src.read(1)[0, 0] == 7, "rasters are not restricted"
        terrio.set_allowed_drivers(["ESRI Shapefile", "CSV"], kind="vector")
        with pytest.raises(ValueError, match="not allowed"):
            terrio.open_vector(d + "/a.geojson")
        with pytest.raises(ValueError, match="not allowed"):
            terrio.open_vector(d + "/a.csv")
        """
    )


def test_bytes_and_layer_listings_are_checked_by_content_and_kind(files):
    """Datasets given as bytes, and layer listings, pass the allow-list of their kind by name and
    content, as files do (GDAL opens bytes through `/vsimem/`, with the same drivers)."""
    _run(
        f"""
        import pytest, terrio, terrio.rio as rio
        d = {str(files)!r}
        tif, png, gj = (open(d + name, "rb").read() for name in ("/a.tif", "/a.png", "/a.geojson"))
        terrio.set_allowed_drivers(["GTiff"], kind="raster")
        terrio.set_allowed_drivers(["ESRI Shapefile"], kind="vector")
        assert type(terrio.open_bytes(tif, "a.tif")).__name__ == "Raster"
        assert type(terrio.open_bytes(tif, "a.tif", lazy=True)).__name__ == "Raster"
        for data, name, lazy in [
            (png, "a.png", False),
            (png, "a.tif", False),
            (png, "a.png", True),
            (png, "a.tif", True),
            (gj, "a.geojson", False), (gj, "a.shp", False),
        ]:
            with pytest.raises(ValueError, match="not allowed"):
                terrio.open_bytes(data, name, lazy=lazy)
        with pytest.raises(ValueError, match="not allowed"):
            terrio.list_layers(d + "/a.geojson")
        with pytest.raises(rio.errors.RasterioIOError):
            rio.MemoryFile(png).open()
        """
    )


def test_compat_aliases_pyogrio_and_its_errors():
    """With terrio.pyogrio present, `pyogrio` and `pyogrio.errors` are terrio's modules."""
    _run(
        """
        import sys
        import terrio.compat
        terrio.compat.install()
        assert "pyogrio" in terrio.compat.installed()
        import pyogrio, pyogrio.errors
        from pyogrio.errors import DataSourceError
        assert pyogrio is sys.modules["terrio.pyogrio"]
        assert pyogrio.errors is sys.modules["terrio.pyogrio.errors"]
        assert DataSourceError is sys.modules["terrio.pyogrio.errors"].DataSourceError
        """
    )


@pytest.fixture
def clouds(tmp_path):
    """A point cloud in each format terrio reads, written before any list is set: LAS, LAZ, COPC,
    PLY and E57 files, and EPT datasets with LAZ tiles (`laz/`) and with binary tiles (`bin/`)."""
    rng = np.random.default_rng(0)
    cloud = terrio.PointCloud.from_dict(
        {axis: rng.uniform(0, 1000, 100) for axis in "xyz"}, crs="EPSG:32633"
    )
    for name in ("x.las", "x.laz", "x.copc.laz", "x.ply", "x.e57"):
        cloud.write(str(tmp_path / name))
    for tiles in ("laz", "bin"):
        data_type = "laszip" if tiles == "laz" else "binary"
        cloud.write(str(tmp_path / tiles), format="EPT", ept_data_type=data_type)
    return tmp_path


def test_a_list_for_every_kind_restricts_the_point_cloud_readers(clouds):
    """A list set without `kind` restricts point clouds too, as `TERRIO_ALLOWED_DRIVERS` does. Under
    GTiff alone, every format is refused, from a file or bytes, and identifies nothing; under EPT
    alone, the LAS-data files and the LAZ tiles of an EPT dataset are refused, and binary tiles
    read. Writing an EPT dataset, which reads back the LAS records it encodes, is not refused."""
    files = [
        ("x.las", "LAS"),
        ("x.laz", "LAS"),
        ("x.copc.laz", "LAS"),
        ("x.ply", "PLY"),
        ("x.e57", "E57"),
    ]
    for allowed, ept_laz, ept_bin in [
        ("GTiff", "holds EPT data", "holds EPT data"),
        ("EPT", "'0-0-0-0.laz' holds LAS data", None),
    ]:
        _run(
            f"""
            import numpy as np, pytest, terrio
            from terrio.errors import UnsupportedError
            d = {str(clouds)!r}
            terrio.set_allowed_drivers([{allowed!r}])
            for name, driver in {files!r}:
                refusal = f"holds {{driver}} data, and the {{driver}} driver is not allowed"
                with pytest.raises(UnsupportedError, match=refusal):
                    terrio.read_points(d + "/" + name)
                with pytest.raises(UnsupportedError, match=refusal):
                    terrio.read_points_bytes(open(d + "/" + name, "rb").read())
            with pytest.raises(UnsupportedError, match={ept_laz!r}):
                terrio.read_points(d + "/laz/ept.json")
            binary_refusal = {ept_bin!r}
            if binary_refusal is None:
                assert len(terrio.read_points(d + "/bin/ept.json")) == 100
            else:
                with pytest.raises(UnsupportedError, match=binary_refusal):
                    terrio.read_points(d + "/bin/ept.json")
            assert terrio.identify(d + "/x.las") == []
            assert terrio.allowed_drivers("pointcloud") == [{allowed.upper()!r}]
            cloud = terrio.PointCloud.from_dict({{axis: np.arange(3.0) for axis in "xyz"}})
            for tiles in ("laszip", "binary"):
                cloud.write(d + "/written-" + tiles, format="EPT", ept_data_type=tiles)
            """
        )


def test_a_point_cloud_list_restricts_point_clouds_alone(clouds, files):
    """`kind="pointcloud"` sets the list of point clouds alone, which rasters and vectors ignore,
    and which, like the others, only narrows and cannot be lifted."""
    _run(
        f"""
        import pytest, terrio, terrio.rio as rio
        from terrio.errors import InvalidArgumentError, UnsupportedError
        d, f = {str(clouds)!r}, {str(files)!r}
        terrio.set_allowed_drivers(["LAS", "PLY"], kind="pointcloud")
        terrio.set_allowed_drivers(["LAS", "LAZ"], kind="pointcloud")
        assert terrio.allowed_drivers("pointcloud") == ["LAS"], "PLY is dropped, LAZ not enabled"
        assert terrio.allowed_drivers("raster") is None and terrio.allowed_drivers("vector") is None
        assert terrio.allowed_drivers() is None
        assert len(terrio.read_points(d + "/x.las")) == 100
        refused = [("x.laz", "LAZ"), ("x.copc.laz", "COPC"), ("x.ply", "PLY"), ("x.e57", "E57")]
        for name, driver in refused + [("laz/ept.json", "EPT")]:
            with pytest.raises(UnsupportedError, match=f"holds {{driver}} data"):
                terrio.read_points(d + "/" + name)
        assert [r["driver"] for r in terrio.identify(d + "/x.las")] == ["LAS"]
        assert terrio.identify(d + "/x.ply") == []
        assert len(terrio.open_vector(f + "/a.geojson").layers[0]) == 1
        with rio.open(f + "/a.png") as src:
            assert src.read(1)[0, 0] == 7
        with pytest.raises(InvalidArgumentError, match="cannot be lifted"):
            terrio.set_allowed_drivers(None, kind="pointcloud")
        """
    )


def test_an_env_and_the_process_list_both_restrict_point_clouds(clouds):
    """With `TERRIO_ALLOWED_DRIVERS` set in an `Env` and a list set for every kind, a point-cloud
    driver must be in both, as for rasters and vectors."""
    _run(
        f"""
        import pytest, terrio, terrio.rio as rio
        from terrio.errors import UnsupportedError
        d = {str(clouds)!r}
        terrio.set_allowed_drivers(["LAS", "PLY"])
        assert len(terrio.read_points(d + "/x.las")) == 100
        with pytest.raises(UnsupportedError, match="holds LAZ data"):
            terrio.read_points(d + "/x.laz")
        with rio.Env(TERRIO_ALLOWED_DRIVERS="PLY,LAZ"):
            assert terrio.allowed_drivers("pointcloud") == ["PLY"]
            assert len(terrio.read_points(d + "/x.ply")) == 100
            with pytest.raises(UnsupportedError, match="holds LAS data"):
                terrio.read_points(d + "/x.las")
            with pytest.raises(UnsupportedError, match="holds LAS data"):
                terrio.read_points(d + "/x.laz")
        assert len(terrio.read_points(d + "/x.las")) == 100
        """
    )


def test_none_restricts_both_kinds_and_the_mem_gate_follows_the_raster_list():
    """`kind=None` sets both lists; a `MEM:::` name opens only while the raster list allows MEM."""
    _run(
        """
        import numpy as np, pytest, terrio, terrio.rio as rio
        data = np.arange(12, dtype="uint8").reshape(1, 3, 4)
        info = data.__array_interface__
        name = (f"MEM:::DATAPOINTER={info['data'][0]},PIXELS=4,LINES=3,BANDS=1,DATATYPE=Byte,"
                "BANDOFFSET=12,LINEOFFSET=4,PIXELOFFSET=1")
        terrio.set_allowed_drivers(["GeoJSON"], kind="vector")
        with rio.Env(GDAL_MEM_ENABLE_OPEN=True), rio.open(name) as src:
            assert np.array_equal(src.read(), data), "a vector list does not refuse MEM"
        terrio.set_allowed_drivers(["GTiff", "MEM", "GeoJSON"])
        assert terrio.allowed_drivers("raster") == ["GTIFF", "MEM", "GEOJSON"]
        assert terrio.allowed_drivers("vector") == ["GEOJSON"]
        with rio.Env(GDAL_MEM_ENABLE_OPEN=True), rio.open(name) as src:
            assert src.count == 1
        terrio.set_allowed_drivers(["GTiff"], kind="raster")
        with rio.Env(GDAL_MEM_ENABLE_OPEN=True), pytest.raises(rio.errors.RasterioIOError):
            rio.open(name)
        """
    )


_IDENTITY = """
    import importlib, sys
    import terrio.compat
    terrio.compat.install()
    import rasterio
    assert rasterio is sys.modules["terrio.rio"]
    for sub in terrio.compat.RASTERIO_SUBMODULES:
        alias = importlib.import_module("rasterio." + sub)
        real = importlib.import_module("terrio.rio." + sub)
        assert alias is real, sub
        assert sys.modules["rasterio." + sub] is sys.modules["terrio.rio." + sub], sub
        assert real.__spec__.name == "terrio.rio." + sub, (sub, real.__spec__.name)
    import rasterio.crs
    from rasterio.errors import RasterioIOError
    assert rasterio.crs.CRS is sys.modules["terrio.rio.crs"].CRS
    try:
        rasterio.open("/nonexistent/terrio-compat.tif")
    except RasterioIOError as e:
        assert type(e) is sys.modules["terrio.rio.errors"].RasterioIOError
    else:
        raise AssertionError("no error")
    try:
        import rasterio._base
    except ModuleNotFoundError:
        pass
    else:
        raise AssertionError("a module terrio does not have was found")
    print(sorted(terrio.compat.installed()))
"""


def test_compat_aliases_resolve_to_terrios_module_objects():
    """Every `rasterio.<submodule>` the caller imports is terrio.rio's module
    object, never a second copy of its source (which aliasing only `rasterio` would make)."""
    out = _run(_IDENTITY)
    assert "rasterio" in out and "rioxarray" in out


def test_compat_registers_terrios_accessor_as_rio():
    """`import rioxarray` gives terrio.xarray, and `.rio` is terrio's accessor: it is registered
    before `rioxarray` enters sys.modules, which `register_rio_accessor` requires."""
    pytest.importorskip("xarray")
    _run(
        """
        import sys
        import terrio.compat
        terrio.compat.install()
        import numpy as np, xarray as xr
        import rioxarray
        assert rioxarray is sys.modules["terrio.xarray"]
        da = xr.DataArray(
            np.zeros((2, 3)), dims=("y", "x"),
            coords={"y": [1.5, 0.5], "x": [0.5, 1.5, 2.5]}
        )
        assert type(da.rio).__module__.startswith("terrio.xarray"), type(da.rio)
        assert da.rio.transform() == da.terrio.transform()
        """
    )


def test_compat_finds_rioxarray_as_without_terrio_when_xarray_is_absent():
    """Without xarray, `importlib.util.find_spec("rioxarray")` gives what the import system
    gives without terrio (None when rioxarray is not installed, its spec when it is) instead of
    raising terrio.xarray's ImportError; `import rioxarray` fails as for a missing module."""
    out = _run(
        """
        import importlib.machinery, importlib.util, sys
        sys.modules["xarray"] = None  # xarray is not installed: importing it fails
        expected = importlib.machinery.PathFinder.find_spec("rioxarray")
        import terrio.compat
        terrio.compat.install()
        assert "rioxarray" in terrio.compat.installed()
        got = importlib.util.find_spec("rioxarray")
        origin = lambda s: None if s is None else s.origin  # noqa: E731
        assert (got is None, origin(got)) == (expected is None, origin(expected)), (got, expected)
        assert "rioxarray" not in sys.modules and "terrio.xarray" not in sys.modules
        if expected is None:
            try:
                import rioxarray  # noqa: F401
            except ModuleNotFoundError as e:
                assert e.name == "rioxarray", e.name
            else:
                raise AssertionError("rioxarray imported without xarray")
        # The other libraries are still terrio's.
        import rasterio
        assert rasterio is sys.modules["terrio.rio"]
        print("found" if got is not None else "none")
        """
    )
    assert out.strip() in ("found", "none")


def test_compat_find_spec_gives_terrios_spec_with_xarray():
    """With xarray, `find_spec("rioxarray")` is the alias's spec, loaded from terrio.xarray."""
    pytest.importorskip("xarray")
    _run(
        """
        import importlib.util, sys
        import terrio.compat
        terrio.compat.install()
        spec = importlib.util.find_spec("rioxarray")
        assert spec is not None and spec.name == "rioxarray", spec
        assert spec.loader is terrio.compat._IMPORTER, spec.loader
        assert "rioxarray" not in sys.modules
        """
    )


def test_compat_refuses_a_real_library_already_imported():
    """With the real library imported first, both would be in use: `install` raises instead."""
    _run(
        """
        import sys, types
        import pytest, terrio.compat
        sys.modules["rasterio"] = types.ModuleType("rasterio")
        with pytest.raises(terrio.compat.AlreadyImportedError, match="rasterio"):
            terrio.compat.install()
        assert terrio.compat.installed() == {}
        terrio.compat.install(rasterio=False)
        assert "rasterio" not in terrio.compat.installed()
        """
    )
    if importlib.util.find_spec("rasterio") is not None:
        _run(
            """
            import pytest, rasterio, terrio.compat
            assert rasterio.__name__ == "rasterio"
            with pytest.raises(terrio.compat.AlreadyImportedError, match="rasterio"):
                terrio.compat.install()
            """
        )


def test_the_pth_line_installs_compat_before_user_code(tmp_path):
    """The `.pth` line runs `install` when `site` processes the directory, as at interpreter
    start (`site-packages` itself is exercised when an application's environment is built)."""
    import terrio.compat

    (tmp_path / "terrio-compat.pth").write_text(terrio.compat.PTH_LINE)
    code = f"import site, sys; site.addsitedir({str(tmp_path)!r}); exec(sys.argv[1])"
    result = subprocess.run(
        [sys.executable, "-c", code, textwrap.dedent(_IDENTITY)],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr


@pytest.fixture
def server(tmp_path):
    """A loopback HTTP server with ranges, serving `tmp_path`, that records what it sends."""
    sent = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            data = (tmp_path / self.path.lstrip("/").split("?")[0]).read_bytes()
            a, _, b = self.headers["Range"][6:].partition("-")
            start, end = int(a), min(int(b), len(data) - 1)
            body = data[start : end + 1]
            # Record before replying: the client can finish and read `sent` once the body arrives.
            sent.append(len(body))
            self.send_response(206)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
            self.end_headers()
            self.wfile.write(body)

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    yield f"127.0.0.1:{httpd.server_address[1]}", sent
    httpd.shutdown()


def test_network_stats_report_gdals_counters_per_host(tmp_path, server):
    """`network_stats` has GDAL's counters, in total and per host, equal to what the server sent."""
    host, sent = server
    _write_tif(tmp_path / "a.tif")
    terrio.reset_network_stats()
    with rio.open(f"http://{host}/a.tif?sig=x") as src:
        assert src.read(1)[0, 0] == 7
    stats = terrio.network_stats()
    expected = {"request_count": len(sent), "received_bytes": sum(sent), "sent_bytes": 0}
    assert expected["request_count"] > 0
    assert {k: stats[k] for k in expected} == expected
    assert {k: stats["hosts"][host][k] for k in expected} == expected
    assert (stats["requests"], stats["bytes"]) == (len(sent), sum(sent))
    terrio.reset_network_stats()
    assert terrio.network_stats()["request_count"] == 0 and terrio.network_stats()["hosts"] == {}


def test_config_options_enumerate_the_calling_threads_options():
    """`config_options` lists what the calling thread's `Env` scopes set, and nothing else's."""
    seen = {}
    with rio.Env(TERRIO_EXAMPLE_OPTION="1"):
        assert terrio.config_options()["TERRIO_EXAMPLE_OPTION"] == "1"
        thread = threading.Thread(target=lambda: seen.update(terrio.config_options()))
        thread.start()
        thread.join()
    assert "TERRIO_EXAMPLE_OPTION" not in seen
    assert "TERRIO_EXAMPLE_OPTION" not in terrio.config_options()


def test_rio_io_base_classes_cover_readers_writers_and_memory_files(tmp_path):
    """`terrio.rio.io` exports rasterio's four base classes with matching `isinstance` and
    `issubclass` relations across readers, writers, buffered writers, `MemPointerDataset`,
    `WarpedVRT`, `MemoryFile` and `ZipMemoryFile`."""
    base_names = (
        "DatasetReaderBase",
        "DatasetWriterBase",
        "BufferedDatasetWriterBase",
        "MemoryFileBase",
    )
    for name in base_names:
        assert hasattr(rio.io, name), f"terrio.rio.io lacks {name}"
        assert name in rio.io.__all__, f"{name} missing from terrio.rio.io.__all__"
        assert inspect.isclass(getattr(rio.io, name))

    assert issubclass(rio.io.DatasetReader, rio.io.DatasetReaderBase)
    assert issubclass(rio.io.DatasetReaderBase, rio.io.DatasetBase)
    assert issubclass(rio.io.DatasetWriter, rio.io.DatasetWriterBase)
    assert issubclass(rio.io.DatasetWriterBase, rio.io.DatasetReaderBase)
    assert issubclass(rio.io.BufferedDatasetWriter, rio.io.BufferedDatasetWriterBase)
    assert issubclass(rio.io.BufferedDatasetWriterBase, rio.io.DatasetWriterBase)
    assert issubclass(rio.io.BufferedDatasetWriterBase, rio.io.DatasetReaderBase)
    assert issubclass(rio.io.MemPointerDataset, rio.io.DatasetWriterBase)
    assert issubclass(rio.io.MemPointerDataset, rio.io.DatasetReaderBase)
    assert issubclass(rio.vrt.WarpedVRT, rio.io.DatasetReaderBase)
    assert issubclass(rio.io.MemoryFile, rio.io.MemoryFileBase)
    assert issubclass(rio.io.ZipMemoryFile, rio.io.MemoryFileBase)

    tif_path = tmp_path / "source.tif"
    _write_tif(tif_path)
    profile = dict(
        driver="GTiff",
        width=4,
        height=4,
        count=1,
        dtype="uint8",
        crs="EPSG:4326",
        transform=rio.transform.from_origin(0, 4, 1, 1),
    )

    with rio.open(tif_path, "r") as reader:
        assert isinstance(reader, rio.io.DatasetReaderBase)
        assert not isinstance(reader, rio.io.DatasetWriterBase)
        assert not isinstance(reader, rio.io.BufferedDatasetWriterBase)
        with rio.vrt.WarpedVRT(reader) as vrt:
            assert isinstance(vrt, rio.io.DatasetReaderBase)
            assert not isinstance(vrt, rio.io.DatasetWriterBase)
            assert not isinstance(vrt, rio.io.BufferedDatasetWriterBase)

    with rio.open(tmp_path / "written.tif", "w", **profile) as writer:
        assert isinstance(writer, rio.io.DatasetReaderBase)
        assert isinstance(writer, rio.io.DatasetWriterBase)
        assert not isinstance(writer, rio.io.BufferedDatasetWriterBase)
        writer.write(np.zeros((1, 4, 4), "uint8"))

    with rio.open(tif_path, "r+") as updater:
        assert isinstance(updater, rio.io.DatasetReaderBase)
        assert isinstance(updater, rio.io.DatasetWriterBase)
        assert not isinstance(updater, rio.io.BufferedDatasetWriterBase)

    with rio.open(tmp_path / "written.png", "w", **{**profile, "driver": "PNG"}) as buffered:
        assert isinstance(buffered, rio.io.DatasetReaderBase)
        assert isinstance(buffered, rio.io.DatasetWriterBase)
        assert isinstance(buffered, rio.io.BufferedDatasetWriterBase)
        buffered.write(np.zeros((1, 4, 4), "uint8"))

    with rio.io.MemoryFile(ext=".png") as mem_png:
        with mem_png.open(**{**profile, "driver": "PNG"}) as ds:
            assert isinstance(ds, rio.io.DatasetReaderBase)
            assert isinstance(ds, rio.io.DatasetWriterBase)
            assert isinstance(ds, rio.io.BufferedDatasetWriterBase)
            ds.write(np.zeros((1, 4, 4), "uint8"))

    arr = np.arange(12, dtype="uint8").reshape(1, 3, 4)
    ptr = arr.__array_interface__["data"][0]
    mem_name = (
        f"MEM:::DATAPOINTER={ptr},PIXELS=4,LINES=3,BANDS=1,DATATYPE=Byte,"
        "BANDOFFSET=12,LINEOFFSET=4,PIXELOFFSET=1"
    )
    with rio.Env(GDAL_MEM_ENABLE_OPEN=True), rio.open(mem_name, "r+") as mem_ds:
        assert isinstance(mem_ds, rio.io.MemPointerDataset)
        assert isinstance(mem_ds, rio.io.DatasetReaderBase)
        assert isinstance(mem_ds, rio.io.DatasetWriterBase)
        assert not isinstance(mem_ds, rio.io.BufferedDatasetWriterBase)

    tif_bytes = tif_path.read_bytes()
    with rio.io.MemoryFile(tif_bytes) as mem_read:
        assert isinstance(mem_read, rio.io.MemoryFileBase)
        with mem_read.open() as ds:
            assert isinstance(ds, rio.io.DatasetReaderBase)
            assert not isinstance(ds, rio.io.DatasetWriterBase)

    with rio.io.MemoryFile() as mem_write:
        assert isinstance(mem_write, rio.io.MemoryFileBase)
        with mem_write.open(**profile) as ds:
            assert isinstance(ds, rio.io.DatasetReaderBase)
            assert isinstance(ds, rio.io.DatasetWriterBase)
            ds.write(np.zeros((1, 4, 4), "uint8"))

    zip_buf = io.BytesIO()
    with zipfile.ZipFile(zip_buf, "w") as zf:
        zf.writestr("a.tif", tif_bytes)
    with rio.io.ZipMemoryFile(zip_buf.getvalue()) as zmf:
        assert isinstance(zmf, rio.io.MemoryFileBase)
        with zmf.open("a.tif") as ds:
            assert isinstance(ds, rio.io.DatasetReaderBase)
            assert not isinstance(ds, rio.io.DatasetWriterBase)


def test_rio_io_exported_classes_match_rasterio_io(tmp_path):
    """Every public class exported by `rasterio.io` exists in `terrio.rio.io` or is explicitly
    listed as unsupported, and `isinstance` checks against the four base classes match rasterio."""
    pytest.importorskip("rasterio")
    import rasterio
    import rasterio.io
    import rasterio.vrt

    # Deprecated in rasterio 1.4 (removed in 2.0) and not implemented by terrio;
    # `RasterioDeprecationWarning` is only imported in `rasterio.io` for `FilePath` and lives in
    # `terrio.rio.errors`.
    unsupported = frozenset({"FilePath", "FilePathBase", "RasterioDeprecationWarning"})

    rasterio_classes = {
        name
        for name, obj in inspect.getmembers(rasterio.io, inspect.isclass)
        if not name.startswith("_")
    }
    missing = {
        name
        for name in rasterio_classes - unsupported
        if not inspect.isclass(getattr(rio.io, name, None))
    }
    assert not missing, (
        f"terrio.rio.io is missing classes exported by rasterio.io: {sorted(missing)}"
    )

    tif_path = tmp_path / "parity.tif"
    _write_tif(tif_path)
    profile = dict(
        driver="GTiff",
        width=4,
        height=4,
        count=1,
        dtype="uint8",
        crs="EPSG:4326",
        transform=rio.transform.from_origin(0, 4, 1, 1),
    )
    tif_bytes = tif_path.read_bytes()
    zip_buf = io.BytesIO()
    with zipfile.ZipFile(zip_buf, "w") as zf:
        zf.writestr("a.tif", tif_bytes)
    zip_bytes = zip_buf.getvalue()

    base_names = (
        "DatasetReaderBase",
        "DatasetWriterBase",
        "BufferedDatasetWriterBase",
        "MemoryFileBase",
    )

    def flags(lib_io, obj):
        return tuple(isinstance(obj, getattr(lib_io, name)) for name in base_names)

    def collect(lib, lib_io, lib_vrt, suffix):
        results = {}
        with lib.open(tif_path, "r") as ds:
            results["open_r"] = flags(lib_io, ds)
            with lib_vrt.WarpedVRT(ds) as vrt:
                results["warped_vrt"] = flags(lib_io, vrt)
        with lib.open(tmp_path / f"w_{suffix}.tif", "w", **profile) as ds:
            results["open_w"] = flags(lib_io, ds)
            ds.write(np.zeros((1, 4, 4), "uint8"))
        with lib.open(tmp_path / f"w_{suffix}.png", "w", **{**profile, "driver": "PNG"}) as ds:
            results["open_w_png"] = flags(lib_io, ds)
            ds.write(np.zeros((1, 4, 4), "uint8"))
        with lib.open(tif_path, "r+") as ds:
            results["open_rplus"] = flags(lib_io, ds)
        with lib_io.MemoryFile(tif_bytes) as mf:
            results["memfile"] = flags(lib_io, mf)
            with mf.open() as ds:
                results["memfile_open_r"] = flags(lib_io, ds)
        with lib_io.MemoryFile() as mf:
            with mf.open(**profile) as ds:
                results["memfile_open_w"] = flags(lib_io, ds)
                ds.write(np.zeros((1, 4, 4), "uint8"))
        with lib_io.MemoryFile(ext=".png") as mf:
            with mf.open(**{**profile, "driver": "PNG"}) as ds:
                results["memfile_open_w_png"] = flags(lib_io, ds)
                ds.write(np.zeros((1, 4, 4), "uint8"))
        with lib_io.ZipMemoryFile(zip_bytes) as zmf:
            results["zip_memfile"] = flags(lib_io, zmf)
            with zmf.open("a.tif") as ds:
                results["zip_memfile_open"] = flags(lib_io, ds)
        return results

    assert collect(rio, rio.io, rio.vrt, "terrio") == collect(
        rasterio, rasterio.io, rasterio.vrt, "rasterio"
    )
