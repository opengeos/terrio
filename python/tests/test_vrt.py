"""Serialized VRT inputs preserve lazy windows, source maps and georeferencing."""

import http.server
import os
import socket
import threading

import numpy as np
import pytest

import terrio
import terrio.rio as trio
from terrio.rio import shutil as rio_shutil
from terrio.rio.enums import Resampling
from terrio.rio.errors import RasterioIOError
from terrio.rio.transform import from_origin
from terrio.rio.windows import Window


def test_vrt_source_map_and_warp_output(tmp_path):
    path = tmp_path / "source.tif"
    source = terrio.Raster.from_array(
        np.arange(25, dtype="float32").reshape(5, 5), transform=(0, 1, 0, 5, 0, -1), crs="EPSG:3857"
    )
    source.write(str(path))
    xml = (
        '<VRTDataset rasterXSize="5" rasterYSize="5"><SRS>EPSG:3857</SRS>'
        "<GeoTransform>0,1,0,5,0,-1</GeoTransform>"
        '<VRTRasterBand dataType="Float32" subClass="VRTDerivedRasterBand">'
        '<PixelFunctionType>sum</PixelFunctionType><PixelFunctionArguments k="2"/>'
        "<SimpleSource><SourceFilename>upload.tif</SourceFilename>"
        "<SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>"
    )
    for value in [path, path.read_bytes()]:
        result = terrio.open_vrt(xml, {"upload.tif": value})
        np.testing.assert_array_equal(result.read(1, window=(1, 2, 2, 2)), [[13, 14], [18, 19]])
    destination = tmp_path / "warped.vrt"
    warped = terrio.warp(str(path), str(destination), ts=(3, 3))
    assert "VRTWarpedDataset" in destination.read_text()
    expected = terrio.warp(str(path), ts=(3, 3))
    np.testing.assert_array_equal(warped.read(), expected.read())
    sequenced = terrio.warp([str(path)], str(tmp_path / "sequenced.vrt"), ts=(3, 3))
    np.testing.assert_array_equal(sequenced.read(), expected.read())
    x_path, y_path = tmp_path / "x.tif", tmp_path / "y.tif"
    for coordinate_path, values in [
        (x_path, np.tile(np.linspace(10, 14, 5), (5, 1))),
        (y_path, np.tile(np.linspace(50, 46, 5)[:, None], (1, 5))),
    ]:
        terrio.Raster.from_array(values, transform=(0, 1, 0, 5, 0, -1)).write(str(coordinate_path))
    with pytest.raises(terrio.UnsupportedError, match="serialized geolocation"):
        terrio.warp(
            str(path),
            str(tmp_path / "geolocation.vrt"),
            geolocation={"x": str(x_path), "y": str(y_path), "srs": "EPSG:4326"},
        )
    with pytest.raises(terrio.UnsupportedError):
        terrio.open_vrt(
            xml.replace("sum", "external_custom_function"), {"upload.tif": path.read_bytes()}
        )


@pytest.mark.parametrize(
    "write",
    [
        lambda dst: terrio.mosaic(["src.tif"], dst),
        lambda dst: terrio.warp("src.tif", dst),
        lambda dst: terrio.pansharpen("src.tif", "rgb.tif", dst),
        lambda dst: terrio.dem("src.tif", "color-relief", dst, color_file="colors.txt"),
        lambda dst: rio_shutil.copy("src.tif", dst, driver="VRT"),
    ],
    ids=["mosaic", "warp", "pansharpen", "dem", "rio.shutil.copy"],
)
def test_a_vrt_output_named_as_a_location_is_refused_before_anything_is_written(
    tmp_path, monkeypatch, write
):
    """A `.vrt` output named as an object or a URL is refused, as `terrio.translate` refuses it,
    before anything is written or requested, also when the working directory holds the directory
    the name reads as locally (`s3:/bucket/dir`). What the Rust test cannot see: the bindings of
    `mosaic` and `dem` write the file themselves, and `warp` and `dem` read it back at the location
    named."""
    requests = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def parse_request(self):
            ok = super().parse_request()
            if ok:
                requests.append(self.requestline)
            return ok

        def do_GET(self):
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()

        do_HEAD = do_GET

    monkeypatch.chdir(tmp_path)
    values = np.arange(64, dtype="uint8").reshape(8, 8)
    place = {"transform": (0, 1, 0, 8, 0, -1), "crs": "EPSG:4326"}
    terrio.Raster.from_array(values, **place).write("src.tif")
    terrio.Raster.from_array(np.stack([values] * 3), **place).write("rgb.tif")
    (tmp_path / "colors.txt").write_text("0 0 0 0\n63 255 255 255\n")
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_port
    names = {
        f"http://user:FAKE-TOKEN@127.0.0.1:{port}/dir/out.vrt": f"http://127.0.0.1:{port}/dir/out.vrt",
        f"http://user:FAKE-TOKEN@127.0.0.1:{port}/dir/out.vrt?sig=SECRET": f"http://127.0.0.1:{port}/dir/out.vrt?<redacted>",
        "s3://bucket/dir/out.vrt": "s3://bucket/dir/out.vrt",
        "s3://bucket/dir/.vrt": "s3://bucket/dir/.vrt",
    }
    for name in names:
        # Windows refuses `:` in a file name, so there the name reads as no local directory.
        if os.name != "nt":
            (tmp_path / name.replace("://", ":/", 1)).parent.mkdir(parents=True, exist_ok=True)
    before = sorted(tmp_path.rglob("*"))
    try:
        with trio.Env(
            AWS_S3_ENDPOINT=f"127.0.0.1:{port}",
            AWS_HTTPS="NO",
            AWS_VIRTUAL_HOSTING="FALSE",
            AWS_ACCESS_KEY_ID="key",
            AWS_SECRET_ACCESS_KEY="secret",
            AWS_REGION="us-east-1",
        ):
            for name, shown in names.items():
                refusal = f"cannot write to '{shown}': only local outputs are supported"
                with pytest.raises((terrio.UnsupportedError, RasterioIOError)) as refused:
                    write(name)
                assert refusal in str(refused.value)
                assert "FAKE-TOKEN" not in str(refused.value)
                assert "SECRET" not in str(refused.value)
    finally:
        server.shutdown()
        server.server_close()
    assert sorted(tmp_path.rglob("*")) == before
    assert requests == []


def test_vrt_remote_sources_and_cutlines_are_not_requested_when_destination_is_refused(
    tmp_path, monkeypatch
):
    """Remote sources and cutlines receive no HTTP requests when a `.vrt` destination is refused,
    including query-suffixed `.vrt` names and whitespace-padded `format=' VRT '`."""
    requests = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def parse_request(self):
            ok = super().parse_request()
            if ok:
                requests.append(self.requestline)
            return ok

        def do_GET(self):
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()

        do_HEAD = do_GET

    monkeypatch.chdir(tmp_path)
    (tmp_path / "colors.txt").write_text("0 0 0 0\n63 255 255 255\n")
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_port
    remote_src = f"http://127.0.0.1:{port}/remote/src.tif"
    remote_rgb = f"http://127.0.0.1:{port}/remote/rgb.tif"
    remote_cutline = f"http://127.0.0.1:{port}/remote/cutline.geojson"
    dst = f"http://user:FAKE-TOKEN@127.0.0.1:{port}/dir/out.vrt?sig=SECRET"
    expected = (
        f"cannot write to 'http://127.0.0.1:{port}/dir/out.vrt?<redacted>': "
        "only local outputs are supported"
    )
    query_ext_dst = f"http://user:FAKE-TOKEN@127.0.0.1:{port}/download?filename=out.vrt"
    query_ext_expected = (
        f"cannot write to 'http://127.0.0.1:{port}/download?<redacted>': "
        "only local outputs are supported"
    )
    padded_dst = f"http://user:FAKE-TOKEN@127.0.0.1:{port}/dir/out.bin"
    padded_expected = (
        f"cannot write to 'http://127.0.0.1:{port}/dir/out.bin': only local outputs are supported"
    )
    calls = [
        (lambda: terrio.mosaic([remote_src], dst), expected),
        (lambda: terrio.warp(remote_src, dst, cutline=remote_cutline), expected),
        (
            lambda: terrio.warp(remote_src, query_ext_dst, cutline=remote_cutline),
            query_ext_expected,
        ),
        (
            lambda: terrio.warp(remote_src, padded_dst, format=" VRT ", cutline=remote_cutline),
            padded_expected,
        ),
        (lambda: terrio.pansharpen(remote_src, remote_rgb, dst), expected),
        (
            lambda: terrio.pansharpen(remote_src, remote_rgb, padded_dst, format=" VRT "),
            padded_expected,
        ),
        (lambda: terrio.dem(remote_src, "color-relief", dst, color_file="colors.txt"), expected),
        (
            lambda: terrio.dem(
                remote_src, "color-relief", padded_dst, color_file="colors.txt", format=" VRT "
            ),
            padded_expected,
        ),
        (lambda: rio_shutil.copy(remote_src, dst, driver="VRT"), expected),
        (lambda: rio_shutil.copy(remote_src, dst), expected),
    ]
    try:
        for call, refusal in calls:
            with pytest.raises((terrio.UnsupportedError, RasterioIOError)) as refused:
                call()
            assert refusal in str(refused.value)
            assert "FAKE-TOKEN" not in str(refused.value)
            assert "SECRET" not in str(refused.value)
    finally:
        server.shutdown()
        server.server_close()
    assert requests == []


def test_local_archive_named_vrt_and_query_like_local_filenames_keep_prior_behavior(
    tmp_path, monkeypatch
):
    """Bare local `.zip` VRT outputs remain writable, and literal local `out.vrt?x` names with
    format omitted keep their non-VRT routing."""
    monkeypatch.chdir(tmp_path)
    values = np.arange(64, dtype="uint8").reshape(8, 8)
    place = {"transform": (0, 1, 0, 8, 0, -1), "crs": "EPSG:4326"}
    terrio.Raster.from_array(values, **place).write("src.tif")
    (tmp_path / "colors.txt").write_text("0 0 0 0\n63 255 255 255\n")
    terrio.mosaic(["src.tif"], "out.zip", format="VRT")
    assert "<VRTDataset" in (tmp_path / "out.zip").read_text()
    if os.name != "nt":
        with pytest.raises(terrio.InvalidArgumentError, match="cannot tell the output format"):
            terrio.mosaic(["src.tif"], "mosaic.vrt?x")
        with pytest.raises(terrio.InvalidArgumentError, match="cannot tell the output format"):
            terrio.dem("src.tif", "color-relief", "dem.vrt?x", color_file="colors.txt")


def test_vrt_mixed_band_types_keep_fractional_precision(tmp_path):
    path = tmp_path / "fractional.tif"
    values = np.array([[1.250000000001, 2.75]], dtype="float64")
    terrio.Raster.from_array(values, transform=(0, 1, 0, 1, 0, -1)).write(str(path))
    bands = "".join(
        f'<VRTRasterBand dataType="{dtype}"><SimpleSource>'
        "<SourceFilename>source.tif</SourceFilename><SourceBand>1</SourceBand>"
        "</SimpleSource></VRTRasterBand>"
        for dtype in ["Byte", "Float32", "Float64"]
    )
    result = terrio.open_vrt(
        f'<VRTDataset rasterXSize="2" rasterYSize="1">{bands}</VRTDataset>',
        {"source.tif": path.read_bytes()},
    )
    assert result.read().dtype == np.dtype("float64")
    np.testing.assert_array_equal(result.read(1), [[1, 3]])
    np.testing.assert_array_equal(result.read(2), values.astype("float32"))
    np.testing.assert_array_equal(result.read(3), values)


def test_vrt_windows_over_reachable_sources_read_when_another_is_down(tmp_path):
    """A mosaic of a local tile (7) and a remote one (9) whose server is down, as GDAL reads it:
    a source is opened only by a read that reaches its destination rectangle
    (`VRTSimpleSource::GetSrcDstWindow()`), so windows over the local tile read its values and a
    window reaching the remote one fails, naming it (as GDAL does the first time)."""
    left = tmp_path / "left.tif"
    terrio.Raster.from_array(
        np.full((256, 256), 7, dtype="uint8"),
        transform=(500000, 10, 0, 4000000, 0, -10),
        crs="EPSG:32633",
    ).write(str(left))
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    remote = f"/vsicurl/http://127.0.0.1:{port}/right.tif"

    def source(name, relative, x):
        return (
            f'<SimpleSource><SourceFilename relativeToVRT="{relative}">{name}</SourceFilename>'
            '<SourceBand>1</SourceBand><SrcRect xOff="0" yOff="0" xSize="256" ySize="256"/>'
            f'<DstRect xOff="{x}" yOff="0" xSize="256" ySize="256"/></SimpleSource>'
        )

    path = tmp_path / "mosaic.vrt"
    path.write_text(
        '<VRTDataset rasterXSize="512" rasterYSize="256"><SRS>EPSG:32633</SRS>'
        "<GeoTransform>500000, 10, 0, 4000000, 0, -10</GeoTransform>"
        '<VRTRasterBand dataType="Byte" band="1"><NoDataValue>0</NoDataValue>'
        f"{source('left.tif', 1, 0)}{source(remote, 0, 256)}</VRTRasterBand></VRTDataset>"
    )
    with trio.open(str(path)) as ds:
        for window, shape in (((0, 0, 256, 256), (256, 256)), ((10, 10, 100, 50), (50, 100))):
            data = ds.read(1, window=Window(*window))
            assert data.shape == shape and np.unique(data).tolist() == [7], window
            assert np.unique(ds.read_masks(1, window=Window(*window))).tolist() == [255], window
        for window in ((200, 0, 100, 10), (0, 0, 257, 4), (300, 0, 10, 10), None):
            with pytest.raises(RasterioIOError, match=f"127.0.0.1:{port}/right.tif"):
                ds.read(1, window=None if window is None else Window(*window))


def test_vrt_preserves_filename_whitespace_in_native_and_uploaded_sources(tmp_path):
    values = {"source.tif": 1, "source.tif ": 9, " source.tif ": 7}
    uploaded = {
        name: terrio.Raster.from_array(
            np.array([[value]], dtype="uint8"), transform=(0, 1, 0, 1, 0, -1)
        ).to_bytes()
        for name, value in values.items()
    }
    source_maps = [uploaded]
    if os.name == "posix":
        native = {}
        for name, data in uploaded.items():
            path = tmp_path / name
            path.write_bytes(data)
            native[name] = path
        source_maps.append(native)
    for text, expected in [
        ("source.tif ", 9),
        (" source.tif", 1),
        ("&#32;source.tif ", 7),
        ("<![CDATA[ source.tif ]]>", 7),
        ("<![CDATA[source.tif]]> ", 1),
    ]:
        xml = (
            '<VRTDataset rasterXSize="1" rasterYSize="1">'
            '<VRTRasterBand dataType="Byte" band="1"><SimpleSource>'
            f"<SourceFilename>{text}</SourceFilename><SourceBand>1</SourceBand>"
            "</SimpleSource></VRTRasterBand></VRTDataset>"
        )
        for sources in source_maps:
            np.testing.assert_array_equal(terrio.open_vrt(xml, sources).read(1), [[expected]])


@pytest.mark.parametrize(
    ("values", "width", "src_x", "dst_x", "expected"),
    [
        # A quarter pixel into [10, 20, 30]: the source a quarter pixel on.
        (
            [10, 20, 30],
            2,
            0.25,
            0,
            {
                "nearest": [10, 20],
                "bilinear": [12.5, 22.5],
                "average": [12.5, 22.5],
                "sum": [12.5, 22.5],
            },
        ),
        # [10, 20] a quarter pixel east: nothing of the 30 outside the SrcRect.
        (
            [10, 20, 30],
            3,
            0,
            0.25,
            {
                "nearest": [10, 20, -1],
                "bilinear": [10, 17.5, -1],
                "average": [10, 17.5, 20],
                "sum": [7.5, 17.5, 5],
            },
        ),
        # [20, 30] half a pixel east: nothing of the 10 and the 40 outside the SrcRect.
        (
            [10, 20, 30, 40],
            3,
            1,
            0.5,
            {
                "nearest": [20, 30, -1],
                "bilinear": [20, 25, -1],
                "average": [20, 25, 30],
                "sum": [10, 25, 15],
            },
        ),
    ],
)
def test_vrt_source_reads_its_src_rect_into_its_dst_rect(
    tmp_path, values, width, src_x, dst_x, expected
):
    """A source with fractional rectangles reads only its SrcRect, placed only inside its DstRect.

    -1, the band's nodata, marks the pixels the source does not write: those whose centres, the
    points `nearest` and `bilinear` sample, are outside the DstRect.
    """
    path = tmp_path / "source.tif"
    source = np.array([values], dtype="float32")
    terrio.Raster.from_array(source, transform=(0, 1, 0, 1, 0, -1), crs="EPSG:3857").write(
        str(path)
    )
    for method, row in expected.items():
        xml = (
            f'<VRTDataset rasterXSize="{width}" rasterYSize="1">'
            '<VRTRasterBand dataType="Float32" band="1"><NoDataValue>-1</NoDataValue>'
            f'<SimpleSource resampling="{method}">'
            "<SourceFilename>{name}</SourceFilename><SourceBand>1</SourceBand>"
            f'<SrcRect xOff="{src_x}" yOff="0" xSize="2" ySize="1"/>'
            f'<DstRect xOff="{dst_x}" yOff="0" xSize="2" ySize="1"/>'
            "</SimpleSource></VRTRasterBand></VRTDataset>"
        )
        uploaded = terrio.open_vrt(xml.format(name="upload.tif"), {"upload.tif": path.read_bytes()})
        np.testing.assert_array_equal(uploaded.read(1), [row], err_msg=method)
        by_pixel = [uploaded.read(1, window=(c, 0, 1, 1))[0, 0] for c in range(width)]
        np.testing.assert_array_equal(by_pixel, row, err_msg=method)
        vrt = tmp_path / f"{method}.vrt"
        vrt.write_text(xml.format(name=path))
        with trio.open(vrt) as ds:
            np.testing.assert_array_equal(ds.read(1), [row], err_msg=method)


def test_a_vrt_reads_a_reduced_resolution_from_its_source_s_overviews(tmp_path):
    """A VRT that maps a GeoTIFF one for one has the GeoTIFF's overviews, and a reduced read of
    it gives the GeoTIFF's pixels: those of an overview, not samples of the full resolution,
    where every other pixel of every other row is 255 (#705)."""
    n = 1024
    img = ((np.arange(n)[None, :] * 7 + np.arange(n)[:, None] * 13) % 251).astype("uint8")
    img[::2, ::2] = 255
    with trio.open(
        tmp_path / "base.tif",
        "w",
        driver="GTiff",
        width=n,
        height=n,
        count=1,
        dtype="uint8",
        tiled=True,
        blockxsize=256,
        blockysize=256,
        crs="EPSG:3857",
        transform=from_origin(0, n, 1, 1),
    ) as dst:
        dst.write(img[None])
        dst.build_overviews([2, 4, 8, 16], Resampling.average)
    (tmp_path / "one.vrt").write_text(
        f'<VRTDataset rasterXSize="{n}" rasterYSize="{n}"><VRTRasterBand dataType="Byte" band="1">'
        '<SimpleSource><SourceFilename relativeToVRT="1">base.tif</SourceFilename>'
        "<SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>"
    )
    with trio.open(tmp_path / "base.tif") as tif, trio.open(tmp_path / "one.vrt") as vrt:
        assert vrt.overviews(1) == tif.overviews(1) == [2, 4, 8, 16]
        for size in (64, 256):
            want = tif.read(1, out_shape=(size, size), resampling=Resampling.nearest)
            got = vrt.read(1, out_shape=(size, size), resampling=Resampling.nearest)
            np.testing.assert_array_equal(got, want, err_msg=str(size))
            assert (got == 255).mean() < 0.01
    lazy = terrio.open_raster(str(tmp_path / "one.vrt"), lazy=True)
    assert lazy.overviews == [(512, 512), (256, 256), (128, 128), (64, 64)]
