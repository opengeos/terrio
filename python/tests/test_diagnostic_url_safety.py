# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Dataset diagnostics must not disclose authentication carried by input URLs."""

import functools
import io
import logging
import subprocess
import sys
import threading
import traceback
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import numpy as np
import pytest

import terrio
import terrio.pyogrio as pg
import terrio.rio as rio
from terrio._terrio import _redact_diagnostic_location
from terrio.rio import shutil
from terrio.rio.merge import merge
from terrio.rio.stack import stack

SECRET = "PRIVATE-DIAGNOSTIC-TEST-SECRET"


@pytest.mark.parametrize(
    "location,expected",
    [
        ("/data/what?.tif", "/data/what?.tif"),
        ("/data/a?signal=1&monkey=2", "/data/a?signal=1&monkey=2"),
        (
            "/data/a?b.tif: unexpected token, missing key",
            "/data/a?b.tif: unexpected token, missing key",
        ),
        (r"\\?\C:\token-cache\a.tif", r"\\?\C:\token-cache\a.tif"),
        (f"/data/a?token%3D{SECRET}", "/data/a?<redacted>"),
        (f"/data/a?%74oken%3d{SECRET}", "/data/a?<redacted>"),
        (f"/data/a?x=1%26token={SECRET}", "/data/a?<redacted>"),
        (f"/data/a?client_secret%26label={SECRET}", "/data/a?<redacted>"),
        (f"/data/a#client_secret%26label={SECRET}", "/data/a#<redacted>"),
        (f"/data/a#sig={SECRET}", "/data/a#<redacted>"),
        (f"/data/a#x=1%26token%3D{SECRET}", "/data/a#<redacted>"),
        ("/data/file#notes.txt", "/data/file#notes.txt"),
        ("/vsiaz/c/b.tif?BARE_VALUE", "/vsiaz/c/b.tif?BARE_VALUE"),
        (f"/vsimem/a.zip?sig={SECRET}", "/vsimem/a.zip?<redacted>"),
        (
            f"/vsisubfile/0_100,/vsicurl/https://user:{SECRET}@example.test/f.grib2?token={SECRET}",
            "/vsisubfile/0_100,/vsicurl/https://example.test/f.grib2?<redacted>",
        ),
        (
            f"/vsisubfile/0_100,/vsiaz/c/b.grib2?sig={SECRET}",
            "/vsisubfile/0_100,/vsiaz/c/b.grib2?<redacted>",
        ),
        (f"/data/a?next=https://host/x&sig={SECRET}", "/data/a?<redacted>"),
        (f"/vsis3/user:{SECRET}@bucket/a@b.tif", "/vsis3/bucket/a@b.tif"),
        (f"/vsizip//vsigs/user:{SECRET}@b/a.zip", "/vsizip//vsigs/b/a.zip"),
        ("/vsiaz/container/a@b.tif", "/vsiaz/container/a@b.tif"),
    ],
)
def test_schemeless_credential_parameters_and_literal_paths(location, expected):
    """Redact real credential parameters while preserving legal filenames and prose.

    Args:
        location: A literal filename or location containing a fake credential.
        expected: Its diagnostic representation.
    """
    assert _redact_diagnostic_location(location) == expected
    assert _redact_diagnostic_location(expected) == expected


@pytest.fixture
def diagnostic_server(tmp_path):
    """Serve real rasters, vectors and archives over loopback with range support.

    Args:
        tmp_path: Directory for generated raster fixtures.

    Yields:
        tuple: Base URL, requests, denied paths, and mutable response fixtures.
    """
    files = {
        "/empty.kml": b'<kml xmlns="http://www.opengis.net/kml/2.2"><Document/></kml>',
        "/notjson.json": b"not JSON",
        "/search": b"{}",
        "/multi.gpx": (
            b'<gpx version="1.1" creator="test"><wpt lat="1" lon="2"><name>point</name></wpt>'
            b'<trk><trkseg><trkpt lat="1" lon="2"/><trkpt lat="2" lon="3"/>'
            b"</trkseg></trk></gpx>"
        ),
    }
    for name, crs in [("a.tif", "EPSG:4326"), ("b.tif", "EPSG:3857")]:
        path = tmp_path / name
        terrio.Raster.from_array(
            np.ones((2, 2), dtype="uint8"), (0, 1, 0, 2, 0, -1), crs=crs
        ).write(str(path))
        files[f"/{name}"] = path.read_bytes()
    # A JPEG 2000 file cut inside its codestream header and a GRIB2 file cut inside its message.
    for name, keep in [
        ("cut.jp2", lambda data: data[:200]),
        ("cut.grib2", lambda data: data[: len(data) // 2]),
    ]:
        path = tmp_path / name
        terrio.Raster.from_array(
            np.ones((64, 64), dtype="uint8"), (0, 1, 0, 64, 0, -1), crs="EPSG:4326"
        ).write(str(path))
        files[f"/{name}"] = keep(path.read_bytes())
    archive = io.BytesIO()
    with zipfile.ZipFile(archive, "w") as z:
        z.writestr("a.tif", files["/a.tif"])
    files["/a.zip"] = archive.getvalue()
    requests, denied = [], set()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            """Suppress server access logs containing the deliberately private URLs."""

        def do_GET(self):
            """Return fixture ranges or controlled errors, recording actual requests."""
            requests.append(self.path)
            path = self.path.split("?")[0]
            data = files.get(path, b"")
            status = (
                403
                if path.startswith("/denied") or path in denied
                else 200
                if path in files
                else 404
            )
            if status == 200 and self.headers.get("Range"):
                first, _, last = self.headers["Range"][6:].partition("-")
                first, last = int(first), min(int(last) if last else len(data) - 1, len(data) - 1)
                status = 206
                self.send_response(status)
                self.send_header("Content-Range", f"bytes {first}-{last}/{len(data)}")
                data = data[first : last + 1]
            else:
                self.send_response(status)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(data)

        do_HEAD = do_GET

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests, denied, files
        finally:
            server.shutdown()
            thread.join()


@pytest.mark.parametrize(
    "auth",
    [
        "sig",
        "X-Amz-Signature",
        "X-Goog-Signature",
        "token",
        "code",
        "auth",
        "jwt",
        "client_secret",
        "session",
        "userinfo",
    ],
)
@pytest.mark.parametrize(
    "op", [rio.open, terrio.open_raster, terrio.info, pg.read_info, pg.list_layers, shutil.delete]
)
def test_failed_remote_opens_redact_credentials(diagnostic_server, auth, op):
    """Keep authentication out of exceptions across native and compatibility APIs.

    Args:
        diagnostic_server: Loopback fixtures and recorded requests.
        auth: Credential placement in the URL.
        op: API expected to fail on a denied dataset.
    """
    base, _, _, _ = diagnostic_server
    url = f"{base}/denied.tif?{auth}={SECRET}"
    if auth == "userinfo":
        url = base.replace("http://", f"http://user:{SECRET}@") + "/denied.tif"
    with pytest.raises(Exception) as caught:
        op(url)
    assert SECRET not in str(caught.value)


@pytest.mark.parametrize("name", ["cut.jp2", "cut.grib2"])
@pytest.mark.parametrize(
    "op",
    [rio.open, functools.partial(terrio.open_raster, lazy=True), terrio.info],
    ids=["rio.open", "open_raster-lazy", "info"],
)
def test_decoder_errors_of_remote_files_redact_credentials(diagnostic_server, name, op):
    """Keep authentication out of the errors of JPEG 2000 and GRIB files cut short.

    The decoders of these remote files name the file in their own messages, which the denied
    datasets above never reach. The whole exception chain is checked.

    Args:
        diagnostic_server: Loopback fixtures.
        name: A file cut short.
        op: API reading the file lazily.
    """
    base, _, _, _ = diagnostic_server
    with pytest.raises(Exception) as caught:
        op(f"{base}/{name}?sig={SECRET}")
    assert f"/{name}" in str(caught.value)
    assert SECRET not in "".join(traceback.format_exception(caught.value))


@pytest.mark.parametrize(
    "name",
    [
        f"https://example.com/out.tif?sig={SECRET}",
        f"https://user:{SECRET}@example.com/out.tif",
        f"s3://bucket/out.tif?X-Amz-Signature={SECRET}",
        f"/vsis3/user:{SECRET}@bucket/out.tif",
        f"/vsiaz/user:{SECRET}@container/out.tif",
        f"/vsigs/user:{SECRET}@bucket/out.tif",
    ],
)
@pytest.mark.parametrize("driver", [None, "GTiff"], ids=["extension", "driver"])
def test_write_errors_redact_output_credentials(name, driver):
    """Keep authentication out of the errors of `terrio.rio` writes to a remote output.

    Without a driver, `terrio.rio` finds none for an extension that a query hides, and names
    the extension; with one, the writer refuses the output, and `terrio.rio` passes its error
    on. Nothing is sent: the output is refused before any request. The case of the secret is
    ignored, as an extension is shown in lower case.

    Args:
        name: An output URL holding a fake credential.
        driver: The driver given, or None to find it from the extension.
    """
    with pytest.raises(Exception) as caught:
        with rio.open(
            name, "w", driver=driver, width=1, height=1, count=1, dtype="uint8"
        ) as dataset:
            dataset.write(np.zeros((1, 1, 1), dtype="uint8"))
    assert ".tif" in str(caught.value)
    assert SECRET.lower() not in "".join(traceback.format_exception(caught.value)).lower()


@pytest.mark.parametrize("prefix", ["/vsis3/", "s3://", "/vsiaz/", "az://", "/vsigs/", "gs://"])
@pytest.mark.parametrize(
    "op",
    [
        terrio.open_raster,
        terrio.info,
        terrio.open_vector,
        terrio.open_multidim,
        rio.open,
        pg.read_info,
    ],
    ids=["open_raster", "info", "open_vector", "open_multidim", "rio", "pyogrio"],
)
def test_a_user_name_before_a_bucket_is_neither_named_nor_sent(prefix, op):
    """Refuse a `user:password@` before a bucket or container without a request.

    Args:
        prefix: The prefix of an object store's names.
        op: API reading the location.
    """
    before = terrio.network_stats()
    with pytest.raises(Exception) as caught:
        op(f"{prefix}user:{SECRET}@bucket/dem.tif")
    # A missing local file, as an `s3://` name with an invalid bucket is read, is not named by
    # `open_multidim`.
    if op is not terrio.open_multidim or "s3" not in prefix:
        assert "bucket/dem.tif" in str(caught.value)
    assert SECRET not in "".join(traceback.format_exception(caught.value))
    assert terrio.network_stats() == before


@pytest.mark.parametrize("prefix", ["/vsiaz/", "/vsiaz_streaming/", "az://"])
def test_a_root_container_blob_is_named_with_its_at_sign(prefix):
    """Name a blob such as `logo@2x.png` as given in the error of a write.

    Args:
        prefix: The prefix of an Azure name.
    """
    raster = terrio.Raster.from_array(
        np.zeros((1, 1), dtype="uint8"), transform=(0, 1, 0, 1, 0, -1), crs="EPSG:4326"
    )
    with pytest.raises(terrio.UnsupportedError) as caught:
        terrio.write_raster(raster, f"{prefix}logo@2x.png")
    assert f"'{prefix}logo@2x.png'" in str(caught.value)


@pytest.mark.parametrize(
    "case",
    [
        "driver",
        "overview",
        "copy",
        "copyfiles",
        "merge",
        "stack",
        "zip-rio",
        "zip-pg",
        "zip-legacy",
        "infer",
        "empty",
        "stacta",
        "stacta-name",
        "stacit",
        "wfs",
    ],
)
def test_diagnostic_prefixes_redact_locations(diagnostic_server, case):
    """Exercise diagnostic branches that format locations after a successful open.

    Args:
        diagnostic_server: Loopback fixtures and recorded requests.
        case: Diagnostic branch to execute.
    """
    base, _, _, _ = diagnostic_server
    a, b = (f"{base}/{name}.tif?sig={SECRET}" for name in ["a", "b"])
    archive = f"/vsizip/{{/vsicurl/{base}/a.zip?sig={SECRET}}}/missing.tif"
    actions = {
        "driver": lambda: rio.open(a, driver="PNG"),
        "overview": lambda: rio.open(a, overview_level=2),
        "copy": lambda: shutil.copy(a, a),
        "copyfiles": lambda: shutil.copyfiles(a, a),
        "merge": lambda: merge([a, b]),
        "stack": lambda: stack([a, b]),
        "zip-rio": lambda: rio.open(archive),
        "zip-pg": lambda: pg.read_info(archive),
        "zip-legacy": lambda: pg.read_info(f"zip://{base}/a.zip?sig={SECRET}"),
        "infer": lambda: pg.detect_write_driver(f"{base}/out.gpkg?sig={SECRET}"),
        "empty": lambda: pg.read_info(f"{base}/empty.kml?sig={SECRET}"),
        "stacta": lambda: terrio.info(f'STACTA:"{base}/notjson.json?sig={SECRET}"'),
        "stacta-name": lambda: terrio.info(f'STACTA:"{base}/notjson.json?sig={SECRET}'),
        "stacit": lambda: terrio.open_raster(f'STACIT:"{base}/search?sig={SECRET}"'),
        "wfs": lambda: terrio.open_vector(
            base.replace("http://", f"http://user:{SECRET}@")
            + "/wfs?SERVICE=WFS&REQUEST=GetFeature&TYPENAMES=t"
        ),
    }
    with pytest.raises(Exception) as caught:
        actions[case]()
    assert SECRET not in str(caught.value)


def test_warning_and_display_log_redact_locations(diagnostic_server, caplog):
    """Redact multilayer warnings and notebook display failure log records.

    Args:
        diagnostic_server: Loopback fixtures and controlled response switches.
        caplog: Captured Python log records.
    """
    base, requests, denied, files = diagnostic_server
    with pytest.warns(UserWarning, match="More than one layer") as warnings:
        pg.read_info(f"{base}/multi.gpx?sig={SECRET}")
    assert all(SECRET not in str(w.message) for w in warnings)
    # A small TIFF is fully buffered during open, so denying later requests cannot
    # exercise the display failure branch. Keep most pixel bytes beyond the header.
    raster = terrio.Raster.from_array(np.ones((2048, 2048), dtype="uint8"), (0, 1, 0, 2048, 0, -1))
    files["/big.tif"] = raster.to_bytes("big.tif", compress="NONE")
    with rio.open(f"{base}/big.tif?sig={SECRET}") as dataset:
        denied.add("/big.tif")
        terrio.clear_http_cache()
        before = len(requests)
        with caplog.at_level(logging.DEBUG, logger="terrio.rio.io"):
            assert dataset._repr_png_() is None
        assert len(requests) > before
    assert "cannot draw" in caplog.text
    assert SECRET not in caplog.text


@pytest.mark.parametrize("command", ["info", "gcps"])
def test_command_line_stderr_redacts_locations(diagnostic_server, command):
    """Keep URL authentication out of command errors and verbose tracebacks.

    Args:
        diagnostic_server: Loopback fixtures.
        command: CLI command whose error is printed.
    """
    base, _, _, _ = diagnostic_server
    name = "denied.tif" if command == "info" else "a.tif"
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys; from terrio.rio.cli import main; sys.exit(main(sys.argv[1:]))",
            "-v",
            command,
            f"{base}/{name}?sig={SECRET}",
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 1
    assert "error:" in result.stderr
    assert SECRET not in result.stderr


def test_redaction_does_not_change_network_urls(diagnostic_server):
    """Send the full query to the server while suppressing it only in diagnostics.

    Args:
        diagnostic_server: Loopback fixtures and recorded requests.
    """
    base, requests, _, _ = diagnostic_server
    with rio.open(f"{base}/a.tif?sig={SECRET}") as dataset:
        np.testing.assert_array_equal(dataset.read(1), np.ones((2, 2), dtype="uint8"))
    assert any(f"sig={SECRET}" in path for path in requests)


def test_vsisubfile_diagnostics_redact_credentials(diagnostic_server):
    """Keep credentials out of errors raised by remote or malformed `/vsisubfile/` paths.

    Args:
        diagnostic_server: Loopback fixtures.
    """
    base, _, _, _ = diagnostic_server
    authed = base.replace("http://", f"http://user:{SECRET}@")
    for target in (
        f"/vsisubfile/0_100,/vsicurl/{authed}/denied.tif?token={SECRET}",
        f"/vsisubfile/bad,/vsicurl/{authed}/a.tif?token={SECRET}",
    ):
        with pytest.raises(Exception) as exc:
            terrio.open_raster(target)
        assert SECRET not in str(exc.value)
